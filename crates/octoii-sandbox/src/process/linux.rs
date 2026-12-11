use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::{ffi::OsStrExt, fs::FileTypeExt};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::ptr;
use std::sync::mpsc;

use crate::{ProcessIdentity, Result, SandboxError};

use super::{
    LandlockAccess, LandlockRule, PlatformSandbox, ProcessSnapshot, SandboxNetPolicy,
    ScopedPolicy, SeccompPolicy, check, observe_exit, owned_file, signal_group, verify_identity,
};

pub(super) fn parent_pid() -> libc::pid_t {
    // SAFETY: getpid has no memory or ownership requirements.
    unsafe { libc::getpid() }
}

/// Keep the fork parent alive with the owned child. The Linux death signal
/// follows the creating thread, whose lifetime may otherwise be shorter than
/// a process handle returned by a task or worker pool.
pub(super) fn spawn_owned(mut command: Command) -> io::Result<(Child, mpsc::Sender<()>)> {
    let (owner, release) = mpsc::channel();
    let (ready, started) = mpsc::sync_channel(0);
    std::thread::Builder::new()
        .name("octoii-child-owner".into())
        .spawn(move || {
            let child = command.spawn();
            // Do not retain copies of the child's standard streams while waiting.
            drop(command);
            match ready.send(child) {
                Ok(()) => {
                    let _ = release.recv();
                }
                Err(mpsc::SendError(Ok(mut child))) => {
                    let pid = child.id() as libc::pid_t;
                    if observe_exit(pid, libc::WNOHANG).is_ok() && signal_group(pid).is_ok() {
                        let _ = child.wait();
                    }
                }
                Err(mpsc::SendError(Err(_))) => {}
            }
        })?;
    let child = started.recv().map_err(io::Error::other)??;
    Ok((child, owner))
}

pub(super) fn bind_to_parent(parent: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: the child supplies only integer arguments and checks its parent
    // immediately after registration to close the fork-to-prctl race.
    unsafe {
        check(libc::prctl(
            libc::PR_SET_PDEATHSIG,
            signal as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ))?;
        if libc::getppid() != parent {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
    }
    Ok(())
}

pub(super) fn drop_capabilities() -> io::Result<()> {
    // Linux capability v3 header (current thread) and two empty data words.
    let header = [0x2008_0522u32, 0];
    let data = [0u32; 6];
    // SAFETY: prctl uses integer arguments and capset copies the initialized fields.
    unsafe {
        if libc::geteuid() == 0 {
            const LOCKED_NOROOT: libc::c_ulong = 3;
            let bits = libc::prctl(libc::PR_GET_SECUREBITS, 0, 0, 0, 0);
            check(bits)?;
            check(libc::prctl(
                libc::PR_SET_SECUREBITS,
                bits as libc::c_ulong | LOCKED_NOROOT,
                0,
                0,
                0,
            ))?;
        }
        check(libc::syscall(libc::SYS_capset, header.as_ptr(), data.as_ptr()) as libc::c_int)
    }
}

pub(super) enum Isolation {
    None,
    LandlockSeccomp {
        ruleset: File,
        filter: Vec<libc::sock_filter>,
    },
}

impl Isolation {
    pub(super) fn apply(&self) -> io::Result<()> {
        let Self::LandlockSeccomp { ruleset, filter } = self else {
            return Ok(());
        };
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_ptr().cast_mut(),
        };
        // SAFETY: all arguments are preallocated. CLOEXEC preserves the
        // exec error pipe while removing the inherited FDs at exec. The
        // kernel copies the filter while the program and its data are live.
        unsafe {
            check(libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) as libc::c_int)?;
            check(libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            ))?;
            check(
                libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0u32)
                    as libc::c_int,
            )?;
            check(libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0u32,
                &program as *const libc::sock_fprog,
            ) as libc::c_int)
        }
    }
}

