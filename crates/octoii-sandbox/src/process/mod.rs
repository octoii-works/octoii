use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus};

use crate::{ChildProcess, CommandSpec, ProcessExit, ProcessIdentity};
use crate::{Result, SandboxError};

mod capture;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod mcp;
mod pty;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;

pub use capture::{OutputChannel, OutputSink};
pub use mcp::{McpCommand, McpPipes, McpWorkspace};
use pty::PtyTerminal;
pub(crate) use pty::open_pty;
pub use pty::{LocalPtyControl, LocalPtyReader};

/// A canonical directory mount inside [`ScopedPolicy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedMount {
    pub path: PathBuf,
    pub writable: bool,
}

/// Monotonic network confinement policy for [`ScopedPolicy`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SandboxNetPolicy {
    /// Deny all outbound and inbound sockets.
    #[default]
    None,
    /// Allow outbound connections only to the host's loopback `vault.proxy` port
    /// and/or an explicit local Unix socket path.
    ProxyOnly {
        loopback_port: Option<u16>,
        unix_socket: Option<PathBuf>,
    },
    /// Permit outbound TCP/UDP networking and system DNS resolution.
    Full,
}

/// Multi-mount filesystem and network confinement policy derived from `FsScope` + `NetScope`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedPolicy {
    pub cwd: PathBuf,
    pub mounts: Vec<ScopedMount>,
    pub net: SandboxNetPolicy,
}

impl ScopedPolicy {
    pub fn workspace(root: PathBuf) -> Self {
        Self {
            cwd: root.clone(),
            mounts: vec![ScopedMount {
                path: root,
                writable: true,
            }],
            net: SandboxNetPolicy::None,
        }
    }
}

/// An explicit policy for the subprocess. Paths and Seatbelt profiles are supplied
/// by the executor's caller and should come from trusted configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformSandbox {
    /// Run with process-group isolation and the caller's OS privileges.
    None,
    /// Limit a managed command to its exact working directory and system runtime files.
    Workspace { root: PathBuf },
    /// Limit a managed command to an explicit multi-mount `FsScope` and `NetScope`.
    Scoped(ScopedPolicy),
    /// Run through the system Seatbelt launcher on macOS.
    Seatbelt { profile: String },
    /// Apply both policies on Linux. Landlock requires ABI 3 or later.
    Linux {
        landlock: Vec<LandlockRule>,
        seccomp: SeccompPolicy,
    },
}

/// Grant access to an inode and, for a directory, the hierarchy under it.
/// The absolute path is resolved when preparing the child, including symlinks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandlockRule {
    pub path: PathBuf,
    pub access: LandlockAccess,
}

/// Grants apply to the supported Landlock filesystem operations.
/// Write access never grants creation of block or character devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandlockAccess {
    Read,
    ReadExecute,
    ReadWrite,
    ReadWriteExecute,
}

/// Native Linux syscall allowlist, restricted to the architecture's sandbox table.
/// Omitted calls fail closed. The command and its loader must be able to run
/// with the selected calls. Default selects the complete sandbox table.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(target_os = "macos", derive(Default))]
pub struct SeccompPolicy {
    pub allowed_syscalls: Vec<libc::c_long>,
}

#[cfg(target_os = "linux")]
impl Default for SeccompPolicy {
    fn default() -> Self {
        Self {
            allowed_syscalls: platform::default_syscalls(),
        }
    }
}

/// Owns the wait status of the process-group leader. The caller must leave
/// reaping this child to the handle and keep SIGCHLD waitable.
///
/// Waiting and dropping the handle clean up the original process group.
/// A descendant that creates or joins a different group has a separate lifetime.
#[derive(Debug)]
pub struct LocalProcess {
    child: Child,
    identity: ProcessIdentity,
    exit: Option<ProcessExit>,
    terminal: Option<PtyTerminal>,
    output: Option<capture::Drain>,
    #[cfg(target_os = "linux")]
    owner: Option<std::sync::mpsc::Sender<()>>,
}

