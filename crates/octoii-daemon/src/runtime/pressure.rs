//! RFC-0002 §1.1: Native host pressure sampling (macOS VM memory pressure / Linux PSI /
//! disk `statvfs` / per-process RSS) normalized into `PressureLevel`.

use std::path::Path;

use octoii_core::{PressureLevel, PressureResource};

/// Unified host resource pressure snapshot across Memory, CPU/I/O, and Disk.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostPressureSnapshot {
    pub memory: PressureLevel,
    pub cpu_io: PressureLevel,
    pub disk: PressureLevel,
    pub disk_available_percent: Option<u8>,
}

impl HostPressureSnapshot {
    /// Returns the most severe active `(PressureLevel, PressureResource)`,
    /// breaking ties in safety-critical order: `Memory > Disk > CpuIo`.
    pub fn worst(&self) -> (PressureLevel, PressureResource) {
        let mut best = (self.memory, PressureResource::Memory);
        if self.disk > best.0 {
            best = (self.disk, PressureResource::Disk);
        }
        if self.cpu_io > best.0 {
            best = (self.cpu_io, PressureResource::CpuIo);
        }
        best
    }
}

/// Parsed Linux PSI (`/proc/pressure/{memory,cpu,io}`) `some` / `full` avg10 percentages.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PsiSample {
    pub some_avg10: f32,
    pub full_avg10: f32,
}

/// Parses Linux PSI text such as:
/// `some avg10=12.34 avg60=5.00 avg300=1.00 total=12345\nfull avg10=4.56 ...`
pub fn parse_linux_psi(text: &str) -> PsiSample {
    let mut sample = PsiSample::default();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let kind = parts.next().unwrap_or("");
        for token in parts {
            if let Some(val_str) = token.strip_prefix("avg10=")
                && let Ok(val) = val_str.parse::<f32>()
            {
                match kind {
                    "some" => sample.some_avg10 = val,
                    "full" => sample.full_avg10 = val,
                    _ => {}
                }
            }
        }
    }
    sample
}

/// Normalizes a Linux PSI sample into the 3-level pressure state.
pub fn classify_psi(sample: PsiSample) -> PressureLevel {
    if sample.full_avg10 >= 25.0 || sample.some_avg10 >= 60.0 {
        PressureLevel::Critical
    } else if sample.full_avg10 >= 5.0 || sample.some_avg10 >= 20.0 {
        PressureLevel::Elevated
    } else {
        PressureLevel::Normal
    }
}

/// Reads disk free fraction (`0..=100` percent available) via POSIX `statvfs`.
pub fn disk_available_percent(path: &Path) -> Option<u8> {
    let stat = nix::sys::statvfs::statvfs(path).ok()?;
    let total = stat.blocks();
    if total == 0 {
        return None;
    }
    let avail = stat.blocks_available();
    let pct = ((u128::from(avail) * 100) / u128::from(total)).min(100) as u8;
    Some(pct)
}

/// Classifies disk pressure from available free space percentage.
pub fn classify_disk_available_percent(avail_pct: u8) -> PressureLevel {
    if avail_pct <= 3 {
        PressureLevel::Critical
    } else if avail_pct <= 10 {
        PressureLevel::Elevated
    } else {
        PressureLevel::Normal
    }
}

/// Samples current host Memory, CPU/I/O, and Disk pressure natively on macOS and Linux.
pub fn sample_host_pressure(storage_path: &Path) -> HostPressureSnapshot {
    let disk_available_percent = disk_available_percent(storage_path);
    let disk = disk_available_percent
        .map(classify_disk_available_percent)
        .unwrap_or(PressureLevel::Normal);
    let (memory, cpu_io) = probe_compute_pressure();
    HostPressureSnapshot {
        memory,
        cpu_io,
        disk,
        disk_available_percent,
    }
}