pub(super) fn prepare(
    program: PathBuf,
    _env: &BTreeMap<String, String>,
    sandbox: &PlatformSandbox,
    cwd: Option<&File>,
    _tty: Option<&File>,
) -> Result<(Command, Isolation)> {
    let isolation = match sandbox {
        PlatformSandbox::None => Isolation::None,
        PlatformSandbox::Linux { landlock, seccomp } => Isolation::LandlockSeccomp {
            filter: seccomp_filter(seccomp)?,
            ruleset: landlock_ruleset(landlock, false)?,
        },
        PlatformSandbox::Workspace { root } => {
            scoped_isolation(&ScopedPolicy::workspace(root.clone()), cwd)?
        }
        PlatformSandbox::Scoped(policy) => scoped_isolation(policy, cwd)?,
        PlatformSandbox::Seatbelt { .. } => {
            return Err(SandboxError::Unsupported("macOS Seatbelt on Linux"));
        }
    };
    Ok((Command::new(program), isolation))
}

fn scoped_isolation(policy: &ScopedPolicy, cwd: Option<&File>) -> Result<Isolation> {
    let cwd = cwd.ok_or(SandboxError::Invalid(
        "workspace confinement requires a pinned cwd",
    ))?;
    let allow_network = !matches!(policy.net, SandboxNetPolicy::None);
    let mut rules = runtime_rules(allow_network)?;
    for mount in &policy.mounts {
        if mount.path != policy.cwd {
            rules.push(LandlockRule {
                path: mount.path.clone(),
                access: if mount.writable {
                    LandlockAccess::ReadWriteExecute
                } else {
                    LandlockAccess::ReadExecute
                },
            });
        }
    }
    if let SandboxNetPolicy::ProxyOnly {
        unix_socket: Some(sock),
        ..
    } = &policy.net
        && sock.exists()
    {
        rules.push(LandlockRule {
            path: sock.clone(),
            access: LandlockAccess::ReadWrite,
        });
    }
    let ruleset = landlock_ruleset(&rules, false)?;
    let cwd_writable = policy
        .mounts
        .iter()
        .filter(|m| policy.cwd.starts_with(&m.path))
        .max_by_key(|m| m.path.as_os_str().len())
        .is_some_and(|m| m.writable);
    add_landlock_fd(
        &ruleset,
        cwd,
        if cwd_writable {
            LandlockAccess::ReadWriteExecute
        } else {
            LandlockAccess::ReadExecute
        },
        false,
        cwd_writable,
    )?;
    allow_null_device(&ruleset)?;
    let filter = seccomp_filter_for_mcp(&SeccompPolicy::default(), allow_network, false)?;
    Ok(Isolation::LandlockSeccomp { ruleset, filter })
}

