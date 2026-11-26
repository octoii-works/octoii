use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use siphon_sandbox::{
    ChildProcess, CommandSpec, Executor, ProcessExit, PtyControl, PtyReader, PtySize,
};
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep, timeout_at};

use crate::capture::{Capture, ShellCapture};
use crate::{Error, Result, args};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_HANDLES: usize = 64;

type Handle<P> = Arc<Mutex<P>>;

struct Shell<P> {
    handle: Handle<P>,
    capture: Option<Capture>,
}

pub(crate) struct Processes<P, T> {
    shells: RefCell<BTreeMap<String, Rc<Shell<P>>>>,
    terminals: RefCell<BTreeMap<String, Handle<T>>>,
    pumps: RefCell<BTreeMap<String, tokio::task::JoinHandle<()>>>,
}

impl<P, T> Default for Processes<P, T> {
    fn default() -> Self {
        Self {
            shells: RefCell::default(),
            terminals: RefCell::default(),
            pumps: RefCell::default(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ShellArgs {
    Run {
        command: String,
        cwd: Option<PathBuf>,
        timeout_ms: Option<u64>,
    },
    Status {
        id: String,
        stdout_offset: Option<u64>,
        stderr_offset: Option<u64>,
    },
    Cancel {
        id: String,
        stdout_offset: Option<u64>,
        stderr_offset: Option<u64>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TerminalArgs {
    Open {
        command: Option<String>,
        cwd: Option<PathBuf>,
        rows: Option<u16>,
        cols: Option<u16>,
        title: Option<String>,
    },
    Status {
        id: String,
    },
    Write {
        id: String,
        data: String,
    },
    Resize {
        id: String,
        rows: u16,
        cols: u16,
    },
    Close {
        id: String,
    },
}

impl<P: ChildProcess + Send + 'static, T: PtyControl + Send + 'static> Processes<P, T> {
    pub(crate) async fn shell<E: Executor<Process = P, PtyControl = T>>(
        &self,
        executor: &E,
        root: &Path,
        capture: Option<&ShellCapture>,
        id: &str,
        arguments: Value,
    ) -> Result<Value> {
        match args(arguments)? {
            ShellArgs::Run {
                command,
                cwd,
                timeout_ms,
            } => {
                let mut spec = command_spec(root, cwd, None);
                let capture = match capture {
                    Some(capture) => Some(capture.prepare(&mut spec, command)?),
                    None => {
                        spec.args = vec!["-c".to_owned(), command];
                        None
                    }
                };
                self.start_shell(executor, id, spec, timeout_ms, capture)
                    .await
            }
            ShellArgs::Status {
                id,
                stdout_offset,
                stderr_offset,
            } => {
                let shell = self.find_shell(&id)?;
                let exit = control(&shell.handle, |child| Ok(child.try_wait()?)).await?;
                shell
                    .report(
                        &id,
                        exit,
                        stdout_offset.unwrap_or(0),
                        stderr_offset.unwrap_or(0),
                    )
                    .await
            }
            ShellArgs::Cancel {
                id,
                stdout_offset,
                stderr_offset,
            } => {
                let shell = self.find_shell(&id)?;
                let exit = control(&shell.handle, terminate).await?;
                let mut result = shell
                    .report(
                        &id,
                        Some(exit),
                        stdout_offset.unwrap_or(0),
                        stderr_offset.unwrap_or(0),
                    )
                    .await?;
                result["status"] = json!("closed");
                self.shells.borrow_mut().remove(&id);
                Ok(result)
            }
        }
    }

    async fn start_shell<E: Executor<Process = P, PtyControl = T>>(
        &self,
        executor: &E,
        id: &str,
        spec: CommandSpec,
        timeout_ms: Option<u64>,
        capture: Option<Capture>,
    ) -> Result<Value> {
        if self.shells.borrow().len() >= MAX_HANDLES {
            return Err(Error::invalid("too many retained shell processes"));
        }
        let child = executor.spawn_cmd(spec).await?;
        let shell = Rc::new(Shell {
            handle: Arc::new(Mutex::new(child)),
            capture,
        });
        let deadline =
            Instant::now() + Duration::from_millis(timeout_ms.unwrap_or(10_000).min(60_000));
        while Instant::now() < deadline {
            match timeout_at(
                deadline,
                control(&shell.handle, |child| Ok(child.try_wait()?)),
            )
            .await
            {
                Ok(Ok(Some(exit))) => return shell.report(id, Some(exit), 0, 0).await,
                Ok(Ok(None)) => {}
                Ok(Err(error)) => return Err(error),
                Err(_) => break,
            }
            sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()))).await;
        }
        let result = shell.report(id, None, 0, 0).await?;
        self.shells.borrow_mut().insert(id.to_owned(), shell);
        Ok(result)
    }

    fn find_shell(&self, id: &str) -> Result<Rc<Shell<P>>> {
        self.shells
            .borrow()
            .get(id)
            .cloned()
            .ok_or(Error::Missing("shell process"))
    }

    pub(crate) async fn open_terminal<E: Executor<Process = P, PtyControl = T>>(
        &self,
        executor: &E,
        spec: CommandSpec,
        id: &str,
        size: PtySize,
        live: &octoii_core::stream::LiveEventBus,
    ) -> Result<Value> {
        if self.terminals.borrow().len() >= MAX_HANDLES {
            return Err(Error::invalid("too many open terminals"));
        }
        let (mut reader, terminal) = executor
            .open_pty(spec, checked_size(size)?)
            .await?
            .into_parts();
        let pid = terminal.identity().pid;
        let events = live.clone();
        let terminal_id = id.to_owned();
        let pump = spawn_blocking(move || {
            let mut bytes = [0; 8192];
            loop {
                match reader.read_timeout(&mut bytes, Duration::from_millis(50)) {
                    Ok(0) => break,
                    Ok(count) => events.publish(octoii_core::stream::LiveEvent::TerminalChunk {
                        terminal: terminal_id.clone(),
                        data: bytes[..count].to_vec(),
                    }),
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => {
                        events.publish(octoii_core::stream::LiveEvent::ToolProgress {
                            call_id: terminal_id.clone(),
                            message: error.to_string(),
                        });
                        break;
                    }
                }
            }
        });
        self.pumps.borrow_mut().insert(id.into(), pump);
        self.terminals
            .borrow_mut()
            .insert(id.to_owned(), Arc::new(Mutex::new(terminal)));
        Ok(json!({ "id": id, "pid": pid, "status": "running" }))
    }

    fn find_terminal(&self, id: &str) -> Result<Handle<T>> {
        self.terminals
            .borrow()
            .get(id)
            .cloned()
            .ok_or(Error::Missing("terminal"))
    }

    pub(crate) async fn close_all(&self) -> Result<()> {
        let terminals = self.terminals.borrow().keys().cloned().collect::<Vec<_>>();
        for id in terminals {
            self.terminal_close(&id).await?;
        }
        let shells = std::mem::take(&mut *self.shells.borrow_mut());
        for (_, shell) in shells {
            control(&shell.handle, |child| {
                if child.try_wait()?.is_none() {
                    terminate(child)?;
                }
                Ok(())
            })
            .await?;
            if let Some(capture) = &shell.capture {
                capture.finish().await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn terminal_status(&self, id: &str) -> Result<Value> {
        let terminal = self.find_terminal(id)?;
        let exit = control(&terminal, |child| Ok(child.try_wait()?)).await?;
        Ok(status(id, exit))
    }

    pub(crate) async fn terminal_write(&self, id: &str, data: String) -> Result<Value> {
        if data.len() > 4_096 {
            return Err(Error::invalid("terminal input exceeds 4 KiB"));
        }
        let size = data.len();
        let terminal = self.find_terminal(id)?;
        control(&terminal, move |terminal| {
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let mut remaining = data.as_bytes();
            while !remaining.is_empty() {
                match terminal.write(remaining) {
                    Ok(0) => return Err(Error::external(std::io::ErrorKind::WriteZero)),
                    Ok(count) => remaining = &remaining[count..],
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(error) => return Err(Error::external(error)),
                }
            }
            Ok(())
        })
        .await?;
        Ok(json!({ "id": id, "bytes": size }))
    }

    pub(crate) async fn terminal_resize(&self, id: &str, size: PtySize) -> Result<Value> {
        let size = checked_size(size)?;
        let terminal = self.find_terminal(id)?;
        control(&terminal, move |terminal| Ok(terminal.resize(size)?)).await?;
        Ok(json!({ "id": id, "rows": size.rows, "cols": size.cols }))
    }

    pub(crate) async fn terminal_close(&self, id: &str) -> Result<Value> {
        let terminal = self.find_terminal(id)?;
        let exit = control(&terminal, terminate).await?;
        self.terminals.borrow_mut().remove(id);
        let pump = self.pumps.borrow_mut().remove(id);
        if let Some(pump) = pump {
            pump.await.map_err(Error::external)?;
        }
        let mut result = status(id, Some(exit));
        result["status"] = json!("closed");
        Ok(result)
    }
}

impl<P> Shell<P> {
    async fn report(
        &self,
        id: &str,
        exit: Option<ProcessExit>,
        stdout: u64,
        stderr: u64,
    ) -> Result<Value> {
        let mut result = status(id, exit);
        if let Some(capture) = &self.capture {
            if exit.is_some() {
                capture.finish().await?;
            }
            capture.report(&mut result, stdout, stderr)?;
        } else {
            result["capture"] = json!("unavailable");
        }
        Ok(result)
    }
}

async fn control<P, T, U>(handle: &Handle<P>, operation: T) -> Result<U>
where
    P: Send + 'static,
    T: FnOnce(&mut P) -> Result<U> + Send + 'static,
    U: Send + 'static,
{
    let handle = Arc::clone(handle);
    spawn_blocking(move || {
        let mut child = handle.lock().map_err(Error::external)?;
        operation(&mut *child)
    })
    .await
    .map_err(Error::external)?
}

fn terminate(child: &mut impl ChildProcess) -> Result<ProcessExit> {
    child.terminate()?;
    Ok(child.wait()?)
}

pub(crate) fn command_spec(
    root: &Path,
    cwd: Option<PathBuf>,
    command: Option<String>,
) -> CommandSpec {
    let cwd = cwd.map_or_else(|| root.to_owned(), |path| root.join(path));
    CommandSpec {
        program: PathBuf::from("/bin/sh"),
        args: command.map_or_else(Vec::new, |command| vec!["-c".to_owned(), command]),
        env: [
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("TERM".to_owned(), "xterm-256color".to_owned()),
        ]
        .into(),
        cwd: Some(cwd),
    }
}

fn checked_size(size: PtySize) -> Result<PtySize> {
    if (1..=500).contains(&size.rows) && (1..=500).contains(&size.cols) {
        return Ok(size);
    }
    Err(Error::invalid(
        "terminal rows and columns must be between 1 and 500",
    ))
}

fn status(id: &str, exit: Option<ProcessExit>) -> Value {
    match exit {
        Some(exit) => {
            json!({ "id": id, "status": "exited", "code": exit.code, "signal": exit.signal })
        }
        None => json!({ "id": id, "status": "running" }),
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use siphon_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox, SandboxError, reap_orphan};

    fn fixture() -> (tempfile::TempDir, PathBuf, LocalExecutor) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let executor = LocalExecutor::new(
            PathPolicy::new([root.clone()]).unwrap(),
            PlatformSandbox::None,
        );
        (temp, root, executor)
    }

    #[tokio::test]
    async fn captures_separate_streams_before_normal_exit() {
        let (_temp, root, executor) = fixture();
        let capture = ShellCapture::new().unwrap();
        let processes = Processes::default();
        let input = json!({
            "action": "run",
            "command": "printf '%s' 'shell out'; printf '%s' 'shell err' >&2; exit 7"
        });
        let result = processes
            .shell(&executor, &root, Some(&capture), "job", input)
            .await
            .unwrap();
        assert_eq!(result["status"], "exited");
        assert_eq!(result["code"], 7);
        assert_eq!(result["stdout"]["text"], "shell out");
        assert_eq!(result["stderr"]["text"], "shell err");
        assert!(processes.shells.borrow().is_empty());
    }

    #[tokio::test]
    async fn timeout_continues_capturing_both_streams_with_independent_cursors() {
        let (_temp, root, executor) = fixture();
        let capture = ShellCapture::new().unwrap();
        let processes = Processes::default();
        let input = json!({
            "action": "run",
            "command": "printf before; printf first >&2; while ! test -e go; do /bin/sleep 0.01; done; printf after; printf second >&2",
            "timeout_ms": 0,
        });
        let result = processes
            .shell(&executor, &root, Some(&capture), "job", input)
            .await
            .unwrap();
        assert_eq!(result["status"], "running");
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let query = json!({ "action": "status", "id": "job" });
                let result = processes
                    .shell(&executor, &root, Some(&capture), "unused", query)
                    .await
                    .unwrap();
                if result["stdout"]["text"] == "before" && result["stderr"]["text"] == "first" {
                    return result;
                }
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        let query = json!({
            "action": "status", "id": "job",
            "stdout_offset": result["stdout"]["next_offset"],
            "stderr_offset": result["stderr"]["next_offset"],
        });
        executor.write_file(&root.join("go"), b"").await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let result = processes
                    .shell(&executor, &root, Some(&capture), "unused", query.clone())
                    .await
                    .unwrap();
                if result["status"] == "exited" {
                    return result;
                }
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(result["stdout"]["text"], "after");
        assert_eq!(result["stdout"]["offset"], 6);
        assert_eq!(result["stderr"]["text"], "second");
        assert_eq!(result["stderr"]["offset"], 5);
    }

    #[tokio::test]
    async fn a_terminal_supports_input_resize_status_and_close() {
        let (_temp, root, executor) = fixture();
        let processes = Processes::default();
        let command = String::from(
            "/bin/stty -echo; printf ready > ready; IFS= read -r line; /bin/stty size > size; printf '%s' \"$line\" > input; /bin/sleep 30",
        );
        let spec = command_spec(&root, None, Some(command));
        let terminal = "terminal";
        processes
            .open_terminal(
                &executor,
                spec,
                terminal,
                PtySize { rows: 24, cols: 80 },
                &octoii_core::stream::LiveEventBus::new(std::num::NonZeroUsize::new(256).unwrap()),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !root.join("ready").exists() {
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        processes
            .terminal_resize(
                terminal,
                PtySize {
                    rows: 37,
                    cols: 114,
                },
            )
            .await
            .unwrap();
        processes
            .terminal_write(terminal, "test input\n".into())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !root.join("input").exists() {
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            executor.read_file(&root.join("size")).await.unwrap(),
            "37 114\n"
        );
        assert_eq!(
            executor.read_file(&root.join("input")).await.unwrap(),
            "test input"
        );
        assert_eq!(
            processes.terminal_status(terminal).await.unwrap()["status"],
            "running"
        );
        assert_eq!(
            processes.terminal_close(terminal).await.unwrap()["status"],
            "closed"
        );
    }

    #[tokio::test]
    async fn shell_timeout_retains_a_continuable_and_reapable_handle() {
        let (_temp, root, executor) = fixture();
        let processes = Processes::default();
        let command = json!({
            "action": "run",
            "command": "(/bin/sleep 1; printf escaped > escaped) & printf ready > started; wait",
            "timeout_ms": 0
        });
        let result = processes
            .shell(&executor, &root, None, "job", command)
            .await
            .unwrap();
        assert_eq!(result["status"], "running");
        let identity = processes.shells.borrow()["job"]
            .handle
            .lock()
            .unwrap()
            .identity();
        tokio::time::timeout(Duration::from_millis(750), async {
            while !root.join("started").exists() {
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        let result = processes
            .shell(
                &executor,
                &root,
                None,
                "unused",
                json!({ "action": "status", "id": "job" }),
            )
            .await
            .unwrap();
        assert_eq!(result["status"], "running");
        let result = processes
            .shell(
                &executor,
                &root,
                None,
                "unused",
                json!({ "action": "cancel", "id": "job" }),
            )
            .await
            .unwrap();
        assert_eq!(result["status"], "closed");
        assert!(matches!(
            reap_orphan(identity),
            Err(SandboxError::ProcessChanged) | Err(SandboxError::Io(_))
        ));
        sleep(Duration::from_secs(1)).await;
        assert!(!root.join("escaped").exists());
    }

    #[tokio::test]
    async fn split_pty_streams_heavy_output_while_controls_and_cleanup_stay_live() {
        let (_temp, root, executor) = fixture();
        let processes = Processes::default();
        let live = octoii_core::stream::LiveEventBus::new(std::num::NonZeroUsize::new(32).unwrap());
        let mut events = live.subscribe();
        let command = "/bin/stty -echo; (while :; do printf '0123456789012345678901234567890123456789012345678901234567890123456789'; done) & IFS= read -r line; printf '%s' \"$line\" > input; wait";
        let work = async {
            processes
                .open_terminal(
                    &executor,
                    command_spec(&root, None, Some(command.into())),
                    "busy",
                    PtySize { rows: 24, cols: 80 },
                    &live,
                )
                .await
                .unwrap();
            let identity = processes
                .find_terminal("busy")
                .unwrap()
                .lock()
                .unwrap()
                .identity();
            processes
                .terminal_resize(
                    "busy",
                    PtySize {
                        rows: 41,
                        cols: 120,
                    },
                )
                .await
                .unwrap();
            processes
                .terminal_write("busy", "input remains live\n".into())
                .await
                .unwrap();
            let mut received = 0;
            while received < 128 * 1024 {
                match events.recv().await {
                    Ok(octoii_core::stream::LiveEvent::TerminalChunk { terminal, data }) => {
                        assert_eq!(terminal, "busy");
                        received += data.len();
                    }
                    Err(octoii_core::stream::LiveRecvError::Lagged(_)) => {}
                    event => panic!("unexpected terminal event: {event:?}"),
                }
            }
            while !root.join("input").exists() {
                sleep(POLL_INTERVAL).await;
            }
            assert_eq!(
                std::fs::read_to_string(root.join("input")).unwrap(),
                "input remains live"
            );
            processes.close_all().await.unwrap();
            assert!(processes.terminals.borrow().is_empty());
            assert!(processes.pumps.borrow().is_empty());
            assert!(reap_orphan(identity).is_err());
        };
        tokio::time::timeout(Duration::from_secs(5), work)
            .await
            .unwrap();
    }
}
