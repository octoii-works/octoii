use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::{ffi::OsStrExt, fs::FileTypeExt};
use std::path::PathBuf;
use std::process::Command;
use std::ptr;

use crate::{ProcessIdentity, Result, SandboxError};

use super::super::{LandlockAccess, LandlockRule, PlatformSandbox, SeccompPolicy};
use super::{ProcessSnapshot, check, owned_file, verify_identity};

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
            ruleset: landlock_ruleset(landlock)?,
        },
        PlatformSandbox::Workspace { .. } => workspace_isolation(cwd)?,
        PlatformSandbox::Seatbelt { .. } => {
            return Err(SandboxError::Unsupported("macOS Seatbelt on Linux"));
        }
    };
    Ok((Command::new(program), isolation))
}

fn workspace_isolation(cwd: Option<&File>) -> Result<Isolation> {
    let cwd = cwd.ok_or(SandboxError::Invalid(
        "workspace confinement requires a pinned cwd",
    ))?;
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
    let ruleset = landlock_ruleset(&runtime)?;
    add_landlock_fd(&ruleset, cwd, LandlockAccess::ReadWriteExecute, false)?;
    let null = File::open("/dev/null")?;
    if !null.metadata()?.file_type().is_char_device() {
        return Err(SandboxError::Invalid("expected the system null device"));
    }
    add_landlock_fd(&ruleset, &null, LandlockAccess::ReadWrite, true)?;
    // These Linux syscall numbers are shared by the seccomp architectures
    // below. libc does not expose all of them on each of those targets.
    const FCHMODAT2: libc::c_long = 452;
    const SETXATTRAT: libc::c_long = 463;
    const REMOVEXATTRAT: libc::c_long = 466;
    let filter = seccomp_filter(&SeccompPolicy {
        denied_syscalls: vec![
            libc::SYS_socket,
            libc::SYS_socketpair,
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_pidfd_getfd,
            libc::SYS_pidfd_send_signal,
            libc::SYS_open_by_handle_at,
            libc::SYS_io_uring_setup,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_kill,
            libc::SYS_tkill,
            libc::SYS_tgkill,
            libc::SYS_rt_sigqueueinfo,
            libc::SYS_rt_tgsigqueueinfo,
            libc::SYS_shmget,
            libc::SYS_shmat,
            libc::SYS_shmctl,
            libc::SYS_msgget,
            libc::SYS_msgsnd,
            libc::SYS_msgrcv,
            libc::SYS_msgctl,
            libc::SYS_semget,
            libc::SYS_semop,
            libc::SYS_semtimedop,
            libc::SYS_semctl,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_open_tree,
            libc::SYS_move_mount,
            libc::SYS_fsopen,
            libc::SYS_fsconfig,
            libc::SYS_fsmount,
            libc::SYS_mount_setattr,
            libc::SYS_pivot_root,
            libc::SYS_setns,
            libc::SYS_unshare,
            // Landlock file-content rules do not restrict these metadata operations.
            libc::SYS_fchmod,
            libc::SYS_fchmodat,
            FCHMODAT2,
            libc::SYS_fchown,
            libc::SYS_fchownat,
            libc::SYS_utimensat,
            libc::SYS_setxattr,
            libc::SYS_lsetxattr,
            libc::SYS_fsetxattr,
            libc::SYS_removexattr,
            libc::SYS_lremovexattr,
            libc::SYS_fremovexattr,
            SETXATTRAT,
            REMOVEXATTRAT,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_chmod,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_chown,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_lchown,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_utime,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_utimes,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_futimesat,
        ],
    })?;
    Ok(Isolation::LandlockSeccomp { ruleset, filter })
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
        Some(libc::ENOSYS | libc::EINVAL) => {
            SandboxError::Unsupported("Linux process-group pidfd signaling")
        }
        _ => error.into(),
    }
}

// ABI layouts and access bits from Linux uapi/linux/landlock.h.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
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