pub(super) fn prepare_mcp(
    spec: &super::McpCommand,
    managed: Option<&super::mcp::Managed<'_>>,
) -> Result<(Command, Isolation)> {
    let mut runtime = runtime_rules(spec.network)?;
    runtime.push(LandlockRule {
        path: spec.program.clone(),
        access: LandlockAccess::ReadExecute,
    });
    if let Some(browser) = managed.and_then(super::mcp::Managed::browser_runtime) {
        runtime.push(LandlockRule {
            path: browser.to_owned(),
            access: LandlockAccess::ReadExecute,
        });
        runtime.extend(
            [
                "/etc/fonts",
                "/usr/share/fonts",
                "/usr/local/share/fonts",
                "/var/cache/fontconfig",
            ]
            .into_iter()
            .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.is_dir()))
            .map(|path| LandlockRule {
                path: path.into(),
                access: LandlockAccess::Read,
            }),
        );
        if let Ok(devices) = fs::read_dir("/sys/bus/pci/devices") {
            for device in devices {
                let device = device?.path();
                for name in [
                    "vendor",
                    "device",
                    "class",
                    "subsystem_vendor",
                    "subsystem_device",
                    "revision",
                ] {
                    if let Ok(path) = device.join(name).canonicalize()
                        && path.starts_with("/sys/devices")
                        && path.is_file()
                    {
                        runtime.push(LandlockRule {
                            path,
                            access: LandlockAccess::Read,
                        });
                    }
                }
            }
        }
    }
    let ruleset = landlock_ruleset(&runtime, managed.is_some())?;
    if managed.is_some() {
        allow_character_device(&ruleset, "/dev/urandom", LandlockAccess::Read)?;
        // Chromium opens /proc and self/fd as directories even in external mode.
        // READ_DIR permits directory enumeration without opening Proc files.
        let proc = File::open("/proc")?;
        if !proc.metadata()?.is_dir() {
            return Err(SandboxError::Invalid("expected procfs directory"));
        }
        add_landlock_access(&ruleset, &proc, READ_DIR)?;
        // Even the software renderer enumerates PCI devices. Do not grant file access.
        match File::open("/sys/bus/pci/devices") {
            Ok(pci) if pci.metadata()?.is_dir() => add_landlock_access(&ruleset, &pci, READ_DIR)?,
            Ok(_) => return Err(SandboxError::Invalid("expected a PCI device directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    add_landlock_fd(
        &ruleset,
        &spec.scratch_directory,
        if managed.is_some() {
            LandlockAccess::ReadWrite
        } else {
            LandlockAccess::ReadWriteExecute
        },
        false,
        managed.is_none(),
    )?;
    if let Some(workspace) = &spec.workspace {
        let access = if workspace.writable {
            LandlockAccess::ReadWriteExecute
        } else {
            LandlockAccess::ReadExecute
        };
        add_landlock_fd(&ruleset, &workspace.directory, access, false, true)?;
    }
    allow_null_device(&ruleset)?;
    let filter =
        seccomp_filter_for_mcp(&SeccompPolicy::default(), spec.network, managed.is_some())?;
    Ok((
        Command::new(&spec.program),
        Isolation::LandlockSeccomp { ruleset, filter },
    ))
}

fn runtime_rules(network: bool) -> Result<Vec<LandlockRule>> {
    let mut runtime = Vec::new();
    for (paths, access) in [
        (
            &[
                "/bin",
                "/usr/bin",
                "/lib",
                "/lib64",
                "/usr/lib",
                "/usr/lib64",
            ][..],
            LandlockAccess::ReadExecute,
        ),
        (
            if network {
                &[
                    "/etc/resolv.conf",
                    "/etc/hosts",
                    "/etc/nsswitch.conf",
                    "/etc/ssl/certs",
                ][..]
            } else {
                &[]
            },
            LandlockAccess::Read,
        ),
        (
            &[
                "/etc/ld.so.cache",
                "/usr/share/terminfo",
                "/usr/share/locale",
                "/usr/share/zoneinfo",
            ][..],
            LandlockAccess::Read,
        ),
    ] {
        for path in paths {
            match fs::metadata(path) {
                Ok(_) => runtime.push(LandlockRule {
                    path: PathBuf::from(path),
                    access,
                }),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(runtime)
}

fn allow_null_device(ruleset: &File) -> Result<()> {
    allow_character_device(ruleset, "/dev/null", LandlockAccess::ReadWrite)
}

fn allow_character_device(ruleset: &File, path: &str, access: LandlockAccess) -> Result<()> {
    let device = File::open(path)?;
    if !device.metadata()?.file_type().is_char_device() {
        return Err(SandboxError::Invalid("expected a system character device"));
    }
    add_landlock_fd(ruleset, &device, access, true, false)
}

pub(super) fn open_pty_slave(master: RawFd) -> io::Result<File> {
    // SAFETY: this ioctl opens the slave associated with the live master.
    owned_file(unsafe {
        libc::ioctl(
            master,
            libc::TIOCGPTPEER,
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    })
}

pub(super) fn snapshot(pid: libc::pid_t) -> Result<ProcessSnapshot> {
    let stat = fs::read(format!("/proc/{pid}/stat")).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            SandboxError::ProcessChanged
        } else {
            error.into()
        }
    })?;
    parse_stat(&stat)
}

fn parse_stat(stat: &[u8]) -> Result<ProcessSnapshot> {
    // The executable name can contain whitespace, parentheses, and
    // non-UTF-8. The fields outside its enclosing parentheses are ASCII.
    let start = stat.iter().position(|byte| *byte == b'(');
    let end = stat.iter().rposition(|byte| *byte == b')');
    if let (Some(start), Some(end)) = (start, end)
        && start < end
        && let Some(pid) = std::str::from_utf8(&stat[..start])
            .ok()
            .and_then(|pid| pid.trim().parse().ok())
        && let Ok(data) = std::str::from_utf8(&stat[end + 1..])
    {
        let mut fields = data.split_ascii_whitespace().skip(1);
        if let (Some(parent), Some(group), Some(start_time)) =
            (fields.next(), fields.next(), fields.nth(16))
            && let (Ok(parent), Ok(group), Ok(start_time)) =
                (parent.parse(), group.parse(), start_time.parse())
        {
            return Ok(ProcessSnapshot {
                identity: ProcessIdentity { pid, start_time },
                parent,
                group,
            });
        }
    }
    Err(SandboxError::Invalid("malformed Linux process stat"))
}

pub(super) fn signal_orphan(pid: libc::pid_t, identity: ProcessIdentity) -> Result<()> {
    // SAFETY: pidfd_open returns an owned reference to the current PID, or
    // fails. Holding the fd prevents signaling a reused PID.
    let fd = owned_file(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) as libc::c_int })
        .map_err(orphan_error)?;
    // Verify that procfs and the signalling syscalls use the same namespace.
    let own_stat = parse_stat(&fs::read("/proc/self/stat")?)?;
    if own_stat.identity.pid != unsafe { libc::getpid() } as u32 {
        return Err(SandboxError::Unsupported("procfs PID namespace mismatch"));
    }
    verify_identity(identity, &snapshot(pid)?)?;
    // PIDFD_SIGNAL_PROCESS_GROUP in Linux uapi/linux/pidfd.h, since 6.9.
    const PIDFD_SIGNAL_PROCESS_GROUP: u32 = 1 << 2;
    // SAFETY: null siginfo requests ordinary SIGKILL semantics. The kernel
    // resolves the group through fd instead of the reusable numeric PID.
    check(unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGKILL,
            ptr::null::<libc::siginfo_t>(),
            PIDFD_SIGNAL_PROCESS_GROUP,
        ) as libc::c_int
    })
    .map_err(orphan_error)
}

