//! Independent synchronous Session write health and recovery permits.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use octoii_core::SessionId;
use octoii_protocol::rpc::SessionHealthView;
use octoii_storage::{FenceState, StoreError};
use tokio::sync::watch;

use crate::error::DaemonError;

type Result<T> = std::result::Result<T, DaemonError>;

const FIRST_RETRY_MS: u64 = 1_000;
const MAX_RETRY_MS: u64 = 30_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SessionHealth {
    Healthy {
        lease_gen: u64,
    },
    Degraded {
        since_ms: u64,
        reason: StoreError,
        attempts: u32,
        next_retry_ms: u64,
    },
    FenceLost {
        observed_at_ms: u64,
        reason: StoreError,
    },
}

impl SessionHealth {
    pub(crate) fn view(&self) -> SessionHealthView {
        match *self {
            Self::Healthy { lease_gen } => SessionHealthView::Healthy { lease_gen },
            Self::Degraded {
                since_ms,
                attempts,
                next_retry_ms,
                ..
            } => SessionHealthView::Degraded {
                since_ms,
                attempts,
                next_retry_ms,
            },
            Self::FenceLost { observed_at_ms, .. } => {
                SessionHealthView::FenceLost { observed_at_ms }
            }
        }
    }
}

struct HealthRows {
    writer: [u8; 32],
    rows: BTreeMap<SessionId, SessionHealth>,
    streams: BTreeMap<SessionId, watch::Sender<SessionHealthView>>,
    recovering: Arc<Mutex<BTreeSet<SessionId>>>,
}

pub(crate) struct RecoveryPermit {
    session: SessionId,
    recovering: Arc<Mutex<BTreeSet<SessionId>>>,
}

impl Drop for RecoveryPermit {
    fn drop(&mut self) {
        self.recovering
            .lock()
            .expect("Session recovery lock")
            .remove(&self.session);
    }
}

pub(crate) const INITIAL: SessionHealth = SessionHealth::Healthy { lease_gen: 0 };

impl HealthRows {
    pub(super) fn new(writer: [u8; 32]) -> Self {
        Self {
            writer,
            rows: BTreeMap::new(),
            streams: BTreeMap::new(),
            recovering: Default::default(),
        }
    }

    pub(super) fn observe(&mut self, session: SessionId) -> watch::Receiver<SessionHealthView> {
        let current = self.rows.get(&session).unwrap_or(&INITIAL).view();
        self.streams
            .entry(session)
            .or_insert_with(|| watch::channel(current).0)
            .subscribe()
    }

    pub(super) fn check(&self, session: SessionId) -> Result<()> {
        match self.rows.get(&session).unwrap_or(&INITIAL) {
            SessionHealth::Healthy { .. } => Ok(()),
            SessionHealth::Degraded { reason, .. } | SessionHealth::FenceLost { reason, .. } => {
                Err(DaemonError::Store(reason.clone()))
            }
        }
    }

    pub(super) fn is_degraded(&self, session: SessionId) -> bool {
        matches!(
            self.rows.get(&session),
            Some(SessionHealth::Degraded { .. })
        )
    }

    pub(super) fn healthy(&mut self, session: SessionId, lease_gen: u64) {
        if !matches!(
            self.rows.get(&session),
            Some(SessionHealth::FenceLost { .. })
        ) {
            self.replace(session, SessionHealth::Healthy { lease_gen });
        }
    }

    pub(super) fn failed(&mut self, session: SessionId, error: &DaemonError, now: u64) {
        let DaemonError::Store(reason) = error else {
            return;
        };
        if matches!(
            self.rows.get(&session),
            Some(SessionHealth::FenceLost { .. })
        ) {
            return;
        }
        let health = if matches!(
            reason,
            StoreError::EpochFenced(FenceState::Held { holder, .. }) if holder.0 != self.writer
        ) {
            SessionHealth::FenceLost {
                observed_at_ms: now,
                reason: reason.clone(),
            }
        } else {
            let (since_ms, attempts) = match self.rows.get(&session) {
                Some(SessionHealth::Degraded {
                    since_ms,
                    attempts,
                    next_retry_ms,
                    ..
                }) => {
                    if now < *next_retry_ms {
                        return;
                    }
                    (*since_ms, attempts.saturating_add(1))
                }
                _ if matches!(
                    reason,
                    StoreError::EpochFenced(_)
                        | StoreError::Persistence { .. }
                        | StoreError::Transient { .. }
                        | StoreError::HeadConflict { .. }
                        | StoreError::EngineClosed
                ) =>
                {
                    (now, 0)
                }
                _ => return,
            };
            let delay = (FIRST_RETRY_MS << attempts.min(5)).min(MAX_RETRY_MS);
            SessionHealth::Degraded {
                since_ms,
                reason: reason.clone(),
                attempts,
                next_retry_ms: now.saturating_add(delay),
            }
        };
        self.replace(session, health);
    }