impl LocalProcess {
    fn spawn(command: Command, terminal: Option<PtyTerminal>) -> Result<Self> {
        require_waitable_children()?;
        #[cfg(target_os = "linux")]
        let (mut child, owner) = platform::spawn_owned(command)?;
        #[cfg(target_os = "macos")]
        let mut command = command;
        #[cfg(target_os = "macos")]
        let mut child = command.spawn()?;
        // Release the parent's copies of slave stdio before handling exit.
        #[cfg(target_os = "macos")]
        drop(command);
        let pid = child.id() as libc::pid_t;
        let identity = observe_exit(pid, libc::WNOHANG)
            .and_then(|_| snapshot_for_child(pid))
            .map(|snapshot| snapshot.identity);
        match identity {
            Ok(identity) => Ok(Self {
                child,
                identity,
                exit: None,
                terminal,
                output: None,
                #[cfg(target_os = "linux")]
                owner: Some(owner),
            }),
            Err(error) => {
                // A successful spawn established the group before exec. Wait
                // ownership keeps its number reserved during failed setup.
                if let Ok(exited) = observe_exit(pid, libc::WNOHANG)
                    && (signal_group(pid).is_ok() || exited)
                {
                    let _ = reap_terminated(&mut child, terminal.as_ref());
                }
                Err(error)
            }
        }
    }

    fn signal(&self) -> Result<()> {
        let pid = self.identity.pid as libc::pid_t;
        verify_identity(self.identity, &snapshot_for_child(pid)?)?;
        signal_group(pid)?;
        Ok(())
    }

    fn reap(&mut self) -> Result<ProcessExit> {
        let status = self.child.wait()?;
        self.record_exit(status)
    }

    fn record_exit(&mut self, status: ExitStatus) -> Result<ProcessExit> {
        let exit = process_exit(status);
        self.exit = Some(exit);
        #[cfg(target_os = "linux")]
        drop(self.owner.take());
        if let Some(drain) = self.output.take() {
            drain.finish()?;
        }
        Ok(exit)
    }

    fn live_terminal(&self) -> Result<&PtyTerminal> {
        let terminal = self.terminal.as_ref().ok_or(SandboxError::Unsupported(
            "process has no controlling terminal",
        ))?;
        let pid = self.identity.pid as libc::pid_t;
        if self.exit.is_some() || observe_exit(pid, libc::WNOHANG)? {
            return Err(SandboxError::ProcessChanged);
        }
        verify_identity(self.identity, &snapshot_for_child(pid)?)?;
        Ok(terminal)
    }

    #[cfg(target_os = "macos")]
    fn wait_for_terminal_drain(&self) -> Result<()> {
        let Some(drain) = self.output.as_ref().filter(|_| self.terminal.is_some()) else {
            return Ok(());
        };
        let pid = self.identity.pid as libc::pid_t;
        // XNU can hold a killed terminal leader in exit until pending output
        // is drained. Give the capture worker ownership of that tail. If it
        // fails, the existing forced-exit path can release the terminal.
        while !drain.is_finished() && !observe_exit(pid, libc::WNOHANG)? {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Ok(())
    }
}

impl ChildProcess for LocalProcess {
    fn identity(&self) -> ProcessIdentity {
        self.identity
    }

    fn try_wait(&mut self) -> Result<Option<ProcessExit>> {
        if let Some(exit) = self.exit {
            return Ok(Some(exit));
        }
        if observe_exit(self.identity.pid as libc::pid_t, libc::WNOHANG)? {
            self.signal()?;
            return self.reap().map(Some);
        }
        Ok(None)
    }

    fn wait(&mut self) -> Result<ProcessExit> {
        if let Some(exit) = self.exit {
            return Ok(exit);
        }
        observe_exit(self.identity.pid as libc::pid_t, 0)?;
        self.signal()?;
        self.reap()
    }

