//! Resident automation hosts script evaluation and serializes approved graph changes.

use std::{cell::Cell, io, rc::Rc, sync::Arc};

use octoii_core::SessionId;
use octoii_protocol::config::ConfigSnapshot;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) mod config_events;
pub(crate) mod init_config;
pub(crate) mod schedule;
pub(crate) mod worker_pool;

use worker_pool::WorkerPool;

#[derive(Clone)]
pub(crate) struct AutomationService {
    pub(crate) workers: WorkerPool,
    pub(crate) events: config_events::ConfigEvents,
    config: Rc<ConfigState>,
    schedule_cursor: Rc<Cell<Option<SessionId>>>,
}

struct ConfigState {
    publication: Arc<Semaphore>,
    applied: Cell<Option<[u8; 32]>>,
    retry_ms: Cell<u64>,
}

impl AutomationService {
    pub(crate) fn start(snapshot: ConfigSnapshot) -> io::Result<Self> {
        Ok(Self {
            workers: WorkerPool::start()?,
            events: config_events::ConfigEvents::new(snapshot),
            config: Rc::new(ConfigState {
                publication: Arc::new(Semaphore::new(1)),
                applied: Cell::new(None),
                retry_ms: Cell::new(0),
            }),
            schedule_cursor: Rc::new(Cell::new(None)),
        })
    }

    pub(crate) async fn reserve_config(&self) -> OwnedSemaphorePermit {
        self.config
            .publication
            .clone()
            .acquire_owned()
            .await
            .expect("config publication semaphore stays open")
    }

    pub(crate) fn try_reconcile(&self, now: u64) -> Option<OwnedSemaphorePermit> {
        if now < self.config.retry_ms.get() {
            return None;
        }
        let permit = self.config.publication.clone().try_acquire_owned().ok()?;
        self.config.retry_ms.set(now.saturating_add(5_000));
        Some(permit)
    }

    pub(crate) fn applied(&self, digest: [u8; 32]) -> bool {
        self.config.applied.get() == Some(digest)
    }

    pub(crate) fn mark_applied(&self, digest: [u8; 32]) {
        self.config.applied.set(Some(digest));
    }

    pub(crate) fn last_polled_session(&self) -> Option<SessionId> {
        self.schedule_cursor.get()
    }

    pub(crate) fn mark_session_polled(&self, session: SessionId) {
        self.schedule_cursor.set(Some(session));
    }
}