    fn begin_recovery(&self, session: SessionId) -> Result<RecoveryPermit> {
        if !self
            .recovering
            .lock()
            .expect("Session recovery lock")
            .insert(session)
        {
            return Err(StoreError::Transient {
                detail: "Session write recovery is already in progress".into(),
            }
            .into());
        }
        Ok(RecoveryPermit {
            session,
            recovering: self.recovering.clone(),
        })
    }

    pub(super) fn retry_due(&self, now: u64) -> Vec<SessionId> {
        let recovering = self.recovering.lock().expect("Session recovery lock");
        self.rows
            .iter()
            .filter_map(|(&session, health)| match health {
                SessionHealth::Degraded { next_retry_ms, .. }
                    if *next_retry_ms <= now && !recovering.contains(&session) =>
                {
                    Some(session)
                }
                _ => None,
            })
            .collect()
    }

    fn replace(&mut self, session: SessionId, health: SessionHealth) {
        if self.rows.get(&session).unwrap_or(&INITIAL) != &health {
            tracing::debug!(%session, ?health, "Session write health changed");
            if let Some(stream) = self.streams.get(&session) {
                stream.send_if_modified(|current| {
                    let view = health.view();
                    if *current == view {
                        return false;
                    }
                    *current = view;
                    true
                });
            }
            self.rows.insert(session, health);
        }
    }
}

#[derive(Clone)]
pub(crate) struct SessionHealthTable(Arc<Mutex<HealthRows>>);

impl SessionHealthTable {
    pub(crate) fn new(writer: [u8; 32]) -> Self {
        Self(Arc::new(Mutex::new(HealthRows::new(writer))))
    }

    pub(crate) fn check(&self, session: SessionId) -> Result<()> {
        self.0.lock().expect("Session health lock").check(session)
    }

    pub(crate) fn observed(&self, session: SessionId) -> Option<SessionHealth> {
        self.0
            .lock()
            .expect("Session health lock")
            .rows
            .get(&session)
            .cloned()
    }

    pub(crate) fn forget(&self, session: SessionId) {
        self.0
            .lock()
            .expect("Session health lock")
            .rows
            .remove(&session);
    }

    pub(crate) fn observe(&self, session: SessionId) -> watch::Receiver<SessionHealthView> {
        self.0.lock().expect("Session health lock").observe(session)
    }

    pub(crate) fn failed(&self, session: SessionId, error: &DaemonError, now: u64) {
        self.0
            .lock()
            .expect("Session health lock")
            .failed(session, error, now);
    }

    pub(crate) fn healthy(&self, session: SessionId, generation: u64) {
        self.0
            .lock()
            .expect("Session health lock")
            .healthy(session, generation);
    }

    pub(crate) fn replace(&self, session: SessionId, health: SessionHealth) {
        self.0
            .lock()
            .expect("Session health lock")
            .replace(session, health);
    }

    pub(crate) fn is_degraded(&self, session: SessionId) -> bool {
        self.0
            .lock()
            .expect("Session health lock")
            .is_degraded(session)
    }

    pub(crate) fn retry_due(&self, now: u64) -> Vec<SessionId> {
        self.0.lock().expect("Session health lock").retry_due(now)
    }

    pub(crate) fn begin_recovery(&self, session: SessionId) -> Result<RecoveryPermit> {
        self.0
            .lock()
            .expect("Session health lock")
            .begin_recovery(session)
    }
}
