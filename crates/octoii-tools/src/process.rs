use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use siphon_sandbox::{ChildProcess, CommandSpec, Executor, ProcessExit, PtyProcess, PtySize};
use tokio::time::{Instant, sleep};

use crate::{Error, Result, args};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_HANDLES: usize = 64;

pub(crate) struct Processes<P, T> {
    shells: RefCell<BTreeMap<String, P>>,
    terminals: RefCell<BTreeMap<String, T>>,
}

impl<P, T> Default for Processes<P, T> {
    fn default() -> Self {
        Self {
            shells: RefCell::default(),
            terminals: RefCell::default(),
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
    },
    Cancel {
        id: String,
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

impl<P: ChildProcess, T: PtyProcess> Processes<P, T> {
    pub(crate) async fn shell<E: Executor<Process = P, Pty = T>>(
        &self,
        executor: &E,
        root: &Path,
        id: &str,
        arguments: Value,
    ) -> Result<Value> {
        match args(arguments)? {
            ShellArgs::Run {
                command,
                cwd,
                timeout_ms,
            } => {
                self.start_shell(
                    executor,
                    root,
                    id,
                    command_spec(root, cwd, Some(command)),
                    timeout_ms,
                )
                .await
            }
            ShellArgs::Status { id } => process_status(&self.shells, &id),
            ShellArgs::Cancel { id } => close_process(&self.shells, &id),
        }
    }

    async fn start_shell<E: Executor<Process = P, Pty = T>>(
        &self,
        executor: &E,
        root: &Path,
        id: &str,
        mut spec: CommandSpec,
        timeout_ms: Option<u64>,
    ) -> Result<Value> {
        // Commands always have a workspace-constrained starting directory.
        spec.cwd.get_or_insert_with(|| root.to_owned());
        if self.shells.borrow().len() >= MAX_HANDLES {
            return Err(Error::invalid("too many retained shell processes"));
        }
        let mut child = executor.spawn_cmd(spec).await?;
        let deadline =
            Instant::now() + Duration::from_millis(timeout_ms.unwrap_or(10_000).min(60_000));
        loop {
            if let Some(exit) = child.try_wait()? {
                return Ok(status(id, Some(exit)));
            }
            if Instant::now() >= deadline {
                self.shells.borrow_mut().insert(id.to_owned(), child);
                return Ok(status(id, None));
            }
            sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()))).await;
        }
    }

    pub(crate) async fn open_terminal<E: Executor<Process = P, Pty = T>>(
        &self,
        executor: &E,
        spec: CommandSpec,
        id: &str,
        size: PtySize,
    ) -> Result<Value> {
        if self.terminals.borrow().len() >= MAX_HANDLES {
            return Err(Error::invalid("too many open terminals"));
        }
        let terminal = executor.open_pty(spec, checked_size(size)?).await?;
        let pid = terminal.identity().pid;
        self.terminals.borrow_mut().insert(id.to_owned(), terminal);
        Ok(json!({ "id": id, "pid": pid, "status": "running" }))
    }

    pub(crate) fn terminal_status(&self, id: &str) -> Result<Value> {
        process_status(&self.terminals, id)
    }

    pub(crate) fn terminal_write(&self, id: &str, data: &str) -> Result<Value> {
        if data.len() > 4_096 {
            return Err(Error::invalid("terminal input exceeds 4 KiB"));
        }
        let mut terminals = self.terminals.borrow_mut();
        let terminal = terminals.get_mut(id).ok_or(Error::Missing("terminal"))?;
        terminal
            .write_all(data.as_bytes())
            .map_err(Error::external)?;
        Ok(json!({ "id": id, "bytes": data.len() }))
    }

    pub(crate) fn terminal_resize(&self, id: &str, size: PtySize) -> Result<Value> {
        let mut terminals = self.terminals.borrow_mut();
        let terminal = terminals.get_mut(id).ok_or(Error::Missing("terminal"))?;
        terminal.resize(checked_size(size)?)?;
        Ok(json!({ "id": id, "rows": size.rows, "cols": size.cols }))
    }

    pub(crate) fn terminal_close(&self, id: &str) -> Result<Value> {
        close_process(&self.terminals, id)
    }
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

fn process_status<P: ChildProcess>(
    processes: &RefCell<BTreeMap<String, P>>,
    id: &str,
) -> Result<Value> {
    let mut processes = processes.borrow_mut();
    let child = processes.get_mut(id).ok_or(Error::Missing("process"))?;
    let exit = child.try_wait()?;
    Ok(status(id, exit))
}

fn close_process<P: ChildProcess>(
    processes: &RefCell<BTreeMap<String, P>>,
    id: &str,
) -> Result<Value> {
    let mut processes = processes.borrow_mut();
    let child = processes.get_mut(id).ok_or(Error::Missing("process"))?;
    child.terminate()?;
    let exit = child.wait()?;
    processes.remove(id);
    let mut result = status(id, Some(exit));
    result["status"] = json!("closed");
    Ok(result)
}

fn status(id: &str, exit: Option<ProcessExit>) -> Value {
    match exit {
        Some(exit) => {
            json!({ "id": id, "status": "exited", "code": exit.code, "signal": exit.signal })
        }
        None => json!({ "id": id, "status": "running" }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use siphon_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox, SandboxError, reap_orphan};

    #[tokio::test]
    async fn shell_timeout_retains_a_continuable_and_reapable_handle() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let executor = LocalExecutor::new(
            PathPolicy::new([root.clone()]).unwrap(),
            PlatformSandbox::None,
        );
        let processes = Processes::default();
        let command = json!({
            "action": "run",
            "command": "(/bin/sleep 1; printf escaped > escaped) & printf ready > started; wait",
            "timeout_ms": 0
        });
        let result = processes
            .shell(&executor, &root, "job", command)
            .await
            .unwrap();
        assert_eq!(result["status"], "running");
        let identity = processes.shells.borrow()["job"].identity();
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
}
