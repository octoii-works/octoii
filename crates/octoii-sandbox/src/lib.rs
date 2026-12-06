//! Storage-independent command, terminal, and descriptor-relative filesystem execution.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;

#[cfg(feature = "signed-approval")]
pub mod approval;
#[cfg(all(feature = "local", unix))]
mod path;
#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
mod process;
#[cfg(feature = "remote")]
pub mod remote;

#[cfg(all(feature = "local", unix))]
pub use path::PathPolicy;
#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
pub use process::{
    LandlockAccess, LandlockRule, LocalProcess, LocalPtyControl, LocalPtyReader, PlatformSandbox,
    SeccompPolicy, reap_orphan,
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
    pub bytes: Bytes,
}

pub trait ChildProcess {
    fn identity(&self) -> ProcessIdentity;
    fn try_wait(&mut self) -> Result<Option<ProcessExit>>;
    fn wait(&mut self) -> Result<ProcessExit>;
    fn terminate(&mut self) -> Result<()>;

    /// Write to a managed terminal. A write can be partial or would block.
    #[cfg(feature = "remote")]
    fn write_stdin(&mut self, _data: &[u8]) -> Result<usize> {
        Err(SandboxError::Unsupported(
            "process has no managed terminal input",
        ))
    }

    /// Submit one visible canonical line, sampling the owned PTY immediately
    /// before the nonblocking write. Backends without such a sample fail closed.
    #[cfg(feature = "remote")]
    fn inject_terminal_line(&mut self, _line: &[u8]) -> Result<()> {
        Err(SandboxError::Unsupported(
            "process has no visible canonical terminal input",
        ))
    }

    #[cfg(feature = "remote")]
    fn resize_pty(&mut self, _size: PtySize) -> Result<()> {
        Err(SandboxError::Unsupported("process has no managed terminal"))
    }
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
    /// Launch a process with bounded pipe or terminal output.
    #[cfg(feature = "remote")]
    async fn spawn_managed(
        &self,
        launch: remote::ManagedLaunch,
        output: remote::ProcessOutput,
    ) -> Result<Self::Process>;
    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Self::PtyReader, Self::PtyControl>>;
    async fn read_file(&self, path: &Path) -> Result<Bytes>;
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

    #[cfg(feature = "remote")]
    fn write_stdin(&mut self, data: &[u8]) -> Result<usize> {
        (**self).write_stdin(data)
    }

    #[cfg(feature = "remote")]
    fn inject_terminal_line(&mut self, line: &[u8]) -> Result<()> {
        (**self).inject_terminal_line(line)
    }

    #[cfg(feature = "remote")]
    fn resize_pty(&mut self, size: PtySize) -> Result<()> {
        (**self).resize_pty(size)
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
    #[cfg(feature = "remote")]
    fn launch(
        &self,
        launch: remote::ManagedLaunch,
        output: remote::ProcessOutput,
    ) -> ExecFuture<'_, Box<dyn ChildProcess>>;
    fn pty(&self, command: CommandSpec, size: PtySize) -> ExecFuture<'_, ErasedPty>;
    fn read<'a>(&'a self, path: &'a Path) -> ExecFuture<'a, Bytes>;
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

    #[cfg(feature = "remote")]
    fn launch(
        &self,
        launch: remote::ManagedLaunch,
        output: remote::ProcessOutput,
    ) -> ExecFuture<'_, Box<dyn ChildProcess>> {
        Box::pin(async move {
            Ok(Box::new(self.spawn_managed(launch, output).await?) as Box<dyn ChildProcess>)
        })
    }

