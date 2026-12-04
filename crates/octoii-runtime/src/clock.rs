use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::{self, Instant};

/// Unix-epoch milliseconds advanced by Tokio's monotonic clock.
///
/// Create the clock in the runtime that will use it. Sampling the system
/// clock at construction gives persisted leases and alarms a common epoch
/// across processes. Subsequent wall-clock corrections leave this clock's
/// time base fixed for its lifetime.
#[derive(Clone, Copy, Debug)]
pub struct HostClock {
    unix_start: Duration,
    monotonic_start: Instant,
}

impl HostClock {
    pub fn new() -> Self {
        Self {
            unix_start: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default(),
            monotonic_start: Instant::now(),
        }
    }

    fn unix_elapsed(&self) -> Duration {
        self.unix_start
            .saturating_add(self.monotonic_start.elapsed())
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

impl siphon_durable::Clock for HostClock {
    fn now_ms(&self) -> u64 {
        self.now_ms()
    }

    async fn sleep_until(&self, at_ms: u64) {
        self.sleep_until(at_ms).await;
    }
}
