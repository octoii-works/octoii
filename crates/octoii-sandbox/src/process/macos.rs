use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::thread;
use std::time::Duration;

use crate::{ProcessIdentity, Result, SandboxError};

use super::{
    PlatformSandbox, ProcessSnapshot, SandboxNetPolicy, ScopedPolicy, check, observe_exit,
    owned_file,
};

pub(super) enum Isolation {
    None,
    Seatbelt { directories: Vec<SeatbeltDirectory> },
}

impl Isolation {
    pub(super) fn apply(&self) -> io::Result<()> {
        if let Self::Seatbelt { directories } = self {
            for directory in directories {
                directory.verify_path()?;
            }
            mark_close_on_exec()?;
        }
        Ok(())
    }
}

pub(super) fn prepare(
    program: PathBuf,
    env: &BTreeMap<String, String>,
    sandbox: &PlatformSandbox,
    cwd: Option<&File>,
    tty: Option<&File>,
) -> Result<(Command, Isolation)> {
    let workspace;
    let mut directories = Vec::new();
    let sandbox = match sandbox {
        PlatformSandbox::Workspace { root } => {
            let policy = ScopedPolicy::workspace(root.clone());
            let (profile, pinned) = materialize_scoped(&policy, cwd, tty)?;
            workspace = PlatformSandbox::Seatbelt { profile };
            directories = pinned;
            &workspace
        }
        PlatformSandbox::Scoped(policy) => {
            let (profile, pinned) = materialize_scoped(policy, cwd, tty)?;
            workspace = PlatformSandbox::Seatbelt { profile };
            directories = pinned;
            &workspace
        }
        other => other,
    };
    match sandbox {
        PlatformSandbox::None => Ok((Command::new(program), Isolation::None)),
        PlatformSandbox::Seatbelt { profile } => {
            if profile.trim().is_empty() {
                return Err(SandboxError::Invalid("Seatbelt profile must be nonempty"));
            }
            // The helper must load trusted code before applying Seatbelt,
            // including on hosts where SIP has been disabled.
            if env.keys().any(|key| {
                key.starts_with("DYLD_") || key.starts_with("LD_") || key.starts_with("__XPC_DYLD_")
            }) {
                return Err(SandboxError::Invalid(
                    "loader environment variables cannot be set for the Seatbelt launcher",
                ));
            }
            const LAUNCHER: &str = "/usr/bin/sandbox-exec";
            match std::fs::metadata(LAUNCHER) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => return Err(SandboxError::Unsupported("macOS Seatbelt launcher")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(SandboxError::Unsupported("macOS Seatbelt launcher"));
                }
                Err(error) => return Err(error.into()),
            }
            // sandbox-exec applies the profile before replacing itself with
            // the command. A profile failure exits without running it.
            let mut command = Command::new(LAUNCHER);
            command.args(["-p", profile, "--"]).arg(program);
            Ok((command, Isolation::Seatbelt { directories }))
        }
        PlatformSandbox::Linux { .. } => Err(SandboxError::Unsupported("Linux sandbox on macOS")),
        PlatformSandbox::Workspace { .. } | PlatformSandbox::Scoped(_) => {
            unreachable!("scoped/workspace policy was materialized")
        }
    }
}

fn materialize_scoped(
    policy: &ScopedPolicy,
    cwd: Option<&File>,
    tty: Option<&File>,
) -> Result<(String, Vec<SeatbeltDirectory>)> {
    let cwd_file = cwd.ok_or(SandboxError::Invalid(
        "workspace confinement requires a pinned cwd",
    ))?;
    let cwd_pin = SeatbeltDirectory::from_cwd(&policy.cwd, cwd_file)?;
    let mut pinned = vec![cwd_pin];
    for mount in &policy.mounts {
        if mount.path != policy.cwd {
            pinned.push(SeatbeltDirectory::open_pinned(&mount.path)?);
        }
    }
    let profile = scoped_profile(policy, tty)?;
    Ok((profile, pinned))
}

