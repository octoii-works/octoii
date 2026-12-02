//! One read-side session for both runtime transports.

use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::Arc,
};

pub(crate) enum HistoryQuery {
    Before(u64),
    Around(u64),
    After(u64),
}

use futures_util::StreamExt;
use octoii_core::{
    agent::{AgentPhase, InboxItem},
    catalog::{ThreadStatus, ThreadSummary, WorkspaceSpec},
};
use siphon_store::{DeviceId, ScopeId};
use tokio::{
    sync::{Mutex, MutexGuard, mpsc, oneshot},
    task::JoinSet,
};

use crate::{
    Backend, BackendConnection, Error, ReadProfile, Result, RuntimeEvent, RuntimeOp, RuntimeReply,
    TurnOutcome,
    ipc::{DaemonStatus, TurnReceipt},
    reactive::{CatalogProjection, Projection, ReactiveStore, Source, WindowId},
    reader::{CanonicalWatermark, ProjectedScope, ScopeNotice},
};

type Work = Box<dyn FnOnce(Rc<Connection>) -> Pin<Box<dyn Future<Output = ()>>> + Send>;

pub(crate) enum Job {
    Run(Work),
    Shutdown,
}

pub(crate) struct Startup {
    pub(crate) device: DeviceId,
    pub(crate) status: Option<DaemonStatus>,
}

pub(crate) struct Connection {
    pub(crate) backend: Rc<dyn Backend>,
    pub(crate) store: ReactiveStore,
    state: Mutex<ReadState>,
    binding: Mutex<()>,
    focus: Mutex<()>,
}

struct ReadState {
    profile: Rc<ReadProfile>,
    notices: mpsc::Sender<ScopeNotice>,
    catalog: ProjectedScope,
    secrets: ProjectedScope,
    threads: BTreeMap<ScopeId, BoundThread>,
    // Keep authenticated ref coordinates after releasing cold snapshots.
    watermarks: BTreeMap<ScopeId, CanonicalWatermark>,
    activity: u64,
}

struct BoundThread {
    thread: String,
    snapshot: ProjectedScope,
    accessed: u64,
}

#[cfg(target_os = "ios")]
const RECENT_IDLE_THREADS: usize = 3;
#[cfg(not(target_os = "ios"))]
const RECENT_IDLE_THREADS: usize = 10;

pub(crate) async fn serve(
    directory: PathBuf,
    connected: Result<BackendConnection>,
    store: ReactiveStore,
    mut jobs: mpsc::Receiver<Job>,
    ready: oneshot::Sender<Result<Startup>>,
) {
    let connected = match connected {
        Ok(connected) => connected,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let BackendConnection {
        backend,
        mut events,
        device,
        status,
        cache,
    } = connected;
    let (notices, mut changes) = mpsc::channel(16);
    let state = match ReadState::open(&directory, device, &store, cache, notices).await {
        Ok(state) => state,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let connection = Rc::new(Connection {
        backend,
        store,
        state: Mutex::new(state),
        binding: Mutex::default(),
        focus: Mutex::default(),
    });
    if ready.send(Ok(Startup { device, status })).is_err() {
        return;
    }

    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            job = jobs.recv() => match job {
                Some(Job::Run(work)) => { tasks.spawn_local(work(Rc::clone(&connection))); }
                Some(Job::Shutdown) | None => break,
            },
            event = events.next() => match event {
                Some(Ok(event)) => {
                    if let Err(error) = connection.event(event).await {
                        tracing::warn!(%error, "could not apply runtime change");
                    }
                }
                Some(Err(error)) => {
                    tracing::warn!(%error, "runtime change subscription stopped");
                    break;
                }
                None => break,
            },
            _ = connection.store.window_closed() => {
                connection.state.lock().await.evict_cold_threads(&connection.store);
            }
            Some(notice) = changes.recv() => {
                if let Err(error) = connection.scope_notice(notice).await {
                    tracing::warn!(%error, "could not apply scope change");
                }
            },
            task = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = task {
                    tracing::warn!(%error, "runtime client task stopped");
                }
            },
        }
    }
    connection.backend.drain(tasks).await;
}