    fn terminate(&mut self) -> Result<()> {
        let cancel = self
            .terminal
            .as_ref()
            .map_or(Ok(()), PtyTerminal::cancel_reader);
        if self.exit.is_none() {
            observe_exit(self.identity.pid as libc::pid_t, libc::WNOHANG)?;
            self.signal()?;
            #[cfg(target_os = "macos")]
            self.wait_for_terminal_drain()?;
            let status = reap_terminated(&mut self.child, self.terminal.as_ref())?;
            self.record_exit(status)?;
        }
        Ok(cancel?)
    }
}

impl LocalProcess {
    /// Write to the live pseudoterminal. Input can be partial or would block.
    pub fn write_terminal(&mut self, data: &[u8]) -> Result<usize> {
        use std::io::Write;
        let terminal = self.live_terminal()?;
        Ok((&*terminal.master).write(data)?)
    }

    /// Write one visible canonical line if the live terminal mode permits it.
    pub fn submit_terminal_line(&mut self, line: &[u8]) -> Result<()> {
        let terminal = self.live_terminal()?;
        pty::inject_line(&terminal.master, line)
    }

    pub fn resize_terminal(&mut self, size: crate::PtySize) -> Result<()> {
        let terminal = self.live_terminal()?;
        Ok(pty::resize_pty(&terminal.master, size)?)
    }

    /// Launch with nonblocking capture from the process's separate pipe readers.
    pub fn spawn_captured_pipes(
        spec: CommandSpec,
        cwd: Option<File>,
        sandbox: &PlatformSandbox,
        output: impl OutputSink,
    ) -> Result<Self> {
        use std::process::Stdio;
        let mut command = prepare_command(spec, cwd, sandbox, None)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = Self::spawn(command, None)?;
        let stdout = process.child.stdout.take().expect("piped stdout");
        let stderr = process.child.stderr.take().expect("piped stderr");
        process.output = Some(capture::Drain::spawn_pipes(
            stdout.into(),
            stderr.into(),
            output,
        )?);
        Ok(process)
    }

