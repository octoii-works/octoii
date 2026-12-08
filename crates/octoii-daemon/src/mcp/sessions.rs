//! Short registry guards around a bounded set of independently owned sessions.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use octoii_core::WorkspaceId;
use octoii_protocol::config::MAX_MCP_SERVERS;
use octoii_protocol::rpc::SidecarTarget;
use octoii_runtime::HostClock;
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, watch},
    time::{Instant, sleep_until},
};

use super::{ManagedScope, McpContext, McpError, McpTarget, Result, Session};

pub(super) const MAX_SESSIONS: usize = MAX_MCP_SERVERS;
const MAX_SESSION_CALLS: usize = 16;
const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone)]
pub(super) struct Registry {
    table: Arc<Mutex<BTreeMap<Key, Arc<Seat>>>>,
    clock: HostClock,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Key {
    pub(super) server: [u8; 32],
    workspace: Option<(WorkspaceId, u64, u64, u64)>,
    context: McpContext,
    managed: Option<ManagedScope>,
}

pub(super) struct Seat {
    pub(super) session: AsyncMutex<Option<Session>>,
    slots: Arc<Semaphore>,
    pub(super) cancel: watch::Sender<bool>,
    control_socket: Mutex<Option<Weak<PathBuf>>>,
    last: Mutex<Instant>,
}

pub(super) struct Reservation {
    registry: Registry,
    key: Key,
    pub(super) seat: Arc<Seat>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Key {
    pub(super) fn new(target: McpTarget<'_>, context: McpContext) -> Result<Self> {
        Ok(Self {
            server: declaration(target)?,
            workspace: target.workspace.map(|workspace| {
                (
                    workspace.id,
                    workspace.generation,
                    workspace.identity.device,
                    workspace.identity.inode,
                )
            }),
            context,
            managed: target.managed,
        })
    }

    pub(super) fn workspace(&self) -> Option<WorkspaceId> {
        self.workspace.map(|(id, ..)| id)
    }

    pub(super) fn configuration(&self) -> [u8; 32] {
        self.context.configuration
    }
}

pub(super) fn declaration(target: McpTarget<'_>) -> Result<[u8; 32]> {
    let origin = target
        .origin
        .map(|id| {
            let workspace = target
                .workspace
                .filter(|workspace| workspace.id == id)
                .ok_or(McpError::Workspace)?;
            Ok((id, workspace.generation, workspace.identity))
        })
        .transpose()?;
    let canonical = serde_json::to_vec(&(origin, target.id, target.spec))
        .map_err(|_| McpError::InvalidServer)?;
    Ok(blake3::derive_key("octoii/v1/mcp-server", &canonical))
}

impl Registry {
    pub(super) fn new(clock: HostClock) -> Self {
        Self {
            table: Arc::new(Mutex::new(BTreeMap::new())),
            clock,
        }
    }
    pub(super) fn reserve(&self, key: Key) -> Result<Reservation> {
        let mut table = self.table.lock().map_err(|_| McpError::Busy)?;
        let (seat, new) = if let Some(seat) = table.get(&key) {
            (seat.clone(), false)
        } else {
            if table.len() >= MAX_SESSIONS {
                return Err(McpError::Busy);
            }
            let seat = Arc::new(Seat {
                session: AsyncMutex::new(None),
                slots: Arc::new(Semaphore::new(MAX_SESSION_CALLS)),
                cancel: watch::channel(false).0,
                control_socket: Mutex::new(None),
                last: Mutex::new(self.clock.monotonic_now()),
            });
            table.insert(key, seat.clone());
            (seat, true)
        };
        let permit = seat
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| McpError::Busy)?;
        seat.touch(self.clock.monotonic_now());
        drop(table);
        if new {
            tokio::spawn(expire(
                Arc::downgrade(&self.table),
                key,
                Arc::downgrade(&seat),
                self.clock.clone(),
            ));
        }
        Ok(Reservation {
            registry: self.clone(),
            key,
            seat,
            permit: Some(permit),
        })
    }

    pub(super) fn invalidate(&self, matches: impl Fn(&Key) -> bool) {
        let removed = {
            let mut table = self.table.lock().expect("MCP registry is consistent");
            table
                .extract_if(.., |key, _| matches(key))
                .collect::<Vec<_>>()
        };
        for (_, seat) in removed {
            seat.cancel.send_replace(true);
        }
    }

    pub(super) fn managed(
        &self,
        target: SidecarTarget,
        configuration: [u8; 32],
    ) -> Result<Arc<Seat>> {
        let table = self.table.lock().map_err(|_| McpError::Busy)?;
        let mut matching = table.iter().filter(|(key, _)| {
            key.context.configuration == configuration
                && key.managed.is_some_and(|scope| scope.target == target)
        });
        let (_, seat) = matching.next().ok_or(McpError::Transport)?;
        if matching.next().is_some() {
            return Err(McpError::Busy);
        }
        Ok(seat.clone())
    }

    pub(super) fn take_managed(&self, target: SidecarTarget) -> Vec<(ManagedScope, Arc<Seat>)> {
        self.table
            .lock()
            .expect("MCP registry is consistent")
            .extract_if(.., |key, _| {
                key.managed.is_some_and(|scope| scope.target == target)
            })
            .filter_map(|(key, seat)| Some((key.managed?, seat)))
            .collect()
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.seat.touch(self.registry.clock.monotonic_now());
        let mut table = self
            .registry
            .table
            .lock()
            .expect("MCP registry is consistent");
        drop(self.permit.take());
        if table
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.seat))
            && self.seat.slots.available_permits() == MAX_SESSION_CALLS
            && self
                .seat
                .session
                .try_lock()
                .is_ok_and(|session| session.is_none())
        {
            table.remove(&self.key);
        }
    }
}

impl Seat {
    pub(super) fn set_control_socket(&self, socket: Option<&Arc<PathBuf>>) {
        *self
            .control_socket
            .lock()
            .expect("MCP control endpoint is consistent") = socket.map(Arc::downgrade);
    }

    pub(super) fn control_socket(&self) -> Option<Arc<PathBuf>> {
        self.control_socket.lock().ok()?.as_ref()?.upgrade()
    }

    fn touch(&self, now: Instant) {
        *self.last.lock().expect("MCP session clock is consistent") = now;
    }

    fn expiry(&self) -> Instant {
        *self.last.lock().expect("MCP session clock is consistent") + IDLE_TIMEOUT
    }
}

async fn expire(
    registry: Weak<Mutex<BTreeMap<Key, Arc<Seat>>>>,
    key: Key,
    seat: Weak<Seat>,
    clock: HostClock,
) {
    let Some(current) = seat.upgrade() else {
        return;
    };
    let mut cancel = current.cancel.subscribe();
    let mut wake = current.expiry();
    drop(current);
    loop {
        tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => return,
            _ = sleep_until(wake) => {}
        }
        let Some(registry) = registry.upgrade() else {
            return;
        };
        let Some(current) = seat.upgrade() else {
            return;
        };
        let mut table = registry.lock().expect("MCP registry is consistent");
        if table
            .get(&key)
            .is_none_or(|entry| !Arc::ptr_eq(entry, &current))
        {
            return;
        }
        wake = current.expiry();
        if wake <= clock.monotonic_now() {
            if current.slots.available_permits() == MAX_SESSION_CALLS {
                table.remove(&key);
                drop(table);
                current.cancel.send_replace(true);
                return;
            }
            wake = clock.monotonic_now() + super::TIMEOUT;
        }
    }
}
