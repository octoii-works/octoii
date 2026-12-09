//! Transport-independent application state and shared resource handles.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use octoii_core::{
    Cascade, ProcInstance, ProcRecord, ProcRef, SessionId, SessionRecord, SpawnRequest, WorkspaceId,
};
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::{HostRuntime, Result, runtime::AbortOnDrop, terminal::TerminalSnapshot};

pub mod backend;
pub mod diff;
pub mod fixture_backend;
pub mod live_activity;
#[cfg(unix)]
pub mod local_backend;
pub mod local_state;
pub mod overview;
pub mod session;
pub mod settings;
pub mod timeline;

pub use backend::{AppBackend, ConnectivityState, HostFuture, SendOutcome};
pub use fixture_backend::FixtureBackend;
#[cfg(unix)]
pub use local_backend::LocalDaemonBackend;
pub use overview::OverviewStore;
pub use session::SessionHandle;
pub use settings::SettingsStore;
pub use timeline::ProcTimelineHandle;

use backend::{TerminalControl, TerminalControlHandle};
use local_state::LocalState;

pub struct AppHost {
    runtime: Arc<HostRuntime>,
    backend: Arc<dyn AppBackend>,
    overview: Arc<OverviewStore>,
    settings: Arc<SettingsStore>,
    sessions: Mutex<BTreeMap<SessionId, Weak<SessionHandle>>>,
    timelines: Mutex<BTreeMap<ProcInstance, Weak<ProcTimelineHandle>>>,
    terminals: Mutex<BTreeMap<ProcInstance, Weak<TerminalHandle>>>,
}

impl AppHost {
    pub fn new(runtime: Arc<HostRuntime>, backend: Arc<dyn AppBackend>) -> Self {
        Self::with_local_state(runtime, backend, LocalState::default())
    }

    pub fn with_local_state(
        runtime: Arc<HostRuntime>,
        backend: Arc<dyn AppBackend>,
        local: LocalState,
    ) -> Self {
        Self {
            overview: Arc::new(OverviewStore::start(
                runtime.clone(),
                backend.clone(),
                local,
            )),
            settings: Arc::new(SettingsStore::new(backend.clone())),
            runtime,
            backend,
            sessions: Mutex::default(),
            timelines: Mutex::default(),
            terminals: Mutex::default(),
        }
    }

    pub fn overview(&self) -> Arc<OverviewStore> {
        self.overview.clone()
    }

    pub fn settings(&self) -> Arc<SettingsStore> {
        self.settings.clone()
    }

    pub fn session(&self, id: SessionId) -> Arc<SessionHandle> {
        pooled(&self.sessions, id, || {
            SessionHandle::start(
                id,
                self.runtime.clone(),
                self.backend.clone(),
                self.overview.clone(),
                self.settings.clone(),
            )
        })
    }

    pub fn timeline(&self, target: ProcInstance) -> Arc<ProcTimelineHandle> {
        pooled(&self.timelines, target, || {
            ProcTimelineHandle::start(
                target,
                self.runtime.clone(),
                self.backend.clone(),
                self.overview.clone(),
            )
        })
    }

    pub fn terminal(&self, target: ProcInstance) -> Arc<TerminalHandle> {
        pooled(&self.terminals, target, || {
            TerminalHandle::start(target, self.runtime.clone(), self.backend.clone())
        })
    }

    pub async fn create_session(
        &self,
        workspace: WorkspaceId,
        title: String,
    ) -> Result<SessionRecord> {
        self.backend.create_session(workspace, title).await
    }

    pub async fn spawn_proc(&self, session: SessionId, spec: SpawnRequest) -> Result<ProcRecord> {
        self.backend.spawn_proc(session, spec).await
    }

    pub async fn fork_session(
        &self,
        session: SessionId,
        title: String,
        spec: SpawnRequest,
    ) -> Result<SessionRecord> {
        self.backend.fork_session(session, title, spec).await
    }

    pub async fn stop_proc(&self, target: ProcRef, cascade: Cascade) -> Result<Vec<ProcInstance>> {
        self.backend.stop_proc(target, cascade).await
    }
}

fn pooled<K: Ord, T>(
    pool: &Mutex<BTreeMap<K, Weak<T>>>,
    key: K,
    create: impl FnOnce() -> T,
) -> Arc<T> {
    let mut pool = pool.lock().expect("application handle pool");
    if let Some(handle) = pool.get(&key).and_then(Weak::upgrade) {
        return handle;
    }
    pool.retain(|_, handle| handle.strong_count() != 0);
    let handle = Arc::new(create());
    pool.insert(key, Arc::downgrade(&handle));
    handle
}

pub struct TerminalHandle {
    target: ProcInstance,
    backend: Arc<dyn AppBackend>,
    state: watch::Receiver<TerminalSnapshot>,
    seat: AsyncMutex<Option<Weak<dyn TerminalControl>>>,
    _task: AbortOnDrop,
    _runtime: Arc<HostRuntime>,
}

impl TerminalHandle {
    fn start(
        target: ProcInstance,
        runtime: Arc<HostRuntime>,
        backend: Arc<dyn AppBackend>,
    ) -> Self {
        use futures_util::StreamExt;
        let (publish, state) = watch::channel(TerminalSnapshot::NeedsRejoin);
        let source = backend.clone();
        let task = runtime.handle().spawn(async move {
            let mut retry = Retry::default();
            loop {
                if let Ok(mut stream) = source.observe_terminal(target).await {
                    while let Some(Ok(snapshot)) = stream.next().await {
                        if snapshot == TerminalSnapshot::NeedsRejoin {
                            break;
                        }
                        retry.reset();
                        publish.send_replace(snapshot);
                    }
                }
                publish.send_replace(TerminalSnapshot::NeedsRejoin);
                retry.wait().await;
            }
        });
        Self {
            target,
            backend,
            state,
            seat: AsyncMutex::new(None),
            _task: AbortOnDrop(task.abort_handle()),
            _runtime: runtime,
        }
    }

    pub fn target(&self) -> ProcInstance {
        self.target
    }

    pub fn subscribe(&self) -> watch::Receiver<TerminalSnapshot> {
        self.state.clone()
    }

    pub async fn control(&self) -> Result<TerminalControlHandle> {
        let mut seat = self.seat.lock().await;
        if let Some(seat) = seat.as_ref().and_then(Weak::upgrade)
            && seat.is_connected()
        {
            return Ok(seat);
        }
        let control = self.backend.control_terminal(self.target).await?;
        *seat = Some(Arc::downgrade(&control));
        Ok(control)
    }

    pub async fn history(
        &self,
        session: SessionId,
        before_line: u64,
        limit: u16,
    ) -> Result<octoii_protocol::terminal::TerminalHistory> {
        self.backend
            .read_terminal_history(session, self.target, before_line, limit)
            .await
    }
}

struct Retry(u64);

impl Default for Retry {
    fn default() -> Self {
        Self(200)
    }
}

impl Retry {
    fn delay(&self) -> u64 {
        self.0
    }

    fn reset(&mut self) {
        *self = Self::default();
    }

    async fn wait(&mut self) {
        tokio::time::sleep(Duration::from_millis(self.0)).await;
        self.0 = (self.0 * 2).min(5_000);
    }
}

#[cfg(test)]
mod tests;