    /// Launch with merged, nonblocking capture of the controlling pseudoterminal.
    pub fn spawn_captured_pty(
        spec: CommandSpec,
        cwd: Option<File>,
        size: crate::PtySize,
        sandbox: &PlatformSandbox,
        output: impl OutputSink,
    ) -> Result<Self> {
        let mut process = pty::launch_terminal(spec, cwd, size, sandbox, None)?;
        let master = std::sync::Arc::clone(&process.terminal.as_ref().expect("PTY launch").master);
        process.output = Some(capture::Drain::spawn_terminal(master, output)?);
        Ok(process)
    }
}

impl Drop for LocalProcess {
    fn drop(&mut self) {
        if self.terminate().is_err()
            && self.exit.is_none()
            && matches!(
                observe_exit(self.identity.pid as libc::pid_t, libc::WNOHANG),
                Ok(true)
            )
        {
            let _ = self.reap();
        }
    }
}

pub(crate) fn spawn_cmd(
    spec: CommandSpec,
    cwd: Option<File>,
    sandbox: &PlatformSandbox,
) -> Result<LocalProcess> {
    let command = prepare_command(spec, cwd, sandbox, None)?;
    LocalProcess::spawn(command, None)
}

fn reap_terminated(child: &mut Child, terminal: Option<&PtyTerminal>) -> Result<ExitStatus> {
    if let Some(terminal) = terminal {
        return terminal.reap_terminated(child);
    }
    Ok(child.wait()?)
}

fn prepare_command(
    spec: CommandSpec,
    cwd: Option<File>,
    sandbox: &PlatformSandbox,
    tty: Option<&File>,
) -> Result<Command> {
    match sandbox {
        PlatformSandbox::Workspace { root } => {
            let directory = cwd.as_ref().ok_or(SandboxError::Invalid(
                "workspace confinement requires a pinned cwd",
            ))?;
            validate_workspace_directory(root, directory)?;
        }
        PlatformSandbox::Scoped(policy) => {
            let directory = cwd.as_ref().ok_or(SandboxError::Invalid(
                "scoped confinement requires a pinned cwd",
            ))?;
            validate_scoped_policy(policy, directory)?;
        }
        _ => {}
    }
    let (mut command, isolation) =
        platform::prepare(spec.program, &spec.env, sandbox, cwd.as_ref(), tty)?;
    command.args(spec.args).env_clear().envs(spec.env);
    prepare_child(&mut command, isolation, cwd, tty.is_some(), None)?;
    Ok(command)
}

fn validate_scoped_policy(policy: &ScopedPolicy, directory: &File) -> Result<()> {
    validate_workspace_directory(&policy.cwd, directory)?;
    if policy.mounts.is_empty() {
        return Err(SandboxError::Invalid(
            "scoped confinement requires at least one mount",
        ));
    }
    for mount in &policy.mounts {
        let meta = mount.path.symlink_metadata()?;
        if !mount.path.is_absolute() || !meta.is_dir() || mount.path.canonicalize()? != mount.path {
            return Err(SandboxError::Invalid(
                "scoped mount must be an existing canonical absolute directory",
            ));
        }
    }
    if !policy.mounts.iter().any(|m| policy.cwd.starts_with(&m.path)) {
        return Err(SandboxError::Invalid(
            "scoped cwd must lie within at least one mount",
        ));
    }
    if let SandboxNetPolicy::ProxyOnly {
        unix_socket: Some(sock),
        ..
    } = &policy.net
        && !sock.is_absolute()
    {
        return Err(SandboxError::Invalid(
            "scoped proxy unix_socket must be absolute",
        ));
    }
    Ok(())
}

fn validate_workspace_directory(root: &std::path::Path, directory: &File) -> Result<()> {
    let target = directory.metadata()?;
    let root_meta = root.symlink_metadata()?;
    if !root.is_absolute()
        || !root_meta.is_dir()
        || !target.is_dir()
        || root_meta.dev() != target.dev()
        || root_meta.ino() != target.ino()
        || root.canonicalize()? != root
    {
        return Err(SandboxError::Invalid(
            "workspace confinement root does not match the cwd",
        ));
    }
    Ok(())
}

/// Workspace confinement for a caller-owned native terminal. The caller has
/// already opened and verified the directory used for the child cwd.
pub struct WorkspaceExec {
    pub program: PathBuf,
    pub args: Vec<std::ffi::OsString>,
    isolation: platform::Isolation,
}

impl WorkspaceExec {
    /// # Safety
    ///
    /// The caller runs this in the forked child after descriptor-based chdir,
    /// immediately before exec with the prepared program and arguments. Clear
    /// environment variables except fixed non-secret process metadata.
    pub unsafe fn apply(&self) -> io::Result<()> {
        self.isolation.apply()
    }
}

pub fn prepare_workspace_exec(
    program: PathBuf,
    root: PathBuf,
    cwd: &File,
) -> Result<WorkspaceExec> {
    prepare_scoped_exec(program, ScopedPolicy::workspace(root), cwd)
}

pub fn prepare_scoped_exec(
    program: PathBuf,
    policy: ScopedPolicy,
    cwd: &File,
) -> Result<WorkspaceExec> {
    validate_scoped_policy(&policy, cwd)?;
    let (command, isolation) = platform::prepare(
        program,
        &Default::default(),
        &PlatformSandbox::Scoped(policy),
        Some(cwd),
        None,
    )?;
    Ok(WorkspaceExec {
        program: command.get_program().into(),
        args: command.get_args().map(Into::into).collect(),
        isolation,
    })
}

fn prepare_child(
    command: &mut Command,
    isolation: platform::Isolation,
    cwd: Option<File>,
    controlling_terminal: bool,
    control: Option<UnixStream>,
) -> Result<()> {
    let cwd = cwd.map(above_stdio).transpose()?;
    #[cfg(target_os = "linux")]
    let parent = platform::parent_pid();
    // SAFETY: the closure owns every descriptor and policy it uses. In the
    // child it only issues syscalls with preallocated arguments.
    unsafe {
        command.pre_exec(move || {
            #[cfg(target_os = "linux")]
            platform::bind_to_parent(
                parent,
                if control.is_some() {
                    libc::SIGTERM
                } else {
                    libc::SIGKILL
                },
            )?;
            #[cfg(target_os = "linux")]
            if control.is_some() {
                platform::drop_capabilities()?;
            }
            if let Some(dir) = &cwd {
                check(libc::fchdir(dir.as_raw_fd()))?;
            }
            if controlling_terminal {
                check(libc::setsid())?;
                check(libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0))?;
            } else {
                check(libc::setpgid(0, 0))?;
            }
            isolation.apply()?;
            if let Some(control) = &control {
                check(libc::fcntl(control.as_raw_fd(), libc::F_SETFD, 0))?;
            }
            Ok(())
        });
    }
    Ok(())
}