fn orphan_error(error: io::Error) -> SandboxError {
    match error.raw_os_error() {
        Some(libc::ESRCH) => SandboxError::ProcessChanged,
        // A Linux <6.9 host can still supervise live owned children. When
        // recovering after restart, this operation requires kernel group
        // signaling through the verified descriptor.
        Some(libc::ENOSYS | libc::EINVAL) => {
            SandboxError::Unsupported("restart orphan group signaling requires Linux 6.9 or newer")
        }
        _ => error.into(),
    }
}

// ABI layouts and access bits from Linux uapi/linux/landlock.h.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

const EXECUTE: u64 = 1 << 0;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const MAKE_SOCK: u64 = 1 << 9;
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_SYM: u64 = 1 << 12;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;

fn landlock_ruleset(rules: &[LandlockRule], managed: bool) -> Result<File> {
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
    // SAFETY: a null attribute pointer and the version flag request the ABI
    // version without creating a ruleset or affecting this process.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            ptr::null::<RulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if abi == -1 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOSYS | libc::EOPNOTSUPP) => {
                Err(SandboxError::Unsupported("Linux Landlock"))
            }
            _ => Err(error.into()),
        };
    }
    if abi < 3 {
        return Err(SandboxError::Unsupported("Linux Landlock ABI 3 or later"));
    }
    if managed && abi < 6 {
        return Err(SandboxError::Unsupported(
            "managed MCP requires Landlock ABI 6 for scoped signals and TCP bind",
        ));
    }
    const BIND_TCP: u64 = 1;
    const SCOPE_ABSTRACT_UNIX: u64 = 1;
    const SCOPE_SIGNAL: u64 = 2;
    let handled_access_fs = (TRUNCATE | (TRUNCATE - 1)) | if abi >= 5 { IOCTL_DEV } else { 0 };
    let attr = RulesetAttr {
        handled_access_fs,
        handled_access_net: if managed { BIND_TCP } else { 0 },
        scoped: if managed {
            SCOPE_ABSTRACT_UNIX | SCOPE_SIGNAL
        } else {
            0
        },
    };
    // SAFETY: the kernel copies the fixed-size attribute and returns a new
    // close-on-exec file descriptor.
    let ruleset = owned_file(unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            if managed {
                size_of::<RulesetAttr>()
            } else {
                size_of::<u64>()
            },
            0u32,
        ) as libc::c_int
    })?;
    if managed {
        const LANDLOCK_RULE_NET_PORT: u32 = 2;
        // SAFETY: the kernel copies this pair of u64 fields, access and port.
        let rule = [BIND_TCP, 0];
        check(unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                LANDLOCK_RULE_NET_PORT,
                rule.as_ptr(),
                0u32,
            ) as libc::c_int
        })?;
    }
    for rule in rules {
        add_landlock_rule(&ruleset, rule, !managed)?;
    }
    Ok(ruleset)
}

