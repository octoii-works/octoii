//! RFC-0002 §1.1: Native host pressure sampling (Linux PSI / disk `statvfs`)
//! normalized into `HostPressureLevel`.

use std::path::Path;

use octoii_core::ring0::HostPressureLevel;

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

/// Normalizes a Linux PSI sample into the 3-level Ring 0 pressure state.
pub fn classify_psi(sample: PsiSample) -> HostPressureLevel {
    if sample.full_avg10 >= 25.0 || sample.some_avg10 >= 60.0 {
        HostPressureLevel::Critical
    } else if sample.full_avg10 >= 5.0 || sample.some_avg10 >= 20.0 {
        HostPressureLevel::Elevated
    } else {
        HostPressureLevel::Normal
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
pub fn classify_disk_available_percent(avail_pct: u8) -> HostPressureLevel {
    if avail_pct <= 3 {
        HostPressureLevel::Critical
    } else if avail_pct <= 10 {
        HostPressureLevel::Elevated
    } else {
        HostPressureLevel::Normal
    }
}

/// Reads Linux `/proc/pressure/{memory,cpu,io}` when running on Linux.
#[cfg(target_os = "linux")]
pub fn probe_linux_pressure() -> (HostPressureLevel, HostPressureLevel) {
    let mem = std::fs::read_to_string("/proc/pressure/memory")
        .map(|s| classify_psi(parse_linux_psi(&s)))
        .unwrap_or(HostPressureLevel::Normal);
    let cpu = std::fs::read_to_string("/proc/pressure/cpu")
        .map(|s| classify_psi(parse_linux_psi(&s)))
        .unwrap_or(HostPressureLevel::Normal);
    let io = std::fs::read_to_string("/proc/pressure/io")
        .map(|s| classify_psi(parse_linux_psi(&s)))
        .unwrap_or(HostPressureLevel::Normal);
    (mem, cpu.max(io))
}
