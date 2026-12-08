//! Resident automation runs bounded script jobs and advances Session schedules.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    io,
    rc::Rc,
};

use octoii_core::{SessionId, schedule::ScheduleId};

pub(crate) mod schedule;
pub(crate) mod worker_pool;

use worker_pool::WorkerPool;

#[cfg(test)]
type ScheduledVmPause = (tokio::sync::oneshot::Sender<()>, std::time::Duration);

#[derive(Clone)]
pub(crate) struct AutomationService {
    pub(crate) workers: WorkerPool,
    schedule_cursor: Rc<Cell<Option<SessionId>>>,
    active_schedules: Rc<RefCell<BTreeSet<(SessionId, ScheduleId)>>>,
    #[cfg(test)]
    pub(crate) schedule_vm_delay: Rc<RefCell<Option<ScheduledVmPause>>>,
}

impl AutomationService {
    pub(crate) fn start() -> io::Result<Self> {
        Ok(Self {
            workers: WorkerPool::start()?,
            schedule_cursor: Rc::new(Cell::new(None)),
            active_schedules: Default::default(),
            #[cfg(test)]
            schedule_vm_delay: Default::default(),
        })
    }

    pub(crate) fn last_polled_session(&self) -> Option<SessionId> {
        self.schedule_cursor.get()
    }

    pub(crate) fn mark_session_polled(&self, session: SessionId) {
        self.schedule_cursor.set(Some(session));
    }
}
