use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    sync::Notify,
    time::{self, Instant},
};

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
    suspend_changed: Arc<Notify>,
}

impl HostClock {
    pub fn new() -> Self {
        let (wall, monotonic_start) = Self::sample_system();
        Self {
            unix_start: wall.duration_since(UNIX_EPOCH).unwrap_or_default(),
            monotonic_start,
            suspended_ms: Arc::new(AtomicU64::new(0)),
            suspend_changed: Arc::new(Notify::new()),
        }
    }

    /// Sample the uncorrected clocks together for host suspension detection.
    pub fn sample_system() -> (SystemTime, Instant) {
        (SystemTime::now(), Instant::now())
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
    /// The runtime timer used for bounded local I/O and idle durations.
    pub fn monotonic_now(&self) -> Instant {
        Instant::now()
    }

    pub fn now_ms(&self) -> u64 {
        self.unix_elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    /// Share a measured sleep gap with every consumer of the resident clock.
    pub fn account_for_suspend(&self, missing: Duration) {
        let millis = u64::try_from(missing.as_millis()).unwrap_or(u64::MAX);
        if millis == 0 {
            return;
        }
        self.suspended_ms
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                Some(previous.saturating_add(millis))
            })
            .expect("suspend correction always has a replacement");
        self.suspend_changed.notify_waiters();
    }

    /// Future deadlines require a Tokio runtime with its time driver enabled.
    pub async fn sleep_until(&self, at_ms: u64) {
        let deadline = Duration::from_millis(at_ms);
        loop {
            let suspended = self.suspend_changed.notified();
            let remaining = deadline.saturating_sub(self.unix_elapsed());
            if remaining.is_zero() {
                return;
            }
            // Keep each sleep within the platform timer's range.
            tokio::select! {
                _ = time::sleep(remaining.min(Duration::from_secs(86_400))) => {}
                _ = suspended => {}
            }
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

    #[tokio::test]
    async fn suspension_rechecks_existing_deadlines_immediately() {
        let clock = HostClock::new();
        let waiter = clock.sleep_until(clock.now_ms().saturating_add(60_000));
        tokio::pin!(waiter);
        std::future::poll_fn(|cx| {
            assert!(waiter.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;

        clock.account_for_suspend(Duration::from_secs(60));
        time::timeout(Duration::from_millis(100), waiter)
            .await
            .unwrap();
    }
}
