use std::path::PathBuf;

/// An explicit policy for the subprocess. Paths and Seatbelt profiles are supplied
/// by the executor's caller and should come from trusted configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformSandbox {
    /// Run with process-group isolation and the caller's OS privileges.
    None,
    /// Limit a managed command to its exact working directory and system runtime files.
    Workspace { root: PathBuf },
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

/// A filter for native Linux syscall numbers (for example, `libc::SYS_socket`).
/// Listed syscalls return EPERM. The filter rejects alternate syscall ABIs.
/// The command and its loader must be able to run with the remaining syscalls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeccompPolicy {
    pub denied_syscalls: Vec<libc::c_long>,
}

mod unix;
#[cfg(all(
    feature = "local",
    feature = "remote",
    any(target_os = "linux", target_os = "macos")
))]
pub(crate) use unix::spawn_managed;
pub use unix::{LocalProcess, LocalPtyControl, LocalPtyReader, reap_orphan};
pub(crate) use unix::{open_pty, spawn_cmd};
