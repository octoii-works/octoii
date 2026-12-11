//! Wall-clock abstraction (system time in production, controllable clock in tests).

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};

/// Shareable clock handle providing Unix epoch milliseconds.
#[derive(Clone)]
pub struct HostClock {
    fixed_ms: Option<Arc<AtomicU64>>,
}

impl Default for HostClock {
    fn default() -> Self {
        Self::system()
    }
}

impl HostClock {
    pub fn system() -> Self {
        Self { fixed_ms: None }
    }

    /// Deterministic clock initialized to `start_ms` (for unit/integration tests).
    pub fn fixed(start_ms: u64) -> Self {
        Self {
            fixed_ms: Some(Arc::new(AtomicU64::new(start_ms))),
        }
    }

    pub fn now_ms(&self) -> u64 {
        if let Some(fixed) = &self.fixed_ms {
            return fixed.load(Ordering::Acquire);
        }
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Advances a deterministic test clock by `delta_ms`.
    pub fn advance_ms(&self, delta_ms: u64) {
        if let Some(fixed) = &self.fixed_ms {
            fixed.fetch_add(delta_ms, Ordering::AcqRel);
        }
    }
}