fn landlock_ruleset(rules: &[LandlockRule]) -> Result<File> {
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
    let handled_access_fs = (TRUNCATE | (TRUNCATE - 1)) | if abi >= 5 { IOCTL_DEV } else { 0 };
    let attr = RulesetAttr { handled_access_fs };
    // SAFETY: the kernel copies the fixed-size attribute and returns a new
    // close-on-exec file descriptor.
    let ruleset = owned_file(unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            size_of::<RulesetAttr>(),
            0u32,
        ) as libc::c_int
    })?;
    for rule in rules {
        add_landlock_rule(&ruleset, rule)?;
    }
    Ok(ruleset)
}

fn add_landlock_rule(ruleset: &File, rule: &LandlockRule) -> Result<()> {
    if !rule.path.is_absolute() {
        return Err(SandboxError::Invalid("Landlock paths must be absolute"));
    }
    let path = CString::new(rule.path.as_os_str().as_bytes())
        .map_err(|_| SandboxError::Invalid("Landlock path contains NUL"))?;
    // SAFETY: path is a valid C string and O_PATH opens an inode reference
    // without opening a device or blocking on a FIFO.
    let parent = owned_file(unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) })?;
    add_landlock_fd(ruleset, &parent, rule.access, false)
}

fn add_landlock_fd(
    ruleset: &File,
    parent: &File,
    access: LandlockAccess,
    null_device: bool,
) -> Result<()> {
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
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
                | MAKE_SOCK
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

fn seccomp_filter(policy: &SeccompPolicy) -> Result<Vec<libc::sock_filter>> {
    // AUDIT_ARCH_* in Linux uapi/linux/audit.h. Each identifies one
    // architecture, word size, and byte order.
    let arch = match (
        std::env::consts::ARCH,
        cfg!(target_endian = "little"),
        size_of::<usize>(),
    ) {
        ("x86_64", true, 8) => 0xc000_003e,
        ("aarch64", true, 8) => 0xc000_00b7,
        ("riscv64", true, 8) => 0xc000_00f3,
        _ => return Err(SandboxError::Unsupported("Linux seccomp architecture")),
    };
    // A classic BPF program may have at most 4096 instructions.
    if policy.denied_syscalls.len() > (4096 - 7) / 2 {
        return Err(SandboxError::Overflow);
    }
    let jump = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let kill = instruction(ret, 0, 0, libc::SECCOMP_RET_KILL_PROCESS);
    let mut filter = vec![
        instruction(load, 0, 0, offset_of!(libc::seccomp_data, arch) as u32),
        instruction(jump, 1, 0, arch),
        kill,
        instruction(load, 0, 0, offset_of!(libc::seccomp_data, nr) as u32),
    ];
    if cfg!(target_arch = "x86_64") {
        // x32 shares the x86_64 audit ID and distinguishes its syscalls
        // with bit 30. Reject that ABI before comparing syscall numbers.
        const X32_SYSCALL_BIT: u32 = 1 << 30;
        filter.push(instruction(
            libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K,
            0,
            1,
            X32_SYSCALL_BIT,
        ));
        filter.push(kill);
    }
    for &syscall in &policy.denied_syscalls {
        if [
            libc::SYS_execve,
            libc::SYS_write,
            libc::SYS_exit,
            libc::SYS_exit_group,
        ]
        .contains(&syscall)
        {
            return Err(SandboxError::Invalid(
                "seccomp denies a syscall required during launch",
            ));
        }
        let syscall = i32::try_from(syscall)
            .ok()
            .filter(|number| *number >= 0)
            .ok_or(SandboxError::Invalid("invalid seccomp syscall number"))?;
        filter.push(instruction(jump, 0, 1, syscall as u32));
        filter.push(instruction(
            ret,
            0,
            0,
            libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
        ));
    }
    filter.push(instruction(ret, 0, 0, libc::SECCOMP_RET_ALLOW));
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
