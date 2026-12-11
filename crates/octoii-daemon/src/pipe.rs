//! Headless piped subprocess execution (`ProcIo::Pipe`) for structured stdio protocols
//! (MCP servers, browser bridges, etc.) without PTY line-discipline or control-sequence pollution.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use octoii_core::{KernelError, StopSignal};
use octoii_protocol::PipeChunk;
use octoii_sandbox::ScopedPolicy;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command as TokioCommand};
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};

use crate::pty::{build_sanitized_env, open_verified_dir};

/// Per-stream (stdout / stderr) bounded ring buffer capacity (1 MiB).
pub const MAX_PIPE_BUFFER_BYTES: usize = 1024 * 1024;
/// Upper bound on bytes returned per `proc.pipe_read` call (256 KiB).
pub const MAX_PIPE_READ_BYTES: usize = 256 * 1024;

const PIPE_READ_SCRATCH_BYTES: usize = 64 * 1024;
const TERM_GRACE_WAIT: Duration = Duration::from_secs(2);
const KILL_REAP_WAIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct PipeBufferState {
    stdout: VecDeque<u8>,
    stderr: VecDeque<u8>,
    stdout_closed: bool,
    stderr_closed: bool,
    exit_signal: Option<i32>,
}

impl PipeBufferState {
    fn has_data(&self) -> bool {
        !self.stdout.is_empty() || !self.stderr.is_empty()
    }

    fn is_eof_now(&self) -> bool {
        self.stdout_closed
            && self.stderr_closed
            && self.stdout.is_empty()
            && self.stderr.is_empty()
    }
}

/// Watch receiver publishing `Some(exit_code)` once the pipe child exits.
pub type PipeExitRx = watch::Receiver<Option<Option<i32>>>;
/// Tuple returned when spawning a `PipeHandle`: `(handle, pid, pgid, exit_rx)`.
pub type SpawnedPipe = (Arc<PipeHandle>, u32, u32, PipeExitRx);

/// Live handle for a headless `ProcIo::Pipe` subprocess and its process group.
pub struct PipeHandle {
    pgid: u32,
    stdin: AsyncMutex<Option<ChildStdin>>,
    state: Arc<StdMutex<PipeBufferState>>,
    notify: Arc<Notify>,
    exit_rx: PipeExitRx,
}

impl PipeHandle {
    /// Spawns a headless child in its own process group (`pgid == pid`) with piped stdio,
    /// verified directory pinning, allowlisted environment, and optional OS workspace sandbox.
    pub fn spawn(
        program: &str,
        args: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
        sandboxed: bool,
    ) -> io::Result<SpawnedPipe> {
        let policy = sandboxed.then(|| ScopedPolicy::workspace(cwd.to_path_buf()));
        Self::spawn_with_kernel_env(program, args, cwd, env, &[], policy)
    }

