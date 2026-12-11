//! Storage-independent command, terminal, and descriptor-relative filesystem execution.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

#[cfg(all(feature = "local", unix))]
pub mod fs;
#[cfg(all(feature = "local", unix))]
mod path;
#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
mod process;

#[cfg(all(feature = "local", unix))]
pub use path::PathPolicy;
#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
pub use process::{
    LandlockAccess, LandlockRule, LocalProcess, LocalPtyControl, LocalPtyReader, McpCommand,
    McpPipes, McpWorkspace, OutputChannel, OutputSink, PlatformSandbox, SandboxNetPolicy,
    ScopedMount, ScopedPolicy, SeccompPolicy, WorkspaceExec, prepare_scoped_exec,
    prepare_workspace_exec, reap_orphan,
};

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("path is outside the filesystem policy: {0}")]
    Denied(PathBuf),
    #[error("invalid executor input: {0}")]
    Invalid(&'static str),
    #[error("unsupported execution feature: {0}")]
    Unsupported(&'static str),
    #[error("process identity is no longer current")]
    ProcessChanged,
    #[error("executor size or counter limit exceeded")]
    Overflow,
}

pub type Result<T> = std::result::Result<T, SandboxError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtySize {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_time: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrepMatch {
    pub path: PathBuf,
    pub line: u64,
    pub bytes: Vec<u8>,
}

/// Maximum bytes in a bare UTF-8 line, below the portable canonical PTY limit
/// even with the terminating newline supplied by the executor.
pub const MAX_TERMINAL_LINE_BYTES: usize = 240;

pub fn validate_terminal_line(line: &[u8]) -> Result<()> {
    if line.len() > MAX_TERMINAL_LINE_BYTES {
        return Err(SandboxError::Overflow);
    }
    let text = std::str::from_utf8(line)
        .map_err(|_| SandboxError::Invalid("terminal line must be UTF-8"))?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(SandboxError::Invalid(
            "expected one nonempty, control-free terminal line",
        ));
    }
    Ok(())
}

pub trait ChildProcess {
    fn identity(&self) -> ProcessIdentity;
    fn try_wait(&mut self) -> Result<Option<ProcessExit>>;
    fn wait(&mut self) -> Result<ProcessExit>;
    fn terminate(&mut self) -> Result<()>;
}

/// The merged output of a pseudoterminal, independently movable to a reader thread.
pub trait PtyReader: Read + Send {
    /// Wait for output or EOF for up to `timeout`. An empty buffer returns zero
    /// immediately. A nonempty buffer returns zero at EOF, including when the
    /// controller terminates the process or is dropped.
    ///
    /// An elapsed timeout returns [`io::ErrorKind::TimedOut`]. A zero timeout
    /// probes for available output without waiting. Plain [`Read::read`] is
    /// nonblocking and reports [`io::ErrorKind::WouldBlock`] for pending output.
    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
}

/// Terminal input and process control, independent of an outstanding read.
///
/// Writes are nonblocking, may be partial, and report
/// [`io::ErrorKind::WouldBlock`] under input backpressure. Termination and drop
/// cancel pending reads and may discard unread output. For a natural exit,
/// keep draining output while waiting, including during `wait` on macOS.
pub trait PtyControl: ChildProcess + Write + Send {
    fn resize(&mut self, size: PtySize) -> Result<()>;
}

/// The two handles returned by [`Executor::open_pty`].
#[derive(Debug)]
pub struct PtyProcess<R, C> {
    reader: R,
    control: C,
}

impl<R: PtyReader, C: PtyControl> PtyProcess<R, C> {
    pub fn new(reader: R, control: C) -> Self {
        Self { reader, control }
    }

    /// Split terminal output from input, resize, and child-process control.
    pub fn into_parts(self) -> (R, C) {
        (self.reader, self.control)
    }
}

/// An interchangeable execution boundary. Process state lives in the returned handles.
#[allow(async_fn_in_trait)]
pub trait Executor {
    type Process: ChildProcess + 'static;
    type PtyReader: PtyReader + 'static;
    type PtyControl: PtyControl + 'static;

    async fn spawn_cmd(&self, command: CommandSpec) -> Result<Self::Process>;
    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Self::PtyReader, Self::PtyControl>>;
    async fn read_file(&self, path: &Path) -> Result<Vec<u8>>;
    async fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()>;
    async fn glob(&self, root: &Path, pattern: &str) -> Result<Vec<PathBuf>>;
    async fn grep(&self, root: &Path, needle: &[u8]) -> Result<Vec<GrepMatch>>;
}

impl<T: ChildProcess + ?Sized> ChildProcess for Box<T> {
    fn identity(&self) -> ProcessIdentity {
        (**self).identity()
    }

    fn try_wait(&mut self) -> Result<Option<ProcessExit>> {
        (**self).try_wait()
    }

    fn wait(&mut self) -> Result<ProcessExit> {
        (**self).wait()
    }

    fn terminate(&mut self) -> Result<()> {
        (**self).terminate()
    }
}

impl<T: PtyReader + ?Sized> PtyReader for Box<T> {
    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        (**self).read_timeout(buf, timeout)
    }
}