impl ReadState {
    async fn open(
        directory: &Path,
        device: DeviceId,
        store: &ReactiveStore,
        cache: Option<Arc<siphon_db::NodeCache>>,
        notices: mpsc::Sender<ScopeNotice>,
    ) -> Result<Self> {
        let profile = match cache {
            Some(cache) => ReadProfile::open_with_cache(directory, cache).await?,
            None => ReadProfile::open(directory).await?,
        };
        if profile.device_id() != device {
            return Err(Error::DaemonProtocol(
                "backend belongs to a different profile",
            ));
        }
        let mut state = Self {
            profile: Rc::new(profile),
            notices,
            catalog: ProjectedScope::default(),
            secrets: ProjectedScope::default(),
            threads: BTreeMap::new(),
            watermarks: BTreeMap::new(),
            activity: 0,
        };
        state.profile.refresh().await?;
        state.subscribe_catalog(store).await?;
        state.subscribe_secrets(store).await?;
        Ok(state)
    }
}

impl Connection {
    pub(crate) async fn thread_reply(&self, op: RuntimeOp) -> Result<ThreadSummary> {
        let id = thread_id(self.backend.execute(op).await?)?;
        self.state
            .lock()
            .await
            .read_catalog_thread(&id, &self.store)
            .await
    }

    pub(crate) async fn open_thread(&self, thread: &str) -> Result<ThreadSummary> {
        let (mut state, summary) = self.bind_thread(thread).await?;
        state.evict_cold_threads(&self.store);
        Ok(summary)
    }

    pub(crate) async fn focus_thread(
        &self,
        window: ReactiveStore,
        thread: Option<String>,
    ) -> Result<()> {
        let _focus = self.focus.lock().await;
        let mut state = match &thread {
            Some(id) => self.bind_thread(id).await?.0,
            None => self.state.lock().await,
        };
        window.focus_thread(thread)?;
        state.evict_cold_threads(&self.store);
        Ok(())
    }

    async fn bind_thread(
        &self,
        thread: &str,
    ) -> Result<(MutexGuard<'_, ReadState>, ThreadSummary)> {
        let mut state = self.state.lock().await;
        if let Some(summary) = state.access_bound_thread(thread, &self.store.snapshot().catalog) {
            return Ok((state, summary));
        }
        drop(state);
        // Serialize first opens while allowing the watcher to apply commits.
        let _binding = self.binding.lock().await;
        let mut state = self.state.lock().await;
        if let Some(summary) = state.access_bound_thread(thread, &self.store.snapshot().catalog) {
            return Ok((state, summary));
        }
        drop(state);
        let response = self
            .backend
            .execute(RuntimeOp::OpenThread(thread.into()))
            .await?;
        if thread_id(response)? != thread {
            return Err(Error::DaemonProtocol("unexpected thread id"));
        }
        let mut state = self.state.lock().await;
        let summary = state.read_catalog_thread(thread, &self.store).await?;
        state.bind_thread(&summary, &self.store).await?;
        Ok((state, summary))
    }

    pub(crate) async fn load_history(
        &self,
        window: WindowId,
        thread: &str,
        query: HistoryQuery,
    ) -> Result<()> {
        let state = self.state.lock().await;
        let projection = self.store.snapshot();
        if !projection.window_reads_thread(window, thread) {
            return Ok(());
        }
        let Some(row) = projection.threads.get(thread) else {
            return Ok(());
        };
        let Some(summary) = projection.catalog.threads.get(thread) else {
            return Ok(());
        };
        let id = summary.scope_id;
        let Some(bound) = state
            .threads
            .get(&id)
            .filter(|bound| bound.thread == thread)
        else {
            return Ok(());
        };
        let anchor = match query {
            HistoryQuery::Before(before) => {
                if row.transcript_before(window) != Some(before) {
                    return Ok(());
                }
                if row.can_prepend(window, before) {
                    let page = state
                        .profile
                        .older_history(id, &bound.snapshot, before)
                        .await?;
                    self.store.prepend_history(window, thread, before, page);
                    return Ok(());
                }
                before.saturating_sub(1)
            }
            HistoryQuery::After(after) => {
                if row.transcript_after(window) != Some(after) {
                    return Ok(());
                }
                after.saturating_add(1)
            }
            HistoryQuery::Around(seq) => seq,
        };
        let range = state
            .profile
            .bookmark_window(id, &bound.snapshot, anchor, row.transcript_events(window))
            .await?;
        if range.first <= range.last {
            let anchor = anchor.clamp(range.first, range.last);
            self.store
                .show_history_window(window, thread, anchor, range);
        }
        Ok(())
    }