fn add_landlock_rule(ruleset: &File, rule: &LandlockRule, pathname_socket: bool) -> Result<()> {
    if !rule.path.is_absolute() {
        return Err(SandboxError::Invalid("Landlock paths must be absolute"));
    }
    let path = CString::new(rule.path.as_os_str().as_bytes())
        .map_err(|_| SandboxError::Invalid("Landlock path contains NUL"))?;
    // SAFETY: path is a valid C string and O_PATH opens an inode reference
    // without opening a device or blocking on a FIFO.
    let parent = owned_file(unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) })?;
    add_landlock_fd(ruleset, &parent, rule.access, false, pathname_socket)
}

fn add_landlock_fd(
    ruleset: &File,
    parent: &File,
    access: LandlockAccess,
    null_device: bool,
    pathname_socket: bool,
) -> Result<()> {
    let metadata = parent.metadata()?;
    if !metadata.is_file()
        && !metadata.is_dir()
        && !(null_device && metadata.file_type().is_char_device())
    {
        return Err(SandboxError::Invalid(
            "Landlock path must be a file or directory",
        ));
    }
    let read = READ_FILE | if metadata.is_dir() { READ_DIR } else { 0 };
    let write = WRITE_FILE
        | TRUNCATE
        | if metadata.is_dir() {
            REMOVE_DIR
                | REMOVE_FILE
                | MAKE_DIR
                | MAKE_REG
                | if pathname_socket { MAKE_SOCK } else { 0 }
                | MAKE_FIFO
                | MAKE_SYM
                | REFER
        } else {
            0
        };
    let allowed_access = match access {
        LandlockAccess::Read => read,
        LandlockAccess::ReadExecute => read | EXECUTE,
        LandlockAccess::ReadWrite => read | write,
        LandlockAccess::ReadWriteExecute => read | write | EXECUTE,
    };
    add_landlock_access(ruleset, parent, allowed_access)
}

fn add_landlock_access(ruleset: &File, parent: &File, allowed_access: u64) -> Result<()> {
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
    let attr = PathBeneathAttr {
        allowed_access,
        parent_fd: parent.as_raw_fd(),
    };
    // SAFETY: both descriptors and the rule attribute remain live across
    // the syscall. The kernel keeps its own reference to the allowed inode.
    check(unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const PathBeneathAttr,
            0u32,
        ) as libc::c_int
    })?;
    Ok(())
}