pub(super) fn prepare_mcp(
    spec: &super::McpCommand,
    managed: Option<&super::mcp::Managed<'_>>,
) -> Result<(Command, Isolation)> {
    let mut directories = vec![SeatbeltDirectory::from_cwd(
        &spec.scratch,
        &spec.scratch_directory,
    )?];
    let scratch = profile_path(&spec.scratch)?;
    let program = profile_path(&spec.program)?;
    let mut workspace_rules = String::new();
    if let Some(workspace) = &spec.workspace {
        directories.push(SeatbeltDirectory::from_cwd(
            &workspace.root,
            &workspace.directory,
        )?);
        let workspace_path = profile_path(&workspace.root)?;
        workspace_rules = format!(
            r#"
(allow file-read-metadata file-test-existence (path-ancestors "{workspace_path}"))
(allow file-read* file-map-executable process-exec (subpath "{workspace_path}"))
"#
        );
        if workspace.writable {
            let rule = format!(r#"(allow file-write* (subpath "{workspace_path}"))"#);
            workspace_rules.push_str(&rule);
        }
    }
    let network_rules = if spec.network {
        r#"(allow network-outbound (remote tcp "*:*") (remote udp "*:*"))
(allow mach-lookup (global-name "com.apple.mDNSResponder"))"#
    } else {
        "(deny network*)"
    };
    let managed_rules = managed
        .map(managed_mcp_rules)
        .transpose()?
        .unwrap_or_default();
    let profile = format!(
        r#"(version 1)
(deny default)
(import "dyld-support.sb")
(allow sysctl-read)
(allow process-info* (target self))
(allow process-fork)
(allow process-exec file-map-executable (subpath "/bin") (subpath "/usr/bin")
    (subpath "/usr/lib") (subpath "/System/Library") (subpath "{scratch}") (literal "{program}"))
(allow file-read* (subpath "/bin") (subpath "/usr/bin") (subpath "/usr/lib")
    (subpath "/System/Library") (literal "/private/var/select/sh")
    (literal "/dev/null") (literal "/dev/urandom") (subpath "{scratch}") (literal "{program}"))
(allow file-read-metadata file-test-existence (path-ancestors "{scratch}") (path-ancestors "{program}"))
(allow file-write* (literal "/dev/null") (subpath "{scratch}"))
{network_rules}
{workspace_rules}
{managed_rules}
"#
    );
    let (command, _) = prepare(
        spec.program.clone(),
        &BTreeMap::new(),
        &PlatformSandbox::Seatbelt { profile },
        None,
        None,
    )?;
    Ok((command, Isolation::Seatbelt { directories }))
}

fn managed_mcp_rules(managed: &super::mcp::Managed<'_>) -> Result<String> {
    let mut rules = r#"
(allow network-bind network-inbound (local ip "localhost:*"))
(allow signal process-info* (target same-sandbox))
(allow ipc-posix-shm*)
(allow mach-register mach-lookup (global-name-prefix "org.chromium." "com.google.Chrome."))
"#
    .to_owned();
    if let Some(runtime) = managed.browser_runtime() {
        let scope = if runtime.is_dir() {
            "subpath"
        } else {
            "literal"
        };
        let runtime = profile_path(runtime)?;
        rules.push_str(&format!(
            r#"
(allow file-read-metadata file-test-existence (path-ancestors "{runtime}"))
(allow file-read* file-map-executable process-exec ({scope} "{runtime}"))
"#
        ));
    }
    if managed
        .browser_runtime()
        .is_some_and(|path| path.file_name() == Some(OsStr::new("Google Chrome.app")))
    {
        let temp = chrome_temp_pattern()?;
        rules.push_str(&format!(
            r##"
(allow file-read* file-write* (regex #"{temp}"))
(allow network-bind network-inbound (local unix-socket (regex #"{temp}")))
"##
        ));
    }
    Ok(rules)
}

fn chrome_temp_pattern() -> Result<String> {
    let mut path = [0_u8; libc::PATH_MAX as usize];
    // SAFETY: confstr writes at most the supplied buffer length.
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            path.as_mut_ptr().cast(),
            path.len(),
        )
    };
    if length == 0 || length > path.len() {
        return Err(SandboxError::Invalid(
            "cannot resolve the Chrome temporary directory",
        ));
    }
    let path = CStr::from_bytes_until_nul(&path)
        .map_err(|_| SandboxError::Invalid("invalid Chrome temporary directory"))?;
    let path = Path::new(OsStr::from_bytes(path.to_bytes())).canonicalize()?;
    let path = path
        .to_str()
        .filter(|path| {
            path.starts_with("/private/var/folders/")
                && path.ends_with("/T")
                && !path.chars().any(char::is_control)
        })
        .ok_or(SandboxError::Invalid(
            "unexpected Chrome temporary directory",
        ))?;
    let mut pattern = String::from("^");
    for ch in path.chars() {
        if matches!(
            ch,
            '.' | '+'
                | '*'
                | '?'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '^'
                | '$'
                | '|'
                | '\\'
                | '"'
        ) {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push_str(r"/com\.google\.Chrome\.[^/]+(/.*)?$");
    Ok(pattern)
}

pub(super) struct SeatbeltDirectory {
    path: CString,
    device: u64,
    inode: u64,
}

impl SeatbeltDirectory {
    fn from_cwd(root: &Path, cwd: &File) -> Result<Self> {
        let metadata = cwd.metadata()?;
        let mut path = [0; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes the kernel's name for this directory
        // descriptor into the writable PATH_MAX-sized buffer.
        check(unsafe { libc::fcntl(cwd.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) })?;
        let path = CStr::from_bytes_until_nul(&path)
            .map_err(|_| SandboxError::Invalid("F_GETPATH returned a nonterminated path"))?
            .to_owned();
        let resolved = Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        if !metadata.is_dir() || resolved.path() != root {
            return Err(SandboxError::Invalid(
                "workspace confinement root does not match the cwd",
            ));
        }
        resolved.verify_path()?;
        Ok(resolved)
    }

    fn open_pinned(root: &Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(root)?;
        Self::from_cwd(root, &file)
    }

    fn path(&self) -> &Path {
        Path::new(OsStr::from_bytes(self.path.as_bytes()))
    }

    fn verify_path(&self) -> io::Result<()> {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: lstat verifies the name without following a replacement
        // symlink. Only syscall arguments and stack memory are used in pre_exec.
        check(unsafe { libc::lstat(self.path.as_ptr(), stat.as_mut_ptr()) })?;
        // SAFETY: lstat initialized the full stat on success.
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR
            || (stat.st_dev as u64, stat.st_ino) != (self.device, self.inode)
        {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        Ok(())
    }
}

fn profile_path(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .ok_or(SandboxError::Invalid(
            "unsupported workspace path for Seatbelt",
        ))?;
    Ok(path.replace('\\', "\\\\").replace('"', "\\\""))
}

fn scoped_profile(policy: &ScopedPolicy, tty: Option<&File>) -> Result<String> {
    let terminal_rule = tty
        .map(terminal_ioctl_rule)
        .transpose()?
        .unwrap_or_default();

    let mut mount_rules = String::new();
    for mount in &policy.mounts {
        let p = profile_path(&mount.path)?;
        mount_rules.push_str(&format!(
            r#"(allow file-read-metadata file-test-existence (path-ancestors "{p}"))
(allow file-read* file-map-executable process-exec (subpath "{p}"))
"#
        ));
        if mount.writable {
            mount_rules.push_str(&format!(r#"(allow file-write* (subpath "{p}"))"#));
            mount_rules.push('\n');
        }
    }

    let network_rules = match &policy.net {
        SandboxNetPolicy::None => "(deny network*)\n(deny mach-lookup)\n".to_string(),
        SandboxNetPolicy::ProxyOnly {
            loopback_port,
            unix_socket,
        } => {
            let mut rules = String::from("(deny network*)\n(deny mach-lookup)\n");
            match loopback_port {
                Some(port) => {
                    rules.push_str(&format!(
                        "(allow network-outbound (remote tcp \"localhost:{port}\"))\n"
                    ));
                }
                None => {
                    rules.push_str("(allow network-outbound (remote tcp \"localhost:*\"))\n");
                }
            }
            if let Some(sock) = unix_socket {
                let s = profile_path(sock)?;
                rules.push_str(&format!(
                    "(allow file-read-metadata file-test-existence (path-ancestors \"{s}\"))\n(allow network-outbound (remote unix-socket (literal \"{s}\")))\n"
                ));
            }
            rules
        }
        SandboxNetPolicy::Full => {
            "(allow network-outbound (remote tcp \"*:*\") (remote udp \"*:*\"))\n(allow mach-lookup (global-name \"com.apple.mDNSResponder\"))\n".to_string()
        }
    };

    // Import only the OS loader bootstrap rules. The more general system
    // profile would also admit system IPC and broader filesystem paths.
    Ok(format!(
        r#"(version 1)
(deny default)
(import "dyld-support.sb")
{network_rules}(allow sysctl-read)
(allow process-info* (target self))
(allow process-fork)
(allow process-exec (subpath "/bin") (subpath "/usr/bin"))
(allow file-read* (subpath "/bin") (subpath "/usr/bin") (subpath "/usr/lib")
    (subpath "/System/Library") (literal "/private/var/select/sh")
    (literal "/dev/null") (literal "/dev/urandom"))
(allow file-map-executable (subpath "/bin") (subpath "/usr/bin")
    (subpath "/usr/lib") (subpath "/System/Library"))
(allow file-write* (literal "/dev/null"))
{mount_rules}{terminal_rule}
"#
    ))
}

fn terminal_ioctl_rule(tty: &File) -> Result<String> {
    let mut path = [0 as libc::c_char; libc::PATH_MAX as usize];
    // SAFETY: the terminal descriptor is open and the output buffer is writable.
    let status = unsafe { libc::ttyname_r(tty.as_raw_fd(), path.as_mut_ptr(), path.len()) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status).into());
    }
    // SAFETY: ttyname_r returned a NUL-terminated name in the initialized buffer.
    let device = unsafe { std::ffi::CStr::from_ptr(path.as_ptr()) }
        .to_str()
        .map_err(|_| SandboxError::Invalid("invalid terminal device path"))?;
    let number = device
        .strip_prefix("/dev/ttys")
        .filter(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()));
    if number.is_none() {
        return Err(SandboxError::Invalid("unexpected terminal device path"));
    }
    Ok(format!(r#"(allow file-ioctl (literal "{device}"))"#))
}

fn mark_close_on_exec() -> io::Result<()> {
    // XNU's size query returns the descriptor-table capacity plus headroom.
    // Query in the forked child so concurrent opens in the parent are excluded.
    // SAFETY: this is a size-only proc_info request with no output pointer.
    let bytes =
        unsafe { libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
    if bytes <= 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in (libc::STDERR_FILENO + 1)..bytes / size_of::<libc::proc_fdinfo>() as i32 {
        // SAFETY: fcntl sets a flag on an existing descriptor or fails with
        // EBADF for a vacant slot. CLOEXEC preserves std's exec error pipe.
        if let Err(error) = check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })
            && error.raw_os_error() != Some(libc::EBADF)
        {
            return Err(error);
        }
    }
    Ok(())
}

pub(super) fn open_pty_slave(master: RawFd) -> io::Result<File> {
    // Darwin sys/ttycom.h: _IOR('t', 83, char[128]), equivalent to
    // ptsname with a caller-owned buffer.
    const TIOCPTYGNAME: libc::c_ulong = 0x4080_7453;
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: the buffer is the size required by the ioctl.
    check(unsafe { libc::ioctl(master, TIOCPTYGNAME, name.as_mut_ptr()) })?;
    if !name.contains(&0) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    // SAFETY: name has a NUL terminator in the caller-owned buffer.
    owned_file(unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    })
}

pub(super) fn release_pty_exit(master: &File, pid: libc::pid_t) -> Result<()> {
    // XNU drains the controlling terminal during session-leader exit, even on
    // SIGKILL. Discard output until exit is observable because a signaled writer
    // can still enqueue more bytes before the kernel stops it.
    while !observe_exit(pid, libc::WNOHANG)? {
        // SAFETY: the master remains open and the selector discards outbound data.
        if let Err(error) = check(unsafe { libc::tcflush(master.as_raw_fd(), libc::TCOFLUSH) })
            && error.kind() != io::ErrorKind::Interrupted
        {
            // The slave may have finished closing since waitid probed the child.
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOTTY | libc::EIO | libc::ENXIO)
            ) {
                break;
            }
            return Err(error.into());
        }
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

pub(super) fn snapshot(pid: libc::pid_t) -> Result<ProcessSnapshot> {
    let info = bsd_info(pid)?;
    let start_time = info
        .pbi_start_tvsec
        .checked_mul(1_000_000)
        .and_then(|sec| sec.checked_add(info.pbi_start_tvusec))
        .ok_or(SandboxError::Overflow)?;
    Ok(ProcessSnapshot {
        identity: ProcessIdentity {
            pid: info.pbi_pid,
            start_time,
        },
        parent: info.pbi_ppid as libc::pid_t,
        group: info.pbi_pgid as libc::pid_t,
    })
}

fn bsd_info(pid: libc::pid_t) -> Result<libc::proc_bsdinfo> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer has the full size for PROC_PIDTBSDINFO. Its
    // argument also requests unreaped processes.
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            1,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if bytes == size {
        // SAFETY: the kernel wrote the full structure.
        return Ok(unsafe { info.assume_init() });
    }
    if bytes != 0 {
        return Err(SandboxError::Unsupported(
            "unexpected macOS process info size",
        ));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Err(SandboxError::ProcessChanged);
    }
    Err(error.into())
}

pub(super) fn group_has_exited(group: libc::pid_t) -> bool {
    // PROC_PGRP_ONLY in Darwin sys/proc_info.h.
    const PROC_PGRP_ONLY: u32 = 2;
    const SZOMB: u32 = 5;
    // SAFETY: a null output queries the required size in bytes.
    let space = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, group as u32, ptr::null_mut(), 0) };
    if space <= 0 {
        return false;
    }
    let mut pids = vec![0; (space as usize).div_ceil(size_of::<libc::pid_t>())];
    // SAFETY: pids has the requested capacity and stays live through the call.
    let bytes = unsafe {
        libc::proc_listpids(
            PROC_PGRP_ONLY,
            group as u32,
            pids.as_mut_ptr().cast(),
            space,
        )
    };
    if bytes <= 0 || bytes >= space {
        return false;
    }
    pids.truncate(bytes as usize / size_of::<libc::pid_t>());
    pids.into_iter().all(|pid| match bsd_info(pid) {
        Ok(info) => info.pbi_pgid != group as u32 || info.pbi_status == SZOMB,
        Err(SandboxError::ProcessChanged) => true,
        Err(_) => false,
    })
}