    pub(crate) async fn trim_history(&self, window: WindowId, thread: &str) -> Result<()> {
        let _state = self.state.lock().await;
        self.store.trim_history(window, thread);
        Ok(())
    }

    pub(crate) async fn delete_thread(&self, thread: &str) -> Result<()> {
        self.backend
            .execute(RuntimeOp::DeleteThread(thread.into()))
            .await?
            .ack()?;
        let mut state = self.state.lock().await;
        state.threads.retain(|_, bound| bound.thread != thread);
        self.store.remove_thread(thread)
    }

    pub(crate) async fn register_workspace(&self, path: PathBuf) -> Result<WorkspaceSpec> {
        let RuntimeReply::Workspace(id) = self
            .backend
            .execute(RuntimeOp::RegisterWorkspace(path))
            .await?
        else {
            return Err(Error::DaemonProtocol("expected workspace id"));
        };
        self.state.lock().await.profile.workspace(&id).await
    }

    pub(crate) async fn turn(&self, thread: &str, op: RuntimeOp) -> Result<TurnOutcome> {
        let scope = self.open_thread(thread).await?.scope_id;
        let reply = self.backend.execute(op).await?;
        self.turn_outcome(scope, reply).await
    }

    pub(crate) async fn turn_outcome(
        &self,
        scope: ScopeId,
        reply: RuntimeReply,
    ) -> Result<TurnOutcome> {
        match reply {
            RuntimeReply::Turn(TurnReceipt::Queued) => {
                self.refresh_committed_inbox(scope).await;
                Ok(TurnOutcome::Queued)
            }
            RuntimeReply::Turn(TurnReceipt::Complete(None)) => {
                Ok(TurnOutcome::Complete(Vec::new()))
            }
            RuntimeReply::Turn(TurnReceipt::Complete(Some(range))) => {
                let events = self
                    .state
                    .lock()
                    .await
                    .profile
                    .history_range(scope, range)
                    .await?;
                Ok(TurnOutcome::Complete(events))
            }
            _ => Err(Error::DaemonProtocol("expected turn receipt")),
        }
    }

    pub(crate) async fn queue(&self, thread: String, item: InboxItem) -> Result<()> {
        let scope = self.open_thread(&thread).await?.scope_id;
        self.backend
            .execute(RuntimeOp::Queue { thread, item })
            .await?
            .ack()?;
        self.refresh_committed_inbox(scope).await;
        Ok(())
    }

    async fn refresh_committed_inbox(&self, scope: ScopeId) {
        // Detached proposals do not emit Siphon ref-watch events.
        if let Err(error) = self
            .state
            .lock()
            .await
            .refresh_inbox(scope, &self.store)
            .await
        {
            tracing::warn!(%error, "could not refresh the committed inbox");
        }
    }

    pub(crate) async fn watched_threads(&self) -> Result<Vec<crate::ThreadWatches>> {
        let profile = Rc::clone(&self.state.lock().await.profile);
        profile.watched_threads().await
    }

    pub(crate) async fn skills(&self) -> Result<Vec<octoii_core::memory::MemoryEntry>> {
        let state = self.state.lock().await;
        state.profile.refresh().await?;
        state.profile.skills().await
    }

    async fn event(&self, event: RuntimeEvent) -> Result<()> {
        match event {
            RuntimeEvent::ScopeChanged(id) => {
                let mut state = self.state.lock().await;
                state.nudge(id, &self.store).await?;
                state.evict_cold_threads(&self.store);
                Ok(())
            }
            RuntimeEvent::ScopesReset => {
                let mut state = self.state.lock().await;
                state.nudge_all(&self.store).await?;
                state.evict_cold_threads(&self.store);
                Ok(())
            }
            RuntimeEvent::PeerPath { peer, path } => {
                self.store.set_peer_path(&peer, path);
                Ok(())
            }
            RuntimeEvent::Live(_) | RuntimeEvent::LiveSnapshot(_) => {
                Err(Error::DaemonProtocol("live event on change stream"))
            }
        }
    }