// Filesystem entries remain subject to the negotiated Landlock rules. The
// syscall table permits ordinary process/loader, terminal, file and event
// operations. It excludes namespace and group changes, IPC and networking,
// cross-process inspection, privileged operations and inode metadata updates.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const COMMON_SYSCALLS: &[libc::c_long] = &[
    libc::SYS_brk,
    libc::SYS_chdir,
    libc::SYS_clock_getres,
    libc::SYS_clock_gettime,
    libc::SYS_clock_nanosleep,
    libc::SYS_clone,
    libc::SYS_close,
    libc::SYS_close_range,
    libc::SYS_copy_file_range,
    libc::SYS_dup,
    libc::SYS_dup3,
    libc::SYS_epoll_create1,
    libc::SYS_epoll_ctl,
    libc::SYS_epoll_pwait,
    libc::SYS_epoll_pwait2,
    libc::SYS_eventfd2,
    libc::SYS_execve,
    libc::SYS_execveat,
    libc::SYS_exit,
    libc::SYS_exit_group,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
    libc::SYS_fchdir,
    libc::SYS_fcntl,
    libc::SYS_fdatasync,
    libc::SYS_fstat,
    libc::SYS_fstatfs,
    libc::SYS_fsync,
    libc::SYS_ftruncate,
    libc::SYS_futex,
    libc::SYS_getcwd,
    libc::SYS_getdents64,
    libc::SYS_getegid,
    libc::SYS_geteuid,
    libc::SYS_getgid,
    libc::SYS_getgroups,
    libc::SYS_getpgid,
    libc::SYS_getpid,
    libc::SYS_getppid,
    libc::SYS_getrandom,
    libc::SYS_getresgid,
    libc::SYS_getresuid,
    libc::SYS_getrusage,
    libc::SYS_getsid,
    libc::SYS_gettid,
    libc::SYS_gettimeofday,
    libc::SYS_getuid,
    libc::SYS_ioctl,
    libc::SYS_linkat,
    libc::SYS_lseek,
    libc::SYS_madvise,
    libc::SYS_mkdirat,
    libc::SYS_mmap,
    libc::SYS_mprotect,
    libc::SYS_mremap,
    libc::SYS_munmap,
    libc::SYS_nanosleep,
    libc::SYS_newfstatat,
    libc::SYS_openat,
    libc::SYS_openat2,
    libc::SYS_pipe2,
    libc::SYS_ppoll,
    libc::SYS_pread64,
    libc::SYS_preadv,
    libc::SYS_prlimit64,
    libc::SYS_pselect6,
    libc::SYS_pwrite64,
    libc::SYS_pwritev,
    libc::SYS_read,
    libc::SYS_readlinkat,
    libc::SYS_readv,
    libc::SYS_renameat,
    libc::SYS_renameat2,
    libc::SYS_rseq,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigpending,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigreturn,
    libc::SYS_rt_sigsuspend,
    libc::SYS_sched_getaffinity,
    libc::SYS_sched_yield,
    libc::SYS_sendfile,
    libc::SYS_set_robust_list,
    libc::SYS_set_tid_address,
    libc::SYS_sigaltstack,
    libc::SYS_statfs,
    libc::SYS_statx,
    libc::SYS_symlinkat,
    libc::SYS_sysinfo,
    libc::SYS_umask,
    libc::SYS_uname,
    libc::SYS_unlinkat,
    libc::SYS_wait4,
    libc::SYS_waitid,
    libc::SYS_write,
    libc::SYS_writev,
];

