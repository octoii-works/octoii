//! Resident automation runs bounded script jobs and advances Session schedules.

use std::{cell::Cell, io, rc::Rc};

use octoii_core::SessionId;

pub(crate) mod schedule;
pub(crate) mod worker_pool;

use worker_pool::WorkerPool;

#[derive(Clone)]
pub(crate) struct AutomationService {
    pub(crate) workers: WorkerPool,
    schedule_cursor: Rc<Cell<Option<SessionId>>>,
}

impl AutomationService {
    pub(crate) fn start() -> io::Result<Self> {
        Ok(Self {
            workers: WorkerPool::start()?,
            schedule_cursor: Rc::new(Cell::new(None)),
        })
    }

    pub(crate) fn last_polled_session(&self) -> Option<SessionId> {
        self.schedule_cursor.get()
    }

    pub(crate) fn mark_session_polled(&self, session: SessionId) {
        self.schedule_cursor.set(Some(session));
    }
}
