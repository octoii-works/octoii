//! RFC-0002 §3: Atomic process-tree freeze/thaw (`proc.pause` / `proc.resume`).

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use octoii_core::ring0::KernelError;

/// Sends `SIGSTOP` to the target process group (`pgid == pid`) to atomically freeze the subtree.
pub fn pause_process_group(pid: u32) -> Result<(), KernelError> {
    signal_process_group(pid, Signal::SIGSTOP)
}

/// Sends `SIGCONT` to the target process group (`pgid == pid`) to resume a frozen subtree.
pub fn resume_process_group(pid: u32) -> Result<(), KernelError> {
    signal_process_group(pid, Signal::SIGCONT)
}

fn signal_process_group(pid: u32, signal: Signal) -> Result<(), KernelError> {
    if pid <= 1 {
        return Err(KernelError::eperm(
            "refusing to signal init or invalid process group",
        ));
    }
    let raw = i32::try_from(pid).map_err(|_| KernelError::einternal("PID out of range"))?;
    killpg(Pid::from_raw(raw), signal).map_err(|err| match err {
        nix::errno::Errno::ESRCH => KernelError::enoent(format!("process group {pid} not found")),
        nix::errno::Errno::EPERM => {
            KernelError::eperm(format!("insufficient permission to signal pgid {pid}"))
        }
        other => KernelError::einternal(format!("killpg({pid}, {signal:?}) failed: {other}")),
    })
}