impl<T: PtyControl + ?Sized> PtyControl for Box<T> {
    fn resize(&mut self, size: PtySize) -> Result<()> {
        (**self).resize(size)
    }
}

type ExecFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + 'a>>;
type ErasedPty = PtyProcess<Box<dyn PtyReader>, Box<dyn PtyControl>>;

trait ErasedExecutor {
    fn spawn(&self, command: CommandSpec) -> ExecFuture<'_, Box<dyn ChildProcess>>;
    fn pty(&self, command: CommandSpec, size: PtySize) -> ExecFuture<'_, ErasedPty>;
    fn read<'a>(&'a self, path: &'a Path) -> ExecFuture<'a, Vec<u8>>;
    fn write<'a>(&'a self, path: &'a Path, bytes: &'a [u8]) -> ExecFuture<'a, ()>;
    fn glob_at<'a>(&'a self, root: &'a Path, pattern: &'a str) -> ExecFuture<'a, Vec<PathBuf>>;
    fn grep_at<'a>(&'a self, root: &'a Path, needle: &'a [u8]) -> ExecFuture<'a, Vec<GrepMatch>>;
}

impl<E: Executor> ErasedExecutor for E {
    fn spawn(&self, command: CommandSpec) -> ExecFuture<'_, Box<dyn ChildProcess>> {
        Box::pin(
            async move { Ok(Box::new(self.spawn_cmd(command).await?) as Box<dyn ChildProcess>) },
        )
    }

    fn pty(&self, command: CommandSpec, size: PtySize) -> ExecFuture<'_, ErasedPty> {
        Box::pin(async move {
            let (reader, control) = self.open_pty(command, size).await?.into_parts();
            let reader: Box<dyn PtyReader> = Box::new(reader);
            let control: Box<dyn PtyControl> = Box::new(control);
            Ok(PtyProcess::new(reader, control))
        })
    }

    fn read<'a>(&'a self, path: &'a Path) -> ExecFuture<'a, Vec<u8>> {
        Box::pin(self.read_file(path))
    }

    fn write<'a>(&'a self, path: &'a Path, bytes: &'a [u8]) -> ExecFuture<'a, ()> {
        Box::pin(self.write_file(path, bytes))
    }

    fn glob_at<'a>(&'a self, root: &'a Path, pattern: &'a str) -> ExecFuture<'a, Vec<PathBuf>> {
        Box::pin(self.glob(root, pattern))
    }

    fn grep_at<'a>(&'a self, root: &'a Path, needle: &'a [u8]) -> ExecFuture<'a, Vec<GrepMatch>> {
        Box::pin(self.grep(root, needle))
    }
}

pub struct DynExecutor(Box<dyn ErasedExecutor>);

impl DynExecutor {
    pub fn new(executor: impl Executor + 'static) -> Self {
        Self(Box::new(executor))
    }
}

impl Executor for DynExecutor {
    type Process = Box<dyn ChildProcess>;
    type PtyReader = Box<dyn PtyReader>;
    type PtyControl = Box<dyn PtyControl>;

    async fn spawn_cmd(&self, command: CommandSpec) -> Result<Self::Process> {
        self.0.spawn(command).await
    }

    async fn open_pty(&self, command: CommandSpec, size: PtySize) -> Result<ErasedPty> {
        self.0.pty(command, size).await
    }