#[cfg(target_arch = "x86_64")]
const NATIVE_SYSCALLS: &[libc::c_long] = &[
    libc::SYS_access,
    libc::SYS_arch_prctl,
    libc::SYS_dup2,
    libc::SYS_epoll_wait,
    libc::SYS_fork,
    libc::SYS_getpgrp,
    libc::SYS_getrlimit,
    libc::SYS_lstat,
    libc::SYS_mkdir,
    libc::SYS_open,
    libc::SYS_pipe,
    libc::SYS_poll,
    libc::SYS_readlink,
    libc::SYS_rename,
    libc::SYS_rmdir,
    libc::SYS_select,
    libc::SYS_stat,
    libc::SYS_unlink,
    libc::SYS_vfork,
];

#[cfg(target_arch = "aarch64")]
const NATIVE_SYSCALLS: &[libc::c_long] = &[];

pub(super) fn default_syscalls() -> Vec<libc::c_long> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        COMMON_SYSCALLS
            .iter()
            .chain(NATIVE_SYSCALLS)
            .copied()
            .collect()
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        Vec::new()
    }
}

fn seccomp_filter(policy: &SeccompPolicy) -> Result<Vec<libc::sock_filter>> {
    seccomp_filter_for_mcp(policy, false, false)
}

fn seccomp_filter_for_mcp(
    policy: &SeccompPolicy,
    network: bool,
    managed: bool,
) -> Result<Vec<libc::sock_filter>> {
    // AUDIT_ARCH_* identifies the architecture, word size and byte order.
    let arch = match (
        std::env::consts::ARCH,
        cfg!(target_endian = "little"),
        size_of::<usize>(),
    ) {
        ("x86_64", true, 8) => 0xc000_003e,
        ("aarch64", true, 8) => 0xc000_00b7,
        _ => return Err(SandboxError::Unsupported("Linux seccomp architecture")),
    };
    if policy.allowed_syscalls.len() > (4096 - 16) / 2 {
        return Err(SandboxError::Overflow);
    }
    let supported = default_syscalls();
    if policy
        .allowed_syscalls
        .iter()
        .any(|syscall| !supported.contains(syscall))
    {
        return Err(SandboxError::Invalid(
            "syscall outside the sandbox allowlist",
        ));
    }
    if [
        libc::SYS_execve,
        libc::SYS_write,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ]
    .iter()
    .any(|syscall| !policy.allowed_syscalls.contains(syscall))
    {
        return Err(SandboxError::Invalid(
            "seccomp omits a syscall required during launch",
        ));
    }

    let jump = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let kill = instruction(ret, 0, 0, libc::SECCOMP_RET_KILL_PROCESS);
    let deny = instruction(ret, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
    let allow = instruction(ret, 0, 0, libc::SECCOMP_RET_ALLOW);
    let mut filter = vec![
        instruction(load, 0, 0, offset_of!(libc::seccomp_data, arch) as u32),
        instruction(jump, 1, 0, arch),
        kill,
        instruction(load, 0, 0, offset_of!(libc::seccomp_data, nr) as u32),
    ];
    if cfg!(target_arch = "x86_64") {
        // x32 shares the x86_64 audit ID but sets bit 30 in its syscall number.
        const X32_SYSCALL_BIT: u32 = 1 << 30;
        filter.push(instruction(
            libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K,
            0,
            1,
            X32_SYSCALL_BIT,
        ));
        filter.push(kill);
    }

    // clone3's arguments are behind a userspace pointer. Keep it unavailable
    // and let libc retry with clone, whose flags we can inspect.
    filter.push(instruction(jump, 0, 1, libc::SYS_clone3 as u32));
    filter.push(instruction(
        ret,
        0,
        0,
        libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
    ));
    for &syscall in &policy.allowed_syscalls {
        if syscall != libc::SYS_clone {
            filter.push(instruction(jump, 0, 1, syscall as u32));
            filter.push(allow);
        }
    }
    if policy.allowed_syscalls.contains(&libc::SYS_clone) {
        // Permit ordinary libc threads and subprocesses. Do not inherit a
        // different parent, change namespaces, or acquire unrecognized flags.
        const CLONE_FLAGS: u32 = (libc::CSIGNAL
            | libc::CLONE_VM
            | libc::CLONE_FS
            | libc::CLONE_FILES
            | libc::CLONE_SIGHAND
            | libc::CLONE_VFORK
            | libc::CLONE_THREAD
            | libc::CLONE_SYSVSEM
            | libc::CLONE_SETTLS
            | libc::CLONE_PARENT_SETTID
            | libc::CLONE_CHILD_CLEARTID
            | libc::CLONE_CHILD_SETTID) as u32;
        let flags = offset_of!(libc::seccomp_data, args) as u32;
        let clone = [
            instruction(load, 0, 0, flags + 4),
            instruction(jump, 1, 0, 0),
            deny,
            instruction(load, 0, 0, flags),
            instruction(
                libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K,
                0,
                1,
                !CLONE_FLAGS,
            ),
            deny,
            allow,
        ];
        filter.push(instruction(
            jump,
            0,
            clone.len() as u8,
            libc::SYS_clone as u32,
        ));
        filter.extend(clone);
    }
    if managed {
        for syscall in [
            libc::SYS_accept4,
            libc::SYS_bind,
            libc::SYS_listen,
            libc::SYS_flock,
            libc::SYS_setsid,
            libc::SYS_kill,
            libc::SYS_tgkill,
            libc::SYS_memfd_create,
            libc::SYS_capget,
            libc::SYS_capset,
        ] {
            filter.push(instruction(jump, 0, 1, syscall as u32));
            filter.push(allow);
        }
        let args = offset_of!(libc::seccomp_data, args) as u32;
        let pair = [
            instruction(load, 0, 0, args),
            instruction(jump, 0, 1, libc::AF_UNIX as u32),
            allow,
            deny,
        ];
        filter.push(instruction(
            jump,
            0,
            pair.len() as u8,
            libc::SYS_socketpair as u32,
        ));
        filter.extend(pair);
        let no_new_privs = [
            instruction(load, 0, 0, args),
            instruction(jump, 0, 1, libc::PR_SET_NO_NEW_PRIVS as u32),
            allow,
            deny,
        ];
        filter.push(instruction(
            jump,
            0,
            no_new_privs.len() as u8,
            libc::SYS_prctl as u32,
        ));
        filter.extend(no_new_privs);
    }
    if network {
        for syscall in [
            libc::SYS_connect,
            libc::SYS_getsockname,
            libc::SYS_getpeername,
            libc::SYS_getsockopt,
            libc::SYS_setsockopt,
            libc::SYS_shutdown,
            libc::SYS_sendto,
            libc::SYS_recvfrom,
            libc::SYS_sendmsg,
            libc::SYS_recvmsg,
            libc::SYS_sendmmsg,
            libc::SYS_recvmmsg,
        ] {
            filter.push(instruction(jump, 0, 1, syscall as u32));
            filter.push(allow);
        }
        // Permit outbound TCP and UDP sockets. Local-domain, raw and packet
        // sockets cannot be used to bypass the profile or inherit descriptors.
        let args = offset_of!(libc::seccomp_data, args) as u32;
        let socket = [
            instruction(load, 0, 0, args),
            instruction(jump, 2, 0, libc::AF_INET as u32),
            instruction(jump, 1, 0, libc::AF_INET6 as u32),
            deny,
            instruction(load, 0, 0, args + 8),
            instruction(
                libc::BPF_ALU | libc::BPF_AND | libc::BPF_K,
                0,
                0,
                !(libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK) as u32,
            ),
            instruction(jump, 1, 0, libc::SOCK_STREAM as u32),
            if managed {
                deny
            } else {
                instruction(jump, 0, 1, libc::SOCK_DGRAM as u32)
            },
            allow,
            deny,
        ];
        filter.push(instruction(
            jump,
            0,
            socket.len() as u8,
            libc::SYS_socket as u32,
        ));
        filter.extend(socket);
    }
    filter.push(deny);
    Ok(filter)
}

fn instruction(code: u32, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}