    fn pty(&self, command: CommandSpec, size: PtySize) -> ExecFuture<'_, ErasedPty> {
        Box::pin(async move {
            let (reader, control) = self.open_pty(command, size).await?.into_parts();
            let reader: Box<dyn PtyReader> = Box::new(reader);
            let control: Box<dyn PtyControl> = Box::new(control);
            Ok(PtyProcess::new(reader, control))
        })
    }

    fn read<'a>(&'a self, path: &'a Path) -> ExecFuture<'a, Bytes> {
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

    #[cfg(feature = "remote")]
    async fn spawn_managed(
        &self,
        launch: remote::ManagedLaunch,
        output: remote::ProcessOutput,
    ) -> Result<Self::Process> {
        self.0.launch(launch, output).await
    }

    async fn open_pty(&self, command: CommandSpec, size: PtySize) -> Result<ErasedPty> {
        self.0.pty(command, size).await
    }

    async fn read_file(&self, path: &Path) -> Result<Bytes> {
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
    #[cfg(feature = "remote")]
    managed_directory: Option<([u8; 32], PathBuf, std::fs::File)>,
}

#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
impl LocalExecutor {
    pub fn new(paths: PathPolicy, sandbox: PlatformSandbox) -> Self {
        Self {
            paths,
            sandbox,
            #[cfg(feature = "remote")]
            managed_directory: None,
        }
    }

    /// Pin the host-prepared cwd to the exact signed launch context.
    #[cfg(feature = "remote")]
    pub fn set_managed_directory(&mut self, directory: Option<([u8; 32], PathBuf, std::fs::File)>) {
        self.managed_directory = directory;
    }

    fn open_cwd(&self, command: &CommandSpec) -> Result<Option<std::fs::File>> {
        command
            .cwd
            .as_deref()
            .map(|dir| self.paths.open_dir(dir))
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

    #[cfg(feature = "remote")]
    async fn spawn_managed(
        &self,
        launch: remote::ManagedLaunch,
        output: remote::ProcessOutput,
    ) -> Result<Self::Process> {
        let workspace_policy;
        let (cwd, sandbox) = if launch.context.is_empty() {
            (self.open_cwd(&launch.command)?, &self.sandbox)
        } else {
            let (_, root, directory) = self
                .managed_directory
                .as_ref()
                .filter(|(digest, _, _)| *digest == *blake3::hash(&launch.context).as_bytes())
                .ok_or(SandboxError::Invalid(
                    "managed checkout is not authorized for this launch",
                ))?;
            let sandbox = if matches!(self.sandbox, PlatformSandbox::Workspace { .. }) {
                workspace_policy = PlatformSandbox::Workspace { root: root.clone() };
                &workspace_policy
            } else {
                &self.sandbox
            };
            (Some(directory.try_clone()?), sandbox)
        };
        process::spawn_managed(launch, cwd, sandbox, output)
    }

    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Self::PtyReader, Self::PtyControl>> {
        let cwd = self.open_cwd(&command)?;
        process::open_pty(command, cwd, size, &self.sandbox)
    }

    async fn read_file(&self, path: &Path) -> Result<Bytes> {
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

    #[cfg(feature = "remote")]
    #[test]
    fn workspace_sandbox_allows_configuration_of_the_managed_pty() {
        use crate::remote::{ManagedLaunch, OutputStream, ProcessOutput};
        use std::num::NonZeroUsize;

        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let executor = LocalExecutor::new(
                PathPolicy::new([root.clone()]).unwrap(),
                PlatformSandbox::Workspace { root: root.clone() },
            );
            let stty = ["/bin/stty", "/usr/bin/stty"]
                .into_iter()
                .find(|path| Path::new(path).is_file())
                .unwrap();
            let launch = ManagedLaunch::pty(
                CommandSpec {
                    program: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "\"$1\" -echo && \"$1\" echo && printf configured > marker".into(),
                        "pty-test".into(),
                        stty.into(),
                    ],
                    env: BTreeMap::new(),
                    cwd: Some(root.clone()),
                },
                PtySize { rows: 24, cols: 80 },
            );
            let output = ProcessOutput::open(NonZeroUsize::new(1024).unwrap(), launch.mode);
            let mut child = executor
                .spawn_managed(launch, output.clone())
                .await
                .unwrap();
            assert_eq!(
                child.wait().unwrap().code,
                Some(0),
                "{}",
                String::from_utf8_lossy(
                    &output.read(OutputStream::Terminal, 0, 1024).unwrap().data
                )
            );
            assert_eq!(std::fs::read(root.join("marker")).unwrap(), b"configured");
        });
    }

    #[cfg(feature = "remote")]
    #[test]
    fn managed_context_binds_the_host_pinned_working_directory() {
        use crate::remote::{
            LaunchMode, ManagedLaunch, ProcessOutput, RemoteEffectKey, managed_action_digest,
        };
        use std::num::NonZeroUsize;

        block_on(async {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().canonicalize().unwrap();
            let root = parent.join("shared");
            let checkout = parent.join("checkout");
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(&checkout).unwrap();
            let shared_file = root.join("shared-file");
            std::fs::write(&shared_file, b"shared").unwrap();
            let mut executor = LocalExecutor::new(
                PathPolicy::new([root.clone()]).unwrap(),
                PlatformSandbox::Workspace { root: root.clone() },
            );
            let mut launch = ManagedLaunch::pipes(CommandSpec {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "if /bin/cat \"$1\"; then exit 21; fi; printf ready > marker".into(),
                    "workspace-test".into(),
                    shared_file.to_string_lossy().into_owned(),
                ],
                env: BTreeMap::new(),
                cwd: Some(root.clone()),
            });
            let key = RemoteEffectKey {
                scope_id: [1; 16],
                effect_id: [2; 16],
                idempotency_key: [3; 16],
                fencing_epoch: 1,
            };
            let plain = managed_action_digest(&key, &launch).unwrap();
            launch.context = Bytes::from_static(b"expected worktree");
            assert_ne!(managed_action_digest(&key, &launch).unwrap(), plain);
            let output = || ProcessOutput::open(NonZeroUsize::new(512).unwrap(), LaunchMode::Pipes);
            assert!(
                executor
                    .spawn_managed(launch.clone(), output())
                    .await
                    .is_err()
            );
            executor.set_managed_directory(Some((
                *blake3::hash(b"different worktree").as_bytes(),
                checkout.clone(),
                std::fs::File::open(&checkout).unwrap(),
            )));
            assert!(
                executor
                    .spawn_managed(launch.clone(), output())
                    .await
                    .is_err()
            );
            executor.set_managed_directory(Some((
                *blake3::hash(&launch.context).as_bytes(),
                checkout.clone(),
                std::fs::File::open(&checkout).unwrap(),
            )));
            let mut child = executor.spawn_managed(launch, output()).await.unwrap();
            assert_eq!(child.wait().unwrap().code, Some(0));
            assert_eq!(std::fs::read(checkout.join("marker")).unwrap(), b"ready");
            assert!(!root.join("marker").exists());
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
}