    async fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        self.0.read(path).await
    }

    async fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.0.write(path, bytes).await
    }

    async fn glob(&self, root: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        self.0.glob_at(root, pattern).await
    }

    async fn grep(&self, root: &Path, needle: &[u8]) -> Result<Vec<GrepMatch>> {
        self.0.grep_at(root, needle).await
    }
}

/// A Unix executor with explicit filesystem and child-process policies.
#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
pub struct LocalExecutor {
    paths: PathPolicy,
    sandbox: PlatformSandbox,
}

#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
impl LocalExecutor {
    pub fn new(paths: PathPolicy, sandbox: PlatformSandbox) -> Self {
        Self { paths, sandbox }
    }

    fn open_cwd(&self, command: &CommandSpec) -> Result<Option<std::fs::File>> {
        command
            .cwd
            .as_deref()
            .map(|dir| self.paths.open_dir_anchored(dir))
            .transpose()
    }
}

#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
impl Executor for LocalExecutor {
    type Process = LocalProcess;
    type PtyReader = LocalPtyReader;
    type PtyControl = LocalPtyControl;

    async fn spawn_cmd(&self, command: CommandSpec) -> Result<Self::Process> {
        let cwd = self.open_cwd(&command)?;
        process::spawn_cmd(command, cwd, &self.sandbox)
    }

    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Self::PtyReader, Self::PtyControl>> {
        let cwd = self.open_cwd(&command)?;
        process::open_pty(command, cwd, size, &self.sandbox)
    }

    async fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        self.paths.read_file(path)
    }

    async fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.paths.write_file(path, bytes)
    }

    async fn glob(&self, root: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        self.paths.glob(root, pattern)
    }

    async fn grep(&self, root: &Path, needle: &[u8]) -> Result<Vec<GrepMatch>> {
        self.paths.grep(root, needle)
    }
}

#[cfg(all(test, feature = "local", any(target_os = "linux", target_os = "macos")))]
mod tests {
    use futures_executor::block_on;

    use super::*;