    pub(crate) fn spawn_with_kernel_env(
        program: &str,
        args: &[String],
        cwd: &Path,
        user_env: &BTreeMap<String, String>,
        kernel_env: &[(&str, String)],
        sandbox_policy: Option<ScopedPolicy>,
    ) -> io::Result<SpawnedPipe> {
        if program.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "program cannot be empty",
            ));
        }

        let (dir, _dev, _ino) = open_verified_dir(cwd)?;
        let mut sanitized_env = build_sanitized_env(user_env, sandbox_policy.is_some())?;
        for (key, value) in kernel_env {
            sanitized_env.insert((*key).into(), value.into());
        }

        let mut std_cmd = if let Some(policy) = sandbox_policy {
            let prepared =
                octoii_sandbox::prepare_scoped_exec(PathBuf::from(program), policy, &dir)
                    .map_err(io::Error::other)?;
            let mut cmd = StdCommand::new(&prepared.program);
            cmd.args(&prepared.args);
            cmd.args(args);
            let dir_fd = dir.as_raw_fd();
            // SAFETY: `prepared` and `dir` remain owned by this closure across `fork`+`exec`,
            // and the hook runs only async-signal-safe `fchdir` + `WorkspaceExec::apply()`.
            unsafe {
                cmd.pre_exec(move || {
                    if dir_fd > nix::libc::STDERR_FILENO && nix::libc::fchdir(dir_fd) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    prepared.apply()?;
                    let _ = &dir;
                    Ok(())
                });
            }
            cmd
        } else {
            let mut cmd = StdCommand::new(program);
            cmd.args(args);
            drop(dir);
            cmd
        };

        std_cmd.current_dir(cwd);
        std_cmd.env_clear();
        std_cmd.envs(sanitized_env);
        std_cmd.process_group(0);
        std_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut cmd = TokioCommand::from(std_cmd);
        let mut child = cmd.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned pipe child missing pid"))?;
        let pgid = pid;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let state = Arc::new(StdMutex::new(PipeBufferState::default()));
        let notify = Arc::new(Notify::new());
        let (exit_tx, exit_rx) = watch::channel(None);

        if let Some(out) = stdout {
            spawn_stream_reader(out, true, Arc::clone(&state), Arc::clone(&notify));
        } else if let Ok(mut guard) = state.lock() {
            guard.stdout_closed = true;
        }

        if let Some(err) = stderr {
            spawn_stream_reader(err, false, Arc::clone(&state), Arc::clone(&notify));
        } else if let Ok(mut guard) = state.lock() {
            guard.stderr_closed = true;
        }

        let wait_state = Arc::clone(&state);
        let wait_notify = Arc::clone(&notify);
        tokio::spawn(async move {
            let status = child.wait().await;
            let (code, sig) = match status {
                Ok(st) => (st.code(), st.signal()),
                Err(_) => (None, None),
            };
            if let Ok(mut guard) = wait_state.lock() {
                guard.exit_signal = sig;
            }
            let _ = exit_tx.send(Some(code));
            wait_notify.notify_waiters();
        });

        let handle = Arc::new(Self {
            pgid,
            stdin: AsyncMutex::new(stdin),
            state,
            notify,
            exit_rx: exit_rx.clone(),
        });

        Ok((handle, pid, pgid, exit_rx))
    }

    pub fn has_exited(&self) -> bool {
        self.exit_rx.borrow().is_some()
    }

    pub fn exit_signal(&self) -> Option<i32> {
        self.state.lock().ok().and_then(|g| g.exit_signal)
    }

    /// Writes raw bytes to child stdin and/or closes stdin; returns `EBUSY` if already closed.
    pub async fn write_stdin(&self, bytes: &[u8], close_stdin: bool) -> Result<(), KernelError> {
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(KernelError::ebusy("pipe stdin is already closed"));
        };

        if !bytes.is_empty() {
            if let Err(err) = stdin.write_all(bytes).await {
                if err.kind() == io::ErrorKind::BrokenPipe {
                    *guard = None;
                    return Err(KernelError::ebusy("pipe stdin is closed (broken pipe)"));
                }
                return Err(KernelError::einternal(format!(
                    "pipe stdin write failed: {err}"
                )));
            }
            if let Err(err) = stdin.flush().await {
                if err.kind() == io::ErrorKind::BrokenPipe {
                    *guard = None;
                    return Err(KernelError::ebusy("pipe stdin is closed (broken pipe)"));
                }
                return Err(KernelError::einternal(format!(
                    "pipe stdin flush failed: {err}"
                )));
            }
        }

        if close_stdin && let Some(mut taken) = guard.take() {
            let _ = taken.shutdown().await;
        }
        Ok(())
    }

    /// Drains up to `max_bytes` (clamped to `1..=MAX_PIPE_READ_BYTES`) from stdout/stderr,
    /// or waits until new data arrives, both pipes hit EOF, or `timeout_ms` expires.
    pub async fn read_chunk(&self, max_bytes: usize, timeout_ms: Option<u64>) -> PipeChunk {
        let limit = max_bytes.clamp(1, MAX_PIPE_READ_BYTES);
        let deadline = timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register waiter before inspecting shared buffers to prevent missed wakeups.
            notified.as_mut().enable();

            if let Some(chunk) = self.try_take_chunk(limit) {
                return chunk;
            }

            match deadline {
                Some(dl) => {
                    let now = tokio::time::Instant::now();
                    if now >= dl {
                        return self.empty_chunk();
                    }
                    if tokio::time::timeout_at(dl, notified).await.is_err() {
                        return self
                            .try_take_chunk(limit)
                            .unwrap_or_else(|| self.empty_chunk());
                    }
                }
                None => {
                    notified.await;
                }
            }
        }
    }

    fn try_take_chunk(&self, limit: usize) -> Option<PipeChunk> {
        let Ok(mut guard) = self.state.lock() else {
            return Some(PipeChunk {
                stdout: Vec::new(),
                stderr: Vec::new(),
                eof: true,
            });
        };

        if !guard.has_data() {
            if guard.stdout_closed && guard.stderr_closed {
                return Some(PipeChunk {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    eof: true,
                });
            }
            return None;
        }

        // Reserve up to half the read budget for stderr when both streams have buffered bytes
        // so heavy stdout never starves stderr, while letting either stream claim unused budget.
        let out_budget = if guard.stderr.is_empty() {
            limit
        } else {
            limit.saturating_sub(guard.stderr.len().min(limit / 2))
        };
        let stdout = drain_bounded(&mut guard.stdout, out_budget);
        let remaining = limit.saturating_sub(stdout.len());
        let stderr = drain_bounded(&mut guard.stderr, remaining);
        let eof = guard.is_eof_now();
        Some(PipeChunk {
            stdout,
            stderr,
            eof,
        })
    }

    fn empty_chunk(&self) -> PipeChunk {
        let eof = self
            .state
            .lock()
            .map(|guard| guard.is_eof_now())
            .unwrap_or(true);
        PipeChunk {
            stdout: Vec::new(),
            stderr: Vec::new(),
            eof,
        }
    }

    /// Signals the process group: `Interrupt` sends `SIGINT` and keeps alive (`None`),
    /// `Terminate` sends `SIGTERM` with a 2s grace before `SIGKILL`, `Kill` sends `SIGKILL`.
    pub async fn signal(&self, signal: StopSignal) -> Option<i32> {
        match signal {
            StopSignal::Interrupt => {
                if !self.has_exited() {
                    let _ = send_pgid_signal(self.pgid, Signal::SIGINT);
                }
                None
            }
            StopSignal::Terminate => {
                if let Some(code) = *self.exit_rx.borrow() {
                    return code;
                }
                let _ = send_pgid_signal(self.pgid, Signal::SIGTERM);
                if let Some(code) = self.wait_for_exit(TERM_GRACE_WAIT).await {
                    return code;
                }
                let _ = send_pgid_signal(self.pgid, Signal::SIGKILL);
                self.wait_for_exit(KILL_REAP_WAIT)
                    .await
                    .unwrap_or_else(|| self.exit_rx.borrow().flatten())
            }
            StopSignal::Kill => {
                if let Some(code) = *self.exit_rx.borrow() {
                    return code;
                }
                let _ = send_pgid_signal(self.pgid, Signal::SIGKILL);
                self.wait_for_exit(KILL_REAP_WAIT)
                    .await
                    .unwrap_or_else(|| self.exit_rx.borrow().flatten())
            }
        }
    }

    async fn wait_for_exit(&self, timeout: Duration) -> Option<Option<i32>> {
        let mut rx = self.exit_rx.clone();
        if let Some(code) = *rx.borrow_and_update() {
            return Some(code);
        }
        let fut = async {
            loop {
                if rx.changed().await.is_err() {
                    return Some(rx.borrow().flatten());
                }
                if let Some(code) = *rx.borrow_and_update() {
                    return Some(code);
                }
            }
        };
        tokio::time::timeout(timeout, fut).await.ok().flatten()
    }
}

