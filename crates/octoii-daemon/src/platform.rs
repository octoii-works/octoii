//! Native resident wake notifications and AC-only idle-sleep assertions.

use octoii_runtime::lifecycle::{PowerAssertion, SleepObserver};
use std::io;
use tokio::sync::watch;

#[cfg(target_os = "macos")]
mod macos_power;

pub(crate) struct Lifecycle {
    wake: watch::Sender<u64>,
    #[cfg(target_os = "macos")]
    _observer: macos_power::WakeObserver,
    #[cfg(target_os = "macos")]
    power: macos_power::IdleSleepAssertion,
}

impl Lifecycle {
    /// Starts observing native wake. Generation zero is the startup baseline.
    pub(crate) fn start() -> io::Result<Self> {
        let (wake, _) = watch::channel(0);
        Ok(Self {
            #[cfg(target_os = "macos")]
            _observer: macos_power::WakeObserver::start(wake.clone())?,
            #[cfg(target_os = "macos")]
            power: macos_power::IdleSleepAssertion::default(),
            wake,
        })
    }
}

impl SleepObserver for Lifecycle {
    fn subscribe(&self) -> watch::Receiver<u64> {
        self.wake.subscribe()
    }
}

impl PowerAssertion for Lifecycle {
    fn set_working(&mut self, working: bool) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            self.power.update(working)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = working;
            Ok(())
        }
    }
}

#[cfg(any(test, target_os = "macos"))]
fn should_assert(working: bool, on_ac: bool) -> bool {
    working && on_ac
}

#[cfg(test)]
mod tests {
    #[test]
    fn assertion_requires_both_work_and_ac() {
        assert!(super::should_assert(true, true));
        assert!(!super::should_assert(true, false));
        assert!(!super::should_assert(false, true));
        assert!(!super::should_assert(false, false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wake_observer_starts_with_no_assertion() {
        use super::{PowerAssertion, SleepObserver};

        let mut lifecycle = super::Lifecycle::start().unwrap();
        assert_eq!(*lifecycle.subscribe().borrow(), 0);
        lifecycle.set_working(false).unwrap();
    }
}

pub(crate) mod workspace;