    #[test]
    fn workspace_sandbox_rejects_sibling_reads_and_writes() {
        use std::os::unix::fs::PermissionsExt;

        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let parent = temp.path().canonicalize().unwrap();
            let root = parent.join("workspace \"owned\"");
            let sibling = parent.join("private.txt");
            let new_file = parent.join("unauthorized-write");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(&sibling, b"private").unwrap();
            std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::os::unix::fs::symlink(&sibling, root.join("link")).unwrap();
            let executor = LocalExecutor::new(
                PathPolicy::new([root.clone()]).unwrap(),
                PlatformSandbox::Workspace { root: root.clone() },
            );
            let mut process = executor.spawn_cmd(CommandSpec {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "if /bin/cat \"$1\" || /bin/cat link; then exit 21; fi; if (printf outside > \"$1\") || (printf outside > \"$2\") || /bin/chmod 600 \"$1\"; then exit 22; fi; printf inside > result".into(),
                    "workspace-test".into(), sibling.to_string_lossy().into_owned(), new_file.to_string_lossy().into_owned(),
                ],
                env: BTreeMap::new(), cwd: Some(root.clone()),
            }).await.unwrap();
            assert_eq!(process.wait().unwrap().code, Some(0));
            assert_eq!(std::fs::read(root.join("result")).unwrap(), b"inside");
            assert_eq!(std::fs::read(&sibling).unwrap(), b"private");
            assert_eq!(
                sibling.metadata().unwrap().permissions().mode() & 0o777,
                0o644
            );
            assert!(!new_file.exists());
        });
    }

    #[test]
    fn workspace_sandbox_fails_closed_on_a_mismatched_directory() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let parent = temp.path().canonicalize().unwrap();
            let root = parent.join("registered");
            std::fs::create_dir(&root).unwrap();
            let executor = LocalExecutor::new(
                PathPolicy::new([parent.clone()]).unwrap(),
                PlatformSandbox::Workspace { root },
            );
            let result = executor
                .spawn_cmd(CommandSpec {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "printf uncaged > marker".into()],
                    env: BTreeMap::new(),
                    cwd: Some(parent.clone()),
                })
                .await;
            assert!(matches!(
                result,
                Err(SandboxError::Invalid(
                    "workspace confinement root does not match the cwd"
                ))
            ));
            assert!(!parent.join("marker").exists());
        });
    }

    #[test]
    fn workspace_sandbox_rejects_unix_ipc_even_inside_the_root() {
        use std::os::unix::net::{UnixListener, UnixStream};

        const SOCKET_ENV: &str = "OCTOII_SANDBOX_TEST_SOCKET";
        if let Some(socket) = std::env::var_os(SOCKET_ENV) {
            let error = UnixStream::connect(socket).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            return;
        }
        block_on(async {
            let temp = tempfile::tempdir_in("/tmp").unwrap();
            let root = temp.path().canonicalize().unwrap();
            let socket = root.join("host.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let program = root.join("ipc-probe");
            std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
            let executor = LocalExecutor::new(
                PathPolicy::new([root.clone()]).unwrap(),
                PlatformSandbox::Workspace { root: root.clone() },
            );
            let mut child = executor
                .spawn_cmd(CommandSpec {
                    program,
                    args: vec![
                        "--exact".into(),
                        "tests::workspace_sandbox_rejects_unix_ipc_even_inside_the_root".into(),
                    ],
                    env: [(SOCKET_ENV.into(), socket.to_string_lossy().into_owned())].into(),
                    cwd: Some(root),
                })
                .await
                .unwrap();
            assert_eq!(child.wait().unwrap().code, Some(0));
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        });
    }

    #[test]
    fn erased_executor_keeps_files_and_child_cwd_under_policy() {
        block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let paths = PathPolicy::new([root.clone()]).unwrap();
            let executor = DynExecutor::new(LocalExecutor::new(paths, PlatformSandbox::None));
            let path = root.join("status.txt");
            executor.write_file(&path, b"ready\n").await.unwrap();
            assert_eq!(
                executor.read_file(&path).await.unwrap(),
                b"ready\n".as_slice()
            );
            assert_eq!(executor.glob(&root, "*.txt").await.unwrap(), [path]);
            assert_eq!(executor.grep(&root, b"ready").await.unwrap()[0].line, 1);

            let mut child = executor
                .spawn_cmd(CommandSpec {
                    program: PathBuf::from("/bin/sh"),
                    args: vec!["-c".into(), "test -f status.txt".into()],
                    env: BTreeMap::new(),
                    cwd: Some(root),
                })
                .await
                .unwrap();
            assert_eq!(
                child.wait().unwrap(),
                ProcessExit {
                    code: Some(0),
                    signal: None
                }
            );
        });
    }

    #[test]
    fn scoped_sandbox_enforces_multi_mount_rw_ro_and_sibling_isolation() {
        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let parent = temp.path().canonicalize().unwrap();
            let rw_dir = parent.join("rw");
            let ro_dir = parent.join("ro");
            let outside_dir = parent.join("secret");
            std::fs::create_dir(&rw_dir).unwrap();
            std::fs::create_dir(&ro_dir).unwrap();
            std::fs::create_dir(&outside_dir).unwrap();
            std::fs::write(ro_dir.join("data.txt"), b"readonly-ok").unwrap();
            std::fs::write(outside_dir.join("hidden.txt"), b"top-secret").unwrap();

            let policy = ScopedPolicy {
                cwd: rw_dir.clone(),
                mounts: vec![
                    ScopedMount {
                        path: rw_dir.clone(),
                        writable: true,
                    },
                    ScopedMount {
                        path: ro_dir.clone(),
                        writable: false,
                    },
                ],
                net: SandboxNetPolicy::None,
            };
            let executor = LocalExecutor::new(
                PathPolicy::new([rw_dir.clone(), ro_dir.clone()]).unwrap(),
                PlatformSandbox::Scoped(policy),
            );

            let script = r#"
                # 1. Reading RO mount must succeed
                if [ "$(/bin/cat "$1/data.txt")" != "readonly-ok" ]; then exit 11; fi
                # 2. Writing RO mount must fail
                if (printf nope > "$1/blocked.txt") 2>/dev/null; then exit 12; fi
                # 3. Reading unmounted sibling must fail
                if /bin/cat "$2/hidden.txt" >/dev/null 2>&1; then exit 13; fi
                # 4. Writing RW mount must succeed
                printf written > ok.txt
            "#;
            let mut proc = executor
                .spawn_cmd(CommandSpec {
                    program: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        script.into(),
                        "scoped-fs".into(),
                        ro_dir.to_string_lossy().into_owned(),
                        outside_dir.to_string_lossy().into_owned(),
                    ],
                    env: BTreeMap::new(),
                    cwd: Some(rw_dir.clone()),
                })
                .await
                .unwrap();
            assert_eq!(proc.wait().unwrap().code, Some(0));
            assert_eq!(std::fs::read(rw_dir.join("ok.txt")).unwrap(), b"written");
            assert!(!ro_dir.join("blocked.txt").exists());
        });
    }

    #[test]
    fn scoped_sandbox_enforces_net_none_and_proxy_only_port_filtering() {
        use std::net::{TcpListener, TcpStream};

        const PROBE_ALLOWED_ENV: &str = "OCTOII_SANDBOX_NET_ALLOWED";
        const PROBE_BLOCKED_ENV: &str = "OCTOII_SANDBOX_NET_BLOCKED";
        if let Some(blocked) = std::env::var_os(PROBE_BLOCKED_ENV) {
            let blocked_addr = blocked.to_string_lossy();
            assert!(
                TcpStream::connect(&*blocked_addr).is_err(),
                "blocked port {blocked_addr} must not be reachable"
            );
            if let Some(allowed) = std::env::var_os(PROBE_ALLOWED_ENV) {
                let allowed_addr = allowed.to_string_lossy();
                TcpStream::connect(&*allowed_addr)
                    .expect("allowed proxy port must be reachable");
            }
            return;
        }

        block_on(async {
            let temp = tempfile::tempdir_in("/tmp").unwrap();
            let root = temp.path().canonicalize().unwrap();
            let probe_bin = root.join("net-probe");
            std::fs::copy(std::env::current_exe().unwrap(), &probe_bin).unwrap();

            let allowed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let blocked_listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let allowed_addr = allowed_listener.local_addr().unwrap();
            let blocked_addr = blocked_listener.local_addr().unwrap();

            // 1. NetPolicy::None blocks TCP completely.
            let exec_none = LocalExecutor::new(
                PathPolicy::new([root.clone()]).unwrap(),
                PlatformSandbox::Scoped(ScopedPolicy {
                    cwd: root.clone(),
                    mounts: vec![ScopedMount {
                        path: root.clone(),
                        writable: true,
                    }],
                    net: SandboxNetPolicy::None,
                }),
            );
            let mut c1 = exec_none
                .spawn_cmd(CommandSpec {
                    program: probe_bin.clone(),
                    args: vec![
                        "--exact".into(),
                        "tests::scoped_sandbox_enforces_net_none_and_proxy_only_port_filtering"
                            .into(),
                    ],
                    env: [(PROBE_BLOCKED_ENV.into(), blocked_addr.to_string())].into(),
                    cwd: Some(root.clone()),
                })
                .await
                .unwrap();
            assert_eq!(c1.wait().unwrap().code, Some(0));

            // 2. NetPolicy::ProxyOnly { loopback_port: Some(allowed) } permits ONLY allowed port.
            #[cfg(target_os = "macos")]
            {
                let exec_proxy = LocalExecutor::new(
                    PathPolicy::new([root.clone()]).unwrap(),
                    PlatformSandbox::Scoped(ScopedPolicy {
                        cwd: root.clone(),
                        mounts: vec![ScopedMount {
                            path: root.clone(),
                            writable: true,
                        }],
                        net: SandboxNetPolicy::ProxyOnly {
                            loopback_port: Some(allowed_addr.port()),
                            unix_socket: None,
                        },
                    }),
                );
                let mut c2 = exec_proxy
                    .spawn_cmd(CommandSpec {
                        program: probe_bin,
                        args: vec![
                            "--exact".into(),
                            "tests::scoped_sandbox_enforces_net_none_and_proxy_only_port_filtering"
                                .into(),
                        ],
                        env: [
                            (PROBE_ALLOWED_ENV.into(), allowed_addr.to_string()),
                            (PROBE_BLOCKED_ENV.into(), blocked_addr.to_string()),
                        ]
                        .into(),
                        cwd: Some(root),
                    })
                    .await
                    .unwrap();
                assert_eq!(c2.wait().unwrap().code, Some(0));
            }
        });
    }
}