fn spawn_stream_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    is_stdout: bool,
    state: Arc<StdMutex<PipeBufferState>>,
    notify: Arc<Notify>,
) {
    tokio::spawn(async move {
        let mut buf = vec![0u8; PIPE_READ_SCRATCH_BYTES];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    if let Ok(mut guard) = state.lock() {
                        if is_stdout {
                            guard.stdout_closed = true;
                        } else {
                            guard.stderr_closed = true;
                        }
                    }
                    notify.notify_waiters();
                    break;
                }
                Ok(n) => {
                    if let Ok(mut guard) = state.lock() {
                        let target = if is_stdout {
                            &mut guard.stdout
                        } else {
                            &mut guard.stderr
                        };
                        push_bounded(target, &buf[..n], MAX_PIPE_BUFFER_BYTES);
                    }
                    notify.notify_waiters();
                }
            }
        }
    });
}

fn push_bounded(buf: &mut VecDeque<u8>, data: &[u8], cap: usize) {
    if data.len() >= cap {
        buf.clear();
        buf.extend(&data[data.len() - cap..]);
        return;
    }
    let overflow = (buf.len() + data.len()).saturating_sub(cap);
    if overflow > 0 {
        buf.drain(..overflow);
    }
    buf.extend(data);
}

fn drain_bounded(buf: &mut VecDeque<u8>, limit: usize) -> Vec<u8> {
    let n = buf.len().min(limit);
    buf.drain(..n).collect()
}