    async fn scope_notice(&self, notice: ScopeNotice) -> Result<()> {
        let mut state = self.state.lock().await;
        state.apply_notice(notice, &self.store).await?;
        state.evict_cold_threads(&self.store);
        Ok(())
    }
}

fn thread_id(response: RuntimeReply) -> Result<String> {
    match response {
        RuntimeReply::Thread(id) => Ok(id),
        _ => Err(Error::DaemonProtocol("expected thread id")),
    }
}
impl ReadState {
    async fn subscribe_catalog(&mut self, store: &ReactiveStore) -> Result<()> {
        self.profile
            .subscribe_scope(
                self.profile.catalog_id(),
                &Source::Catalog,
                &mut self.catalog,
                &self.notices,
                &mut self.watermarks,
                store,
            )
            .await?;
        self.reconcile_catalog(store).await
    }

    async fn subscribe_secrets(&mut self, store: &ReactiveStore) -> Result<()> {
        self.profile
            .subscribe_scope(
                self.profile.secrets_id(),
                &Source::Secrets,
                &mut self.secrets,
                &self.notices,
                &mut self.watermarks,
                store,
            )
            .await
    }

    async fn read_catalog_thread(
        &mut self,
        thread: &str,
        store: &ReactiveStore,
    ) -> Result<ThreadSummary> {
        self.profile
            .read_catalog_thread(thread, &mut self.catalog, store)
            .await
    }

    fn access_bound_thread(
        &mut self,
        thread: &str,
        catalog: &CatalogProjection,
    ) -> Option<ThreadSummary> {
        if !self.catalog.is_verified() {
            return None;
        }
        let summary = catalog.threads.get(thread)?;
        let bound = self.threads.get_mut(&summary.scope_id)?;
        if bound.thread != thread || !bound.snapshot.is_verified() {
            return None;
        }
        self.activity += 1;
        bound.accessed = self.activity;
        Some(summary.clone())
    }

    async fn bind_thread(&mut self, summary: &ThreadSummary, store: &ReactiveStore) -> Result<()> {
        let id = summary.scope_id;
        let thread = &summary.id;
        let mut initial = ProjectedScope::default();
        let projected = match self.threads.get_mut(&id) {
            Some(bound) if bound.thread == *thread => &mut bound.snapshot,
            Some(_) => return Err(Error::DaemonProtocol("thread scope is already bound")),
            None => &mut initial,
        };
        self.profile
            .subscribe_scope(
                id,
                &Source::Thread(thread.clone()),
                projected,
                &self.notices,
                &mut self.watermarks,
                store,
            )
            .await?;
        self.activity += 1;
        self.threads
            .entry(id)
            .or_insert_with(|| BoundThread {
                thread: thread.clone(),
                snapshot: initial,
                accessed: self.activity,
            })
            .accessed = self.activity;
        Ok(())
    }

    fn evict_cold_threads(&mut self, store: &ReactiveStore) {
        let projection = store.snapshot();
        let mut idle: Vec<_> = self
            .threads
            .iter()
            .filter(|(_, bound)| !thread_is_pinned(&bound.thread, &projection))
            .map(|(&id, bound)| (bound.accessed, id))
            .collect();
        let overflow = idle.len().saturating_sub(RECENT_IDLE_THREADS);
        if overflow == 0 {
            return;
        }
        idle.sort_unstable();
        let evicted: Vec<_> = idle
            .into_iter()
            .take(overflow)
            .filter_map(|(_, id)| self.threads.remove(&id).map(|bound| bound.thread))
            .collect();
        store.evict_threads(&evicted);
    }

    async fn reconcile_catalog(&mut self, store: &ReactiveStore) -> Result<()> {
        store.set_paired_devices(self.profile.paired_device_ids()?);
        let projection = store.snapshot();
        self.threads.retain(|id, bound| {
            projection
                .catalog
                .threads
                .get(&bound.thread)
                .is_some_and(|summary| summary.scope_id == *id)
        });
        for summary in projection
            .catalog
            .threads
            .values()
            .filter(|summary| catalog_pins(summary))
        {
            if !self
                .threads
                .get(&summary.scope_id)
                .is_some_and(|bound| bound.snapshot.is_verified())
                && let Err(error) = self.bind_thread(summary, store).await
            {
                tracing::debug!(%error, thread = %summary.id, "pinned thread projection is not available yet");
            }
        }
        Ok(())
    }