fn above_stdio<F: AsRawFd + From<OwnedFd>>(file: F) -> io::Result<F> {
    if file.as_raw_fd() > libc::STDERR_FILENO {
        return Ok(file);
    }
    // SAFETY: the borrowed descriptor stays open until duplication finishes.
    let duplicate = unsafe {
        libc::fcntl(
            file.as_raw_fd(),
            libc::F_DUPFD_CLOEXEC,
            libc::STDERR_FILENO + 1,
        )
    };
    check(duplicate)?;
    // SAFETY: fcntl returned a new, exclusively owned descriptor.
    Ok(F::from(unsafe { OwnedFd::from_raw_fd(duplicate) }))
}

fn owned_file(fd: RawFd) -> io::Result<File> {
    check(fd)?;
    // SAFETY: callers pass ownership of a newly opened descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn require_waitable_children() -> Result<()> {
    let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: a null action only queries the disposition. Success initializes
    // the supplied output.
    check(unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), action.as_mut_ptr()) })?;
    let action = unsafe { action.assume_init() };
    if action.sa_sigaction == libc::SIG_IGN || action.sa_flags & libc::SA_NOCLDWAIT != 0 {
        return Err(SandboxError::Unsupported("SIGCHLD discards child status"));
    }
    Ok(())
}

struct ProcessSnapshot {
    identity: ProcessIdentity,
    parent: libc::pid_t,
    group: libc::pid_t,
}

fn process_exit(status: ExitStatus) -> ProcessExit {
    ProcessExit {
        code: status.code(),
        signal: status.signal(),
    }
}