fn send_pgid_signal(pgid: u32, signal: Signal) -> Result<(), Errno> {
    if pgid <= 1 {
        return Err(Errno::EPERM);
    }
    let raw = i32::try_from(pgid).map_err(|_| Errno::EINVAL)?;
    killpg(Pid::from_raw(raw), signal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::KernelErrorCode;

    #[test]
    fn bounded_ring_buffer_drops_oldest_bytes_and_caps_at_limit() {
        let mut buf = VecDeque::new();
        push_bounded(&mut buf, b"abcdef", 6);
        assert_eq!(drain_bounded(&mut buf, 10), b"abcdef");

        push_bounded(&mut buf, b"1234", 6);
        push_bounded(&mut buf, b"5678", 6);
        assert_eq!(buf.len(), 6);
        assert_eq!(drain_bounded(&mut buf, 6), b"345678");

        push_bounded(&mut buf, b"abcdefghij", 4);
        assert_eq!(drain_bounded(&mut buf, 4), b"ghij");
    }

    #[tokio::test]
    async fn pipe_handle_rejects_reserved_env_and_streams_without_osc_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();

        for bad in [
            "OCTOII_PROC",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "OSC7577_TOKEN",
            "OSC7901_TOKEN",
        ] {
            let err = PipeHandle::spawn(
                "/bin/sh",
                &["-c".into(), "true".into()],
                &ws,
                &BTreeMap::from([(bad.to_string(), "evil".to_string())]),
                false,
            )
            .err()
            .expect("reserved env must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }

        let (handle, pid, pgid, mut exit_rx) = PipeHandle::spawn(
            "/bin/sh",
            &[
                "-c".into(),
                "printf 'tok=%s:%s\\n' \"$OSC7577_TOKEN\" \"$OSC7901_TOKEN\"".into(),
            ],
            &ws,
            &BTreeMap::new(),
            false,
        )
        .unwrap();
        assert!(pid > 1);
        assert_eq!(pgid, pid);

        let mut out = Vec::new();
        loop {
            let chunk = handle.read_chunk(1024, Some(2000)).await;
            out.extend_from_slice(&chunk.stdout);
            if chunk.eof {
                break;
            }
        }
        assert_eq!(out, b"tok=:\n");
        let _ = handle.write_stdin(b"x", false).await;
        // Close or verify closed returns EBUSY after stdin closed.
        let _ = handle.write_stdin(&[], true).await;
        let err = handle.write_stdin(b"more", false).await.unwrap_err();
        assert_eq!(err.code, KernelErrorCode::Ebusy);

        let status = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(code) = *exit_rx.borrow_and_update() {
                    return code;
                }
                exit_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(status, Some(0));
    }

    #[tokio::test]
    async fn pipe_handle_sandboxed_confines_filesystem_to_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let outside = root.join("secret.txt");
        std::fs::write(&outside, b"top-secret").unwrap();

        let script = format!(
            "if /bin/cat '{}' >/dev/null 2>&1; then echo LEAK; exit 1; fi; echo CAGED",
            outside.display()
        );
        let (handle, _, _, mut exit_rx) = PipeHandle::spawn(
            "/bin/sh",
            &["-c".into(), script],
            &ws,
            &BTreeMap::new(),
            true,
        )
        .unwrap();

        let mut out = Vec::new();
        loop {
            let chunk = handle.read_chunk(1024, Some(3000)).await;
            out.extend_from_slice(&chunk.stdout);
            if chunk.eof {
                break;
            }
        }
        assert_eq!(out, b"CAGED\n");

        let code = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(code) = *exit_rx.borrow_and_update() {
                    return code;
                }
                exit_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(code, Some(0));
    }

    #[tokio::test]
    async fn pipe_handle_terminate_escalates_to_sigkill_after_grace_and_kill_stops_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap();

        // 1. Child trapping SIGTERM ignores SIGTERM and is killed after 2s grace via SIGKILL.
        let (term_handle, _, _, _) = PipeHandle::spawn(
            "/bin/sh",
            &[
                "-c".into(),
                "trap '' TERM; echo TRAP_READY; while true; do sleep 1; done".into(),
            ],
            &ws,
            &BTreeMap::new(),
            false,
        )
        .unwrap();
        let mut ready = Vec::new();
        while !ready.windows(10).any(|w| w == b"TRAP_READY") {
            let chunk = term_handle.read_chunk(1024, Some(2000)).await;
            ready.extend_from_slice(&chunk.stdout);
        }
        assert_eq!(term_handle.signal(StopSignal::Terminate).await, None);
        assert!(term_handle.has_exited());
        let eof_chunk = term_handle.read_chunk(1024, Some(1000)).await;
        assert!(eof_chunk.eof);

        // 2. Immediate StopSignal::Kill terminates right away.
        let (kill_handle, _, _, _) = PipeHandle::spawn(
            "/bin/sh",
            &["-c".into(), "exec sleep 30".into()],
            &ws,
            &BTreeMap::new(),
            false,
        )
        .unwrap();
        assert_eq!(kill_handle.signal(StopSignal::Kill).await, None);
        assert!(kill_handle.has_exited());
    }
}