    async fn nudge(&mut self, id: ScopeId, store: &ReactiveStore) -> Result<()> {
        self.profile.refresh().await?;
        self.recover_scope(id, store).await
    }

    async fn nudge_all(&mut self, store: &ReactiveStore) -> Result<()> {
        self.profile.refresh().await?;
        let ids: Vec<_> = [self.profile.catalog_id(), self.profile.secrets_id()]
            .into_iter()
            .chain(self.threads.keys().copied())
            .collect();
        for id in ids {
            if let Err(error) = self.recover_scope(id, store).await {
                tracing::warn!(%error, "could not refresh bound scope");
            }
        }
        self.reconcile_catalog(store).await
    }

    async fn recover_scope(&mut self, id: ScopeId, store: &ReactiveStore) -> Result<()> {
        if id == self.profile.catalog_id() {
            if !self.catalog.is_verified() {
                self.subscribe_catalog(store).await?;
            } else {
                store.set_paired_devices(self.profile.paired_device_ids()?);
            }
        } else if id == self.profile.secrets_id() {
            if !self.secrets.is_verified() {
                self.subscribe_secrets(store).await?;
            }
        } else if self
            .threads
            .get(&id)
            .is_some_and(|bound| bound.snapshot.is_verified())
        {
            self.refresh_projected_inbox(id, store).await?;
        } else if let Some(summary) = store.snapshot().catalog.threads.values().find(|summary| {
            summary.scope_id == id && (self.threads.contains_key(&id) || catalog_pins(summary))
        }) {
            self.bind_thread(summary, store).await?;
        }
        Ok(())
    }

    async fn refresh_inbox(&mut self, id: ScopeId, store: &ReactiveStore) -> Result<()> {
        self.profile.refresh().await?;
        self.refresh_projected_inbox(id, store).await
    }

    async fn refresh_projected_inbox(&mut self, id: ScopeId, store: &ReactiveStore) -> Result<()> {
        if let Some(bound) = self.threads.get_mut(&id) {
            self.profile
                .refresh_proposals(id, &bound.thread, &mut bound.snapshot, store)
                .await?;
        }
        Ok(())
    }

    async fn apply_notice(&mut self, notice: ScopeNotice, store: &ReactiveStore) -> Result<()> {
        let ScopeNotice {
            id,
            subscription,
            update,
        } = notice;
        let (source, projected) = if id == self.profile.catalog_id() {
            (Source::Catalog, &mut self.catalog)
        } else if id == self.profile.secrets_id() {
            (Source::Secrets, &mut self.secrets)
        } else if let Some(bound) = self.threads.get_mut(&id) {
            (Source::Thread(bound.thread.clone()), &mut bound.snapshot)
        } else {
            return Ok(());
        };
        if !projected.accepts(&subscription) {
            return Ok(());
        }
        let result = match update {
            Ok(update) => {
                self.profile
                    .project_scope(id, &source, projected, update, &mut self.watermarks, store)
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            projected.invalidate();
            // A live scope can outlast its membership roster. Renew the
            // reader and rebase from the currently authorized snapshot.
            if let Err(recovery) = self.nudge(id, store).await {
                tracing::debug!(%recovery, "scope watch could not be renewed");
            }
            return Err(error);
        }
        if matches!(source, Source::Catalog) {
            self.reconcile_catalog(store).await?;
        }
        Ok(())
    }
}

fn thread_is_pinned(id: &str, projection: &Projection) -> bool {
    projection.is_visible(id)
        || projection.catalog.threads.get(id).is_some_and(catalog_pins)
        || projection.threads.get(id).is_some_and(|thread| {
            matches!(
                thread.phase,
                AgentPhase::RunningLlm | AgentPhase::RunningTools | AgentPhase::WaitingApproval
            )
        })
}

fn catalog_pins(summary: &ThreadSummary) -> bool {
    matches!(
        summary.status,
        ThreadStatus::Running | ThreadStatus::WaitingApproval
    )
}
