//! One read-side session for both runtime transports.

use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::Arc,
};

use futures_util::StreamExt;
use octoii_core::{
    agent::InboxItem,
    catalog::{ThreadSummary, WorkspaceSpec},
};
use siphon_store::{DeviceId, ScopeId};
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    task::JoinSet,
};

use crate::{
    Backend, BackendConnection, Error, ReadProfile, Result, RuntimeEvent, RuntimeOp, RuntimeReply,
    TurnOutcome,
    ipc::{DaemonStatus, TurnReceipt},
    reactive::{CatalogProjection, ReactiveStore, Source},
    reader::ProjectedScope,
};

type Work = Box<dyn FnOnce(Rc<Connection>) -> Pin<Box<dyn Future<Output = ()>>> + Send>;

pub(crate) enum Job {
    Run(Work),
    Shutdown,
}

pub(crate) struct Connection {
    pub(crate) backend: Rc<dyn Backend>,
    pub(crate) status: Option<DaemonStatus>,
    pub(crate) store: ReactiveStore,
    state: Mutex<ReadState>,
    binding: Mutex<()>,
}

struct ReadState {
    profile: Rc<ReadProfile>,
    catalog: ProjectedScope,
    threads: BTreeMap<ScopeId, BoundThread>,
}

struct BoundThread {
    thread: String,
    snapshot: ProjectedScope,
}

pub(crate) async fn serve(
    directory: PathBuf,
    connected: Result<BackendConnection>,
    store: ReactiveStore,
    mut jobs: mpsc::Receiver<Job>,
    ready: oneshot::Sender<Result<DeviceId>>,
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
    let state = match ReadState::open(&directory, device, &store, cache).await {
        Ok(state) => state,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let connection = Rc::new(Connection {
        backend,
        status,
        store,
        state: Mutex::new(state),
        binding: Mutex::default(),
    });
    if ready.send(Ok(device)).is_err() {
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
            catalog: ProjectedScope::default(),
            threads: BTreeMap::new(),
        };
        state.update_catalog(store).await?;
        Ok(state)
    }
}

impl Connection {
    pub(crate) async fn thread_reply(&self, op: RuntimeOp) -> Result<ThreadSummary> {
        let id = thread_id(self.backend.execute(op).await?)?;
        self.state.lock().await.update_catalog(&self.store).await?;
        self.store
            .snapshot()
            .catalog
            .threads
            .get(&id)
            .cloned()
            .ok_or(Error::UnknownThread(id))
    }

    pub(crate) async fn open_thread(&self, thread: &str) -> Result<ThreadSummary> {
        if let Some(summary) = self.bound_summary(thread).await {
            return Ok(summary);
        }
        // Serialize first opens while allowing the watcher to apply commits.
        let _binding = self.binding.lock().await;
        if let Some(summary) = self.bound_summary(thread).await {
            return Ok(summary);
        }
        let response = self
            .backend
            .execute(RuntimeOp::OpenThread(thread.into()))
            .await?;
        if thread_id(response)? != thread {
            return Err(Error::DaemonProtocol("unexpected thread id"));
        }
        let mut state = self.state.lock().await;
        state.update_catalog(&self.store).await?;
        state.bind_thread(thread, &self.store).await
    }

    async fn bound_summary(&self, thread: &str) -> Option<ThreadSummary> {
        self.state
            .lock()
            .await
            .bound_summary(thread, &self.store.snapshot().catalog)
            .cloned()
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
        match self.backend.execute(op).await? {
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
            .update_thread(scope, &self.store)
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
                if id == state.profile.catalog_id() {
                    state.update_catalog(&self.store).await
                } else {
                    state.update_thread(id, &self.store).await
                }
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
}

fn thread_id(response: RuntimeReply) -> Result<String> {
    match response {
        RuntimeReply::Thread(id) => Ok(id),
        _ => Err(Error::DaemonProtocol("expected thread id")),
    }
}
impl ReadState {
    fn bound_summary<'a>(
        &self,
        thread: &str,
        catalog: &'a CatalogProjection,
    ) -> Option<&'a ThreadSummary> {
        if !self.catalog.is_verified() {
            return None;
        }
        let summary = catalog.threads.get(thread)?;
        let bound = self.threads.get(&summary.scope_id)?;
        (bound.thread == thread && bound.snapshot.is_verified()).then_some(summary)
    }

    async fn bind_thread(&mut self, thread: &str, store: &ReactiveStore) -> Result<ThreadSummary> {
        let summary = store
            .snapshot()
            .catalog
            .threads
            .get(thread)
            .cloned()
            .ok_or_else(|| Error::UnknownThread(thread.into()))?;
        let id = summary.scope_id;
        let mut initial = ProjectedScope::default();
        let snapshot = match self.threads.get_mut(&id) {
            Some(bound) if bound.thread == thread => &mut bound.snapshot,
            Some(_) => return Err(Error::DaemonProtocol("thread scope is already bound")),
            None => &mut initial,
        };
        self.profile
            .project_scope(id, &Source::Thread(thread.into()), snapshot, store)
            .await?;
        self.threads.entry(id).or_insert_with(|| BoundThread {
            thread: thread.into(),
            snapshot: initial,
        });
        Ok(summary)
    }

    async fn update_catalog(&mut self, store: &ReactiveStore) -> Result<()> {
        self.catalog.invalidate();
        self.profile.refresh().await?;
        let paired = self.profile.paired_device_ids()?;
        self.profile
            .project_scope(
                self.profile.catalog_id(),
                &Source::Catalog,
                &mut self.catalog,
                store,
            )
            .await?;
        store.set_paired_devices(paired);
        let projection = store.snapshot();
        self.threads.retain(|id, bound| {
            projection
                .catalog
                .threads
                .get(&bound.thread)
                .is_some_and(|summary| summary.scope_id == *id)
        });
        Ok(())
    }

    async fn update_thread(&mut self, id: ScopeId, store: &ReactiveStore) -> Result<()> {
        let Some(bound) = self.threads.get_mut(&id) else {
            return Ok(());
        };
        bound.snapshot.invalidate();
        self.profile.refresh().await?;
        self.profile
            .project_scope(
                id,
                &Source::Thread(bound.thread.clone()),
                &mut bound.snapshot,
                store,
            )
            .await
    }
}
