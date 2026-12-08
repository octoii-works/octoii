//! Contracts for the host's native sleep and idle-power integration.

use std::io;
use tokio::sync::watch;

/// Reconciles a host assertion with active local work and current power state.
pub trait PowerAssertion {
    fn set_working(&mut self, working: bool) -> io::Result<()>;
}

/// Publishes a new generation after native resume. Zero is the startup baseline.
pub trait SleepObserver {
    fn subscribe(&self) -> watch::Receiver<u64>;
}