fn observe_exit(pid: libc::pid_t, flags: libc::c_int) -> Result<bool> {
    loop {
        // Darwin leaves siginfo untouched when WNOHANG finds no exit.
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: the output points to a zero-initialized siginfo_t. WNOWAIT
        // leaves an exited child available for identity checks and group
        // signaling before the actual wait.
        let result = check(unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT | flags,
            )
        });
        match result {
            Ok(()) => return Ok(unsafe { (*info.as_ptr()).si_pid() } == pid),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                return Err(SandboxError::ProcessChanged);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn snapshot_for_child(pid: libc::pid_t) -> Result<ProcessSnapshot> {
    let snapshot = platform::snapshot(pid)?;
    // SAFETY: getpid has no memory or ownership requirements.
    if snapshot.parent != unsafe { libc::getpid() } || snapshot.group != pid {
        return Err(SandboxError::ProcessChanged);
    }
    Ok(snapshot)
}

fn verify_identity(expected: ProcessIdentity, current: &ProcessSnapshot) -> Result<()> {
    if current.identity != expected || current.group != expected.pid as libc::pid_t {
        return Err(SandboxError::ProcessChanged);
    }
    Ok(())
}

fn signal_group(pid: libc::pid_t) -> io::Result<()> {
    // SAFETY: callers supply a verified group number greater than 1 whose
    // leader is their unreaped child.
    let result = check(unsafe { libc::kill(-pid, libc::SIGKILL) });
    match result {
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        #[cfg(target_os = "macos")]
        Err(error)
            if error.raw_os_error() == Some(libc::EPERM) && platform::group_has_exited(pid) =>
        {
            Ok(())
        }
        result => result,
    }
}

/// Terminate a group identified by its leader's PID and OS start time.
///
/// If the caller owns the leader's wait status, also reap it. Linux can
/// safely signal a non-child group through a pidfd on kernels with group
/// signaling support. In that case the OS-selected parent reaps the leader.
/// Use this only for identities without another active process handle.
pub fn reap_orphan(identity: ProcessIdentity) -> Result<()> {
    let pid = libc::pid_t::try_from(identity.pid)
        .ok()
        .filter(|pid| *pid > 1)
        .ok_or(SandboxError::Invalid("invalid process group leader PID"))?;
    match observe_exit(pid, libc::WNOHANG) {
        Ok(_) => {
            verify_identity(identity, &snapshot_for_child(pid)?)?;
            signal_group(pid)?;
            loop {
                // SAFETY: the verified group leader is a child of the caller.
                let result = check(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) });
                match result {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    result => return Ok(result?),
                }
            }
        }
        #[cfg(target_os = "linux")]
        Err(SandboxError::ProcessChanged) => platform::signal_orphan(pid, identity),
        #[cfg(target_os = "macos")]
        Err(SandboxError::ProcessChanged) => {
            verify_identity(identity, &platform::snapshot(pid)?)?;
            Err(SandboxError::Unsupported(
                "macOS cannot safely signal a non-child process group by identity",
            ))
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::process::Stdio;

    fn shell(script: &str) -> CommandSpec {
        CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: Default::default(),
            cwd: None,
        }
    }

    #[test]
    fn waits_for_short_lived_child_by_identity() -> Result<()> {
        let mut process = spawn_cmd(shell("exit 7"), None, &PlatformSandbox::None)?;
        let expected = ProcessExit {
            code: Some(7),
            signal: None,
        };
        assert!(process.identity().start_time > 0);
        assert_eq!(process.wait()?, expected);
        assert_eq!(process.try_wait()?, Some(expected));
        process.terminate()?;
        Ok(())
    }

    #[test]
    fn terminates_and_waits_for_a_live_process() -> Result<()> {
        let mut command = Command::new("/bin/sleep");
        command.arg("30").process_group(0);
        let mut child = LocalProcess::spawn(command, None)?;
        assert_eq!(child.try_wait()?, None);
        let identity = child.identity();
        child.terminate()?;
        assert_eq!(child.wait()?.signal, Some(libc::SIGKILL));
        assert!(matches!(
            reap_orphan(identity),
            Err(SandboxError::ProcessChanged)
        ));
        Ok(())
    }

    #[test]
    fn reaps_an_unmanaged_child_group() -> Result<()> {
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()?;
        let identity = snapshot_for_child(child.id() as libc::pid_t)?.identity;
        let stale = ProcessIdentity {
            start_time: identity.start_time.wrapping_add(1),
            ..identity
        };
        assert!(matches!(
            reap_orphan(stale),
            Err(SandboxError::ProcessChanged)
        ));
        assert!(child.try_wait()?.is_none());
        reap_orphan(identity)?;
        assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
        Ok(())
    }

    #[test]
    fn waiting_releases_a_pipe_held_open_by_background_group_members() -> Result<()> {
        let (mut reader, writer) = io::pipe()?;
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "trap '' HUP; /bin/sleep 30 & exit 7"])
            .stdout(Stdio::from(writer))
            .process_group(0);
        let mut process = LocalProcess::spawn(command, None)?;
        assert_eq!(process.wait()?.code, Some(7));
        let mut event = libc::pollfd {
            fd: reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: event points to one initialized poll descriptor.
        assert_eq!(unsafe { libc::poll(&raw mut event, 1, 5_000) }, 1);
        assert_eq!(reader.read(&mut [0])?, 0);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_applies_before_command_and_closes_inherited_descriptors() -> Result<()> {
        let fd = File::open("/dev/null")?;
        // SAFETY: fd is open. F_DUPFD deliberately creates an inheritable
        // descriptor to test the child's close-on-exec sweep.
        let inherited = owned_file(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD, 100) })?;
        let system_file = std::fs::canonicalize("/etc/hosts")?;
        let profile = format!(
            "(version 1) (allow default) (deny file-read-data (literal \"{}\"))",
            system_file.display()
        );
        let command = shell(&format!(
            "test ! -e /dev/fd/{} && ! /bin/cat /etc/hosts >/dev/null 2>&1",
            inherited.as_raw_fd()
        ));
        let mut process = spawn_cmd(command, None, &PlatformSandbox::Seatbelt { profile })?;
        assert_eq!(process.wait()?.code, Some(0));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_rejects_replacement_between_preparation_and_exec() -> Result<()> {
        use crate::PathPolicy;
        use std::fs;
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let parent = temp.path().canonicalize()?;
        let root = parent.join("workspace");
        let moved = parent.join("moved");
        fs::create_dir(&root)?;
        let directory = PathPolicy::new([root.clone()])?.open_dir_anchored(&root)?;
        let sandbox = PlatformSandbox::Workspace { root: root.clone() };
        let prepared = prepare_command(
            shell("printf unexpected > marker"),
            Some(directory),
            &sandbox,
            None,
        )?;
        fs::rename(&root, &moved)?;
        symlink(&moved, &root)?;

        assert!(matches!(
            LocalProcess::spawn(prepared, None),
            Err(SandboxError::Io(error)) if error.raw_os_error() == Some(libc::ESTALE)
        ));
        assert!(!moved.join("marker").exists());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owned_child_registers_parent_death_signal() -> Result<()> {
        let spec = CommandSpec {
            program: "/bin/true".into(),
            args: Vec::new(),
            env: Default::default(),
            cwd: None,
        };
        let mut command = prepare_command(spec, None, &PlatformSandbox::None, None)?;
        // The death signal is per task. Observe it on the prepared child
        // before exec rather than from a new thread in its test harness.
        // SAFETY: this hook only calls prctl with a live stack out parameter.
        unsafe {
            command.pre_exec(|| {
                let mut signal: libc::c_int = 0;
                check(libc::prctl(libc::PR_GET_PDEATHSIG, &raw mut signal))?;
                if signal != libc::SIGKILL {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
                Ok(())
            });
        }
        let mut process = LocalProcess::spawn(command, None)?;
        assert_eq!(process.wait()?.code, Some(0));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owned_process_survives_return_from_the_spawning_thread() -> Result<()> {
        use std::{
            fs, thread,
            time::{Duration, Instant},
        };
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let gate = root.join("go");
        let result = root.join("started");
        let mut spec = shell("while [ ! -f go ]; do /bin/sleep 0.02; done; printf owned > started");
        spec.cwd = Some(root.clone());
        let cwd = File::open(&root)?;
        let mut process = thread::spawn(move || spawn_cmd(spec, Some(cwd), &PlatformSandbox::None))
            .join()
            .expect("launch thread completed")?;
        fs::write(gate, [])?;
        // Without the dedicated owning thread, Linux sends SIGKILL when the
        // thread that returned the child handle exits.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(exit) = process.try_wait()? {
                assert_eq!(exit.code, Some(0), "{exit:?}");
                break;
            }
            assert!(Instant::now() < deadline, "owned subprocess did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read(result)?, b"owned");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restart_orphan_group_signaling_uses_the_verified_pidfd() -> Result<()> {
        use std::fs;
        const FIXTURE: &str = "OCTOII_TEST_ORPHAN_IDENTITY";
        if let Some(path) = std::env::var_os(FIXTURE) {
            // This benign fixture deliberately has no live owning controller.
            // The command also exits on its own if the test is interrupted.
            let child = Command::new("/bin/sleep")
                .arg("10")
                .process_group(0)
                .spawn()?;
            let identity = platform::snapshot(child.id() as libc::pid_t)?.identity;
            fs::write(path, format!("{} {}", identity.pid, identity.start_time))?;
            drop(child);
            return Ok(());
        }

        let temp = tempfile::tempdir()?;
        let path = temp.path().join("identity");
        assert!(
            Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "process::tests::restart_orphan_group_signaling_uses_the_verified_pidfd"
                ])
                .env(FIXTURE, &path)
                .status()?
                .success()
        );
        let stored = fs::read_to_string(path)?;
        let (pid, started) = stored.split_once(' ').expect("fixture identity");
        let identity = ProcessIdentity {
            pid: pid.parse().unwrap(),
            start_time: started.parse().unwrap(),
        };
        let snapshot = platform::snapshot(identity.pid as libc::pid_t)?;
        assert_eq!(snapshot.identity, identity);
        assert_ne!(snapshot.parent, platform::parent_pid());
        let stale = ProcessIdentity {
            start_time: identity.start_time + 1,
            ..identity
        };
        assert!(matches!(
            reap_orphan(stale),
            Err(SandboxError::ProcessChanged)
        ));

        // SAFETY: the parent just read this identity from the isolated fixture.
        let descriptor = owned_file(unsafe {
            libc::syscall(libc::SYS_pidfd_open, identity.pid as libc::pid_t, 0u32) as RawFd
        })?;
        match reap_orphan(identity) {
            Ok(()) => {}
            Err(SandboxError::Unsupported(message)) => {
                assert!(message.contains("Linux 6.9"));
                assert_eq!(
                    platform::snapshot(identity.pid as libc::pid_t)?.identity,
                    identity
                );
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        let mut event = libc::pollfd {
            fd: descriptor.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: event points to one initialized poll descriptor.
        assert_eq!(unsafe { libc::poll(&raw mut event, 1, 3_000) }, 1);
        assert_ne!(event.revents & (libc::POLLIN | libc::POLLHUP), 0);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn landlock_and_seccomp_restrict_the_child() -> Result<()> {
        use std::fs;
        use std::path::PathBuf;

        const ROOT_ENV: &str = "SIPHON_TEST_LANDLOCK_ROOT";
        if let Some(root) = std::env::var_os(ROOT_ENV) {
            let root = PathBuf::from(root);
            fs::write(root.join("allowed/file"), b"ok")?;
            let error = fs::write(root.join("read-only"), b"violation").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            // SAFETY: use the native socket syscall with a valid domain and
            // type. A successful result would be a newly owned descriptor.
            let socket = owned_file(unsafe {
                libc::syscall(libc::SYS_socket, libc::AF_UNIX, libc::SOCK_STREAM, 0) as RawFd
            });
            assert_eq!(socket.unwrap_err().raw_os_error(), Some(libc::EPERM));
            // SAFETY: a syscall number outside either native table returns
            // a refusal without taking or operating on any memory arguments.
            let unknown = unsafe { libc::syscall(0x1fff as libc::c_long) };
            assert_eq!(unknown, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
            return Ok(());
        }

        let root = tempfile::tempdir_in("/tmp")?;
        let allowed = root.path().join("allowed");
        fs::create_dir(&allowed)?;
        fs::write(root.path().join("read-only"), b"original")?;
        let command = CommandSpec {
            program: std::env::current_exe()?,
            args: vec![
                "--exact".into(),
                "process::tests::landlock_and_seccomp_restrict_the_child".into(),
            ],
            env: [(ROOT_ENV.into(), root.path().to_str().unwrap().into())].into(),
            cwd: None,
        };
        let sandbox = PlatformSandbox::Linux {
            landlock: vec![
                LandlockRule {
                    path: "/".into(),
                    access: LandlockAccess::ReadExecute,
                },
                LandlockRule {
                    path: allowed.clone(),
                    access: LandlockAccess::ReadWrite,
                },
            ],
            seccomp: SeccompPolicy::default(),
        };
        let mut process = match spawn_cmd(command, None, &sandbox) {
            Ok(process) => process,
            Err(SandboxError::Unsupported(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        assert_eq!(process.wait()?.code, Some(0));
        assert_eq!(fs::read(root.path().join("read-only"))?, b"original");
        assert_eq!(fs::read(allowed.join("file"))?, b"ok");
        Ok(())
    }
}