/// Reads Linux `/proc/pressure/{memory,cpu,io}` when running on Linux.
#[cfg(target_os = "linux")]
pub fn probe_linux_pressure() -> (PressureLevel, PressureLevel) {
    let mem = std::fs::read_to_string("/proc/pressure/memory")
        .map(|s| classify_psi(parse_linux_psi(&s)))
        .unwrap_or(PressureLevel::Normal);
    let cpu = std::fs::read_to_string("/proc/pressure/cpu")
        .map(|s| classify_psi(parse_linux_psi(&s)))
        .unwrap_or(PressureLevel::Normal);
    let io = std::fs::read_to_string("/proc/pressure/io")
        .map(|s| classify_psi(parse_linux_psi(&s)))
        .unwrap_or(PressureLevel::Normal);
    (mem, cpu.max(io))
}

#[cfg(target_os = "linux")]
fn probe_compute_pressure() -> (PressureLevel, PressureLevel) {
    probe_linux_pressure()
}

/// Queries XNU `kern.memorystatus_vm_pressure_level` directly via `sysctlbyname` on macOS:
/// `1 = NORMAL`, `2 = WARN (Elevated)`, `4 = CRITICAL`.
#[cfg(target_os = "macos")]
pub fn probe_macos_memory_pressure() -> PressureLevel {
    let mut level: nix::libc::c_int = 1;
    let mut len = std::mem::size_of::<nix::libc::c_int>();
    // SAFETY: `level` and `len` are valid initialized stack pointers for read-only sysctl query.
    let rc = unsafe {
        nix::libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&raw mut level).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return PressureLevel::Normal;
    }
    match level {
        x if x >= 4 => PressureLevel::Critical,
        2 | 3 => PressureLevel::Elevated,
        _ => PressureLevel::Normal,
    }
}

#[cfg(target_os = "macos")]
fn probe_compute_pressure() -> (PressureLevel, PressureLevel) {
    (probe_macos_memory_pressure(), PressureLevel::Normal)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn probe_compute_pressure() -> (PressureLevel, PressureLevel) {
    (PressureLevel::Normal, PressureLevel::Normal)
}

/// Best-effort resident set size (RSS bytes) for a local process PID.
#[cfg(target_os = "macos")]
pub fn probe_proc_rss_bytes(pid: u32) -> u64 {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return 0;
    };
    let mut info = std::mem::MaybeUninit::<nix::libc::proc_taskinfo>::uninit();
    let size = std::mem::size_of::<nix::libc::proc_taskinfo>() as nix::libc::c_int;
    // SAFETY: `info` has exact size `size` for `PROC_PIDTASKINFO`.
    let bytes = unsafe {
        nix::libc::proc_pidinfo(
            pid_i32,
            nix::libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if bytes == size {
        // SAFETY: `proc_pidinfo` initialized the complete `proc_taskinfo` struct.
        unsafe { info.assume_init().pti_resident_size }
    } else {
        0
    }
}

#[cfg(target_os = "linux")]
pub fn probe_proc_rss_bytes(pid: u32) -> u64 {
    let Ok(statm) = std::fs::read_to_string(format!("/proc/{pid}/statm")) else {
        return 0;
    };
    let Some(rss_pages) = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return 0;
    };
    // SAFETY: `sysconf(_SC_PAGESIZE)` is a standard read-only POSIX query.
    let page_size = unsafe { nix::libc::sysconf(nix::libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return 0;
    }
    rss_pages.saturating_mul(page_size as u64)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn probe_proc_rss_bytes(_pid: u32) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_pressure_probe_and_self_rss_succeed() {
        let snap = sample_host_pressure(Path::new("/"));
        assert!(snap.disk_available_percent.is_some());
        let rss = probe_proc_rss_bytes(std::process::id());
        assert!(rss > 0, "expected positive RSS for current process");

        let crit = HostPressureSnapshot {
            memory: PressureLevel::Elevated,
            cpu_io: PressureLevel::Critical,
            disk: PressureLevel::Critical,
            disk_available_percent: Some(2),
        };
        assert_eq!(crit.worst(), (PressureLevel::Critical, PressureResource::Disk));
    }
}
