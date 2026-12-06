use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::time::{self, Instant};

/// Unix-epoch milliseconds advanced by Tokio's monotonic clock.
///
/// Create the clock in the runtime that will use it. Sampling the system
/// clock at construction gives persisted leases and alarms a common epoch
/// across processes. The resident host can account for a measured suspension
/// gap on platforms whose monotonic clock stops during system sleep.
#[derive(Clone, Debug)]
pub struct HostClock {
    unix_start: Duration,
    monotonic_start: Instant,
    suspended_ms: Arc<AtomicU64>,
}

impl HostClock {
    pub fn new() -> Self {
        Self {
            unix_start: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default(),
            monotonic_start: Instant::now(),
            suspended_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn unix_elapsed(&self) -> Duration {
        self.unix_start
            .saturating_add(self.monotonic_start.elapsed())
            .saturating_add(Duration::from_millis(
                self.suspended_ms.load(Ordering::Relaxed),
            ))
    }
}

impl Default for HostClock {
    fn default() -> Self {
        Self::new()
    }
}

impl HostClock {
    pub fn now_ms(&self) -> u64 {
        self.unix_elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    /// Share a measured sleep gap with every consumer of the resident clock.
    pub fn account_for_suspend(&self, missing: Duration) {
        let millis = u64::try_from(missing.as_millis()).unwrap_or(u64::MAX);
        self.suspended_ms
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                Some(previous.saturating_add(millis))
            })
            .expect("suspend correction always has a replacement");
    }

    /// Future deadlines require a Tokio runtime with its time driver enabled.
    pub async fn sleep_until(&self, at_ms: u64) {
        let deadline = Duration::from_millis(at_ms);
        loop {
            let remaining = deadline.saturating_sub(self.unix_elapsed());
            if remaining.is_zero() {
                return;
            }
            // Keep each sleep within the platform timer's range.
            time::sleep(remaining.min(Duration::from_secs(86_400))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspension_correction_reaches_all_clones_and_remains_monotonic() {
        let clock = HostClock::new();
        let other = clock.clone();
        let initial = clock.now_ms();
        clock.account_for_suspend(Duration::from_secs(30));
        assert!(other.now_ms() >= initial + 30_000);
        assert_eq!(other.suspended_ms.load(Ordering::Relaxed), 30_000);
    }
}
