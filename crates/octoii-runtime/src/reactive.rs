//! Persistent scope projections and device-local UI focus.
use crate::{Error, Result};
use octoii_core::index::{SearchIndex, SearchScope};
use octoii_core::{
    agent::{AgentPhase, AgentState, ApprovalRequest, ThreadEvent, WatchRecord},
    catalog::{
        DEVICES, DeviceProfile, MCP, McpConfig, McpTransport, PREFS, Preferences, SECRETS, THREADS,
        ThreadSummary, WORKSPACES, WorkspaceSpec,
    },
    schema::{EVENTS, META, STATE, ThreadMeta, WatchId, decode},
    view::{ArtifactManifest, DurableView},
};
use octoii_tunnel::{Path, PeerId, Via};
use serde::{Deserialize, Serialize};
use siphon_db::{DerivedIndex, GcsParams, KeyDiff, KeyRange, ScopeReader, ScopeSnapshot};
use siphon_store::{
    AuthVerifier, ChunkStore, RefStore, RefWatch, ScopeKeyResolver, SignedRefHead, WatchFilter,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

const VIEWS: &[u8] = b"v/";
const ARTIFACTS: &[u8] = b"a/";

#[derive(Clone, Default)]
pub struct CatalogProjection {
    pub preferences: Preferences,
    pub threads: BTreeMap<String, ThreadSummary>,
    pub devices: BTreeMap<String, DeviceProfile>,
    pub workspaces: BTreeMap<String, WorkspaceSpec>,
    pub peer_paths: BTreeMap<String, PeerPath>,
    pub secret_names: BTreeSet<String>,
    pub mcp_servers: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPath {
    #[serde(with = "WireVia")]
    pub via: Via,
    pub rtt_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Via")]
enum WireVia {
    Direct,
    Ice,
    Relay,
}

impl From<Path> for PeerPath {
    fn from(path: Path) -> Self {
        Self {
            via: path.via,
            rtt_ms: u64::try_from(path.rtt.as_millis()).unwrap_or(u64::MAX),
        }
    }
}

pub(crate) struct PeerPathBindings {
    store: ReactiveStore,
    watches: Mutex<PathWatches>,
    alive: watch::Sender<()>,
}

#[derive(Default)]
struct PathWatches {
    next: u64,
    peers: BTreeMap<String, BTreeMap<u64, Option<PeerPath>>>,
}

impl PeerPathBindings {
    pub(crate) fn new(store: ReactiveStore) -> Self {
        Self {
            store,
            watches: Mutex::default(),
            alive: watch::channel(()).0,
        }
    }

    pub(crate) fn watch(self: &Arc<Self>, peer: PeerId, mut paths: watch::Receiver<Option<Path>>) {
        let peer = hex::encode(peer.as_bytes());
        let id = {
            let mut watches = self.watches.lock().expect("peer path watch lock");
            let id = watches.next;
            watches.next += 1;
            let current = (*paths.borrow_and_update()).map(PeerPath::from);
            let sessions = watches.peers.entry(peer.clone()).or_default();
            sessions.insert(id, current);
            self.store.set_peer_path(&peer, latest_path(sessions));
            id
        };
        let binding = Arc::downgrade(self);
        let mut alive = self.alive.subscribe();
        tokio::spawn(async move {
            loop {
                let update = tokio::select! {
                    _ = alive.changed() => return,
                    update = paths.changed() => update,
                };
                let Some(binding) = binding.upgrade() else {
                    return;
                };
                let mut watches = binding.watches.lock().expect("peer path watch lock");
                let sessions = watches.peers.get_mut(&peer).expect("registered peer watch");
                if update.is_ok() {
                    sessions.insert(id, (*paths.borrow_and_update()).map(PeerPath::from));
                    binding.store.set_peer_path(&peer, latest_path(sessions));
                } else {
                    sessions.remove(&id);
                    binding.store.set_peer_path(&peer, latest_path(sessions));
                    if sessions.is_empty() {
                        watches.peers.remove(&peer);
                    }
                    return;
                }
            }
        });
    }
}

impl Drop for PeerPathBindings {
    fn drop(&mut self) {
        let watches = self.watches.get_mut().expect("peer path watch lock");
        for peer in watches.peers.keys() {
            self.store.set_peer_path(peer, None);
        }
    }
}

fn latest_path(sessions: &BTreeMap<u64, Option<PeerPath>>) -> Option<PeerPath> {
    sessions.values().rev().find_map(|path| *path)
}

/// Persistent append-only text buffer with O(1) clone and O(1) token append.
///
/// Each appended delta links onto the previous tail via a single `Arc`, so
/// streaming thousands of tokens never re-copies accumulated text.
#[derive(Clone, Default)]
pub struct ThreadProjection {
    pub meta: Option<ThreadMeta>,
    pub phase: AgentPhase,
    pub pending_approval: Option<ApprovalRequest>,
    pub active_watches: Arc<BTreeMap<WatchId, WatchRecord>>,
    pub active_window_start: u64,
    pub events: Arc<BTreeMap<u64, Arc<ThreadEvent>>>,
    /// Advances on every durable scope update (never on ephemeral live token deltas).
    /// Advances when the event log changes anywhere other than its append-only tail.
    pub history_revision: u64,
    pub views: Arc<BTreeMap<String, Arc<DurableView>>>,
    pub artifacts: Arc<BTreeMap<String, Arc<ArtifactManifest>>>,
    pub committed_watermark: u64,
    pub committed_generation: Option<u64>,
}

#[derive(Clone, Default)]
pub struct Projection {
    pub catalog: Arc<CatalogProjection>,
    pub threads: BTreeMap<String, Arc<ThreadProjection>>,
    pub foreground: Option<String>,
    pub focused_views: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub enum Source {
    Catalog,
    Thread(String),
}

#[derive(Clone)]
pub struct ReactiveStore {
    catalog_index: Arc<Mutex<SearchIndex>>,
    updates: watch::Sender<Arc<Projection>>,
}

impl Default for ReactiveStore {
    fn default() -> Self {
        let (updates, _) = watch::channel(Arc::default());
        Self {
            catalog_index: Arc::new(Mutex::new(catalog_index())),
            updates,
        }
    }
}

impl ReactiveStore {
    pub fn subscribe(&self) -> watch::Receiver<Arc<Projection>> {
        self.updates.subscribe()
    }

    pub fn snapshot(&self) -> Arc<Projection> {
        Arc::clone(&self.updates.borrow())
    }

    pub(crate) fn set_peer_path(&self, peer: &str, path: Option<PeerPath>) {
        self.updates.send_if_modified(|projection| {
            if projection.catalog.peer_paths.get(peer).copied() == path {
                return false;
            }
            let catalog = Arc::make_mut(&mut Arc::make_mut(projection).catalog);
            match path {
                Some(path) => catalog.peer_paths.insert(peer.into(), path),
                None => catalog.peer_paths.remove(peer),
            };
            true
        });
    }

    fn change(&self, apply: impl FnOnce(&mut Arc<Projection>) -> Result<bool>) -> Result<()> {
        let mut result = Ok(());
        self.updates
            .send_if_modified(|projection| match apply(projection) {
                Ok(changed) => changed,
                Err(error) => {
                    result = Err(error);
                    false
                }
            });
        result
    }

    pub fn focus_thread(&self, thread: Option<String>) -> Result<()> {
        self.change(|projection| {
            if projection.foreground == thread {
                return Ok(false);
            }
            Arc::make_mut(projection).foreground = thread;
            Ok(true)
        })
    }

    pub fn focus_view(&self, thread: String, view: String) -> Result<()> {
        self.change(|projection| {
            if projection.focused_views.get(&thread) == Some(&view) {
                return Ok(false);
            }
            Arc::make_mut(projection).focused_views.insert(thread, view);
            Ok(true)
        })
    }

    /// Call after the facade has cancelled this thread's binding.
    pub(crate) fn remove_thread(&self, thread: &str) -> Result<()> {
        self.change(|projection| {
            let foreground = projection.foreground.as_deref() == Some(thread);
            if !foreground
                && !projection.threads.contains_key(thread)
                && !projection.focused_views.contains_key(thread)
            {
                return Ok(false);
            }
            let projection = Arc::make_mut(projection);
            projection.threads.remove(thread);
            projection.focused_views.remove(thread);
            if foreground {
                projection.foreground = None;
            }
            Ok(true)
        })
    }

    pub fn durable(&self, source: &Source, diffs: &[KeyDiff]) -> Result<()> {
        self.change(|projection| match source {
            Source::Catalog => {
                if !diffs.iter().any(|diff| is_catalog_key(diff.key())) {
                    return Ok(false);
                }

                let mut catalog = Arc::clone(&projection.catalog);
                Arc::make_mut(&mut catalog).apply(diffs)?;
                let mut index = self
                    .catalog_index
                    .lock()
                    .map_err(|_| Error::Extension("catalog index lock poisoned".into()))?;
                for diff in diffs {
                    index.apply(diff);
                }
                Arc::make_mut(projection).catalog = catalog;
                Ok(true)
            }
            Source::Thread(id) => {
                let mut records = thread_records(diffs).peekable();
                if records.peek().is_none() {
                    return Ok(false);
                }

                let mut thread = projection.threads.get(id).cloned().unwrap_or_default();
                Arc::make_mut(&mut thread).apply(records)?;
                Arc::make_mut(projection).threads.insert(id.clone(), thread);
                Ok(true)
            }
        })
    }

    pub fn search(&self, query: &str) -> Result<Vec<ThreadSummary>> {
        let index = self
            .catalog_index
            .lock()
            .map_err(|_| Error::Extension("catalog index lock poisoned".into()))?;
        index
            .search(query)
            .into_iter()
            .filter_map(|key| index.get(key))
            .map(|value| Ok(decode(value)?))
            .collect()
    }

    pub async fn bind_catalog<C, R, A, K>(&self, reader: &ScopeReader<C, R, A, K>) -> Result<()>
    where
        C: ChunkStore,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
    {
        self.prepare_catalog_binding(reader).await?.await
    }

    /// Publish the initial catalog and return the future that owns its subscription.
    pub(crate) async fn prepare_catalog_binding<'a, C, R, A, K>(
        &'a self,
        reader: &'a ScopeReader<C, R, A, K>,
    ) -> Result<impl Future<Output = Result<()>> + 'a>
    where
        C: ChunkStore,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
    {
        let mut binding = ScopeBinding::new(reader).await?;
        let diffs = binding.initial_diffs().await?;
        let mut catalog = CatalogProjection::default();
        catalog.apply(&diffs)?;
        let mut index = catalog_index();
        for diff in &diffs {
            index.apply(diff);
        }
        self.change(|projection| {
            *self
                .catalog_index
                .lock()
                .map_err(|_| Error::Extension("catalog index lock poisoned".into()))? = index;
            catalog.peer_paths = projection.catalog.peer_paths.clone();
            Arc::make_mut(projection).catalog = Arc::new(catalog);
            Ok(true)
        })?;

        Ok(async move {
            while let Some(head) = binding.heads.recv().await {
                self.durable(&Source::Catalog, &binding.diffs_at(head).await?)?;
            }
            Ok(())
        })
    }

    pub async fn bind_thread<C, R, A, K>(
        &self,
        thread: &str,
        reader: &ScopeReader<C, R, A, K>,
    ) -> Result<()>
    where
        C: ChunkStore,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
    {
        self.prepare_thread_binding(thread, reader).await?.await
    }

    /// Publish the initial thread and return the future that watches scope commits.
    pub(crate) async fn prepare_thread_binding<'a, C, R, A, K>(
        &'a self,
        thread: &str,
        reader: &'a ScopeReader<C, R, A, K>,
    ) -> Result<impl Future<Output = Result<()>> + 'a + use<'a, C, R, A, K>>
    where
        C: ChunkStore,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
    {
        let mut binding = ScopeBinding::new(reader).await?;
        let diffs = binding.initial_diffs().await?;
        let mut initial = ThreadProjection::default();
        initial.apply(thread_records(&diffs))?;
        self.change(|projection| {
            Arc::make_mut(projection)
                .threads
                .insert(thread.into(), Arc::new(initial));
            Ok(true)
        })?;

        let source = Source::Thread(thread.to_owned());
        Ok(async move {
            while let Some(head) = binding.heads.recv().await {
                self.durable(&source, &binding.diffs_at(head).await?)?;
            }
            Ok(())
        })
    }
}

fn catalog_index() -> SearchIndex {
    SearchIndex::new(SearchScope::Catalog, GcsParams::basic([0; 16]))
}

fn is_catalog_key(key: &[u8]) -> bool {
    key == PREFS
        || [THREADS, DEVICES, WORKSPACES, SECRETS, MCP]
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

fn split_diff(diff: &KeyDiff) -> (&[u8], Option<&[u8]>) {
    match diff {
        KeyDiff::Put { key, value } => (key, Some(value)),
        KeyDiff::Delete { key } => (key, None),
    }
}

impl CatalogProjection {
    fn apply(&mut self, diffs: &[KeyDiff]) -> Result<()> {
        for diff in diffs {
            let (key, value) = split_diff(diff);
            if key == PREFS {
                self.preferences = value.map(decode).transpose()?.unwrap_or_default();
            } else if let Some(id) = key.strip_prefix(THREADS) {
                change_record(&mut self.threads, id, value)?;
            } else if let Some(id) = key.strip_prefix(DEVICES) {
                change_record(&mut self.devices, id, value)?;
            } else if let Some(id) = key.strip_prefix(WORKSPACES) {
                change_record(&mut self.workspaces, id, value)?;
            } else if let Some(name) = key.strip_prefix(SECRETS) {
                let name = str::from_utf8(name)
                    .map_err(|_| Error::InvalidService("secret name is not UTF-8"))?;
                if value.is_some() {
                    self.secret_names.insert(name.into());
                } else {
                    self.secret_names.remove(name);
                }
            } else if let Some(name) = key.strip_prefix(MCP) {
                let name = str::from_utf8(name)
                    .map_err(|_| Error::InvalidService("MCP name is not UTF-8"))?;
                if let Some(value) = value {
                    let config: McpConfig = decode(value)?;
                    let transport = match config.transport {
                        McpTransport::Stdio { program, .. } => program,
                        McpTransport::Http { endpoint, .. } => endpoint,
                    };
                    self.mcp_servers.insert(name.into(), transport);
                } else {
                    self.mcp_servers.remove(name);
                }
            }
        }
        Ok(())
    }
}

fn change_record<T: serde::de::DeserializeOwned>(
    map: &mut BTreeMap<String, T>,
    id: &[u8],
    value: Option<&[u8]>,
) -> Result<()> {
    let id = str::from_utf8(id).map_err(|_| Error::InvalidService("catalog key is not UTF-8"))?;
    if let Some(value) = value {
        map.insert(id.into(), decode(value)?);
    } else {
        map.remove(id);
    }
    Ok(())
}

enum ThreadKey<'a> {
    Meta,
    State,
    Event(u64),
    View(&'a [u8]),
    Artifact(&'a [u8]),
}

fn thread_records(diffs: &[KeyDiff]) -> impl Iterator<Item = (ThreadKey<'_>, Option<&[u8]>)> {
    diffs.iter().filter_map(|diff| {
        let (key, value) = split_diff(diff);
        let key = match key {
            META => ThreadKey::Meta,
            STATE => ThreadKey::State,
            _ if key.starts_with(VIEWS) => ThreadKey::View(&key[VIEWS.len()..]),
            _ if key.starts_with(ARTIFACTS) => ThreadKey::Artifact(&key[ARTIFACTS.len()..]),
            _ => ThreadKey::Event(u64::from_be_bytes(
                key.strip_prefix(EVENTS)?.try_into().ok()?,
            )),
        };
        Some((key, value))
    })
}

impl ThreadProjection {
    fn apply<'a>(
        &mut self,
        records: impl Iterator<Item = (ThreadKey<'a>, Option<&'a [u8]>)>,
    ) -> Result<()> {
        for (key, value) in records {
            match key {
                ThreadKey::Meta => self.meta = value.map(decode).transpose()?,
                ThreadKey::State => {
                    let state: AgentState = value.map(decode).transpose()?.unwrap_or_default();
                    self.phase = state.phase;
                    self.pending_approval = state.pending_approval;
                    self.active_watches = Arc::new(state.active_watches);
                    self.active_window_start = state.active_window_start;
                    self.committed_watermark = self.committed_watermark.max(state.live_watermark);
                }
                ThreadKey::Event(seq) => {
                    if let Some(value) = value {
                        let event: ThreadEvent = decode(value)?;
                        if let Some((generation, watermark)) = event.live_commit(seq) {
                            self.committed_generation = self.committed_generation.max(generation);
                            self.committed_watermark = self.committed_watermark.max(watermark);
                        }
                        if self
                            .events
                            .last_key_value()
                            .is_some_and(|(&last, _)| seq <= last)
                        {
                            self.history_revision += 1;
                        }
                        Arc::make_mut(&mut self.events).insert(seq, Arc::new(event));
                    } else if Arc::make_mut(&mut self.events).remove(&seq).is_some() {
                        self.history_revision += 1;
                    }
                }
                ThreadKey::View(id) => {
                    let id = str::from_utf8(id)
                        .map_err(|_| Error::InvalidService("view key is not UTF-8"))?;
                    if let Some(value) = value {
                        Arc::make_mut(&mut self.views).insert(id.into(), Arc::new(decode(value)?));
                    } else {
                        Arc::make_mut(&mut self.views).remove(id);
                    }
                }
                ThreadKey::Artifact(id) => {
                    let id = str::from_utf8(id)
                        .map_err(|_| Error::InvalidService("artifact key is not UTF-8"))?;
                    if let Some(value) = value {
                        Arc::make_mut(&mut self.artifacts)
                            .insert(id.into(), Arc::new(decode(value)?));
                    } else {
                        Arc::make_mut(&mut self.artifacts).remove(id);
                    }
                }
            }
        }
        Ok(())
    }
}

struct ScopeBinding<'a, C, R, A, K> {
    reader: &'a ScopeReader<C, R, A, K>,
    snapshot: ScopeSnapshot,
    heads: RefWatch,
}

pub(crate) async fn initial_diffs<C, R, A, K>(
    reader: &ScopeReader<C, R, A, K>,
    snapshot: &ScopeSnapshot,
) -> Result<Vec<KeyDiff>>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
{
    Ok(reader
        .range(snapshot, KeyRange::default())
        .await?
        .into_iter()
        .map(|(key, value)| KeyDiff::Put { key, value })
        .collect())
}

impl<'a, C, R, A, K> ScopeBinding<'a, C, R, A, K>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
{
    async fn new(reader: &'a ScopeReader<C, R, A, K>) -> Result<Self> {
        let heads = reader.refs().watch_refs(WatchFilter::Scope(reader.id()));
        let snapshot = reader.snapshot().await?;
        Ok(Self {
            reader,
            snapshot,
            heads,
        })
    }

    async fn initial_diffs(&self) -> Result<Vec<KeyDiff>> {
        initial_diffs(self.reader, &self.snapshot).await
    }

    async fn diffs_at(&mut self, head: SignedRefHead) -> Result<Vec<KeyDiff>> {
        if self
            .snapshot
            .head()
            .is_some_and(|previous| (head.epoch, head.seq) <= (previous.epoch, previous.seq))
        {
            return Ok(Vec::new());
        }
        let next = self.reader.snapshot_at(Some(head)).await?;
        let diffs = self.reader.diff(&self.snapshot, &next).await?;
        self.snapshot = next;
        Ok(diffs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use octoii_core::{
        agent::{ApprovalKind, WatchTrigger},
        llm::LlmResponse,
        permissions::Mode,
        schema::{Audience, encode, event_key, view_key},
        view::{ViewPayload, ViewTarget},
    };
    use std::time::Duration;

    fn put(key: impl Into<Bytes>, record: &impl serde::Serialize) -> KeyDiff {
        KeyDiff::Put {
            key: key.into(),
            value: encode(record).unwrap(),
        }
    }

    #[test]
    fn history_revision_tracks_backfills_and_deletions() {
        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        let event = |seq| put(event_key(seq), &ThreadEvent::ThreadSignal(seq.into()));
        store.durable(&source, &[event(2), event(3)]).unwrap();
        assert_eq!(store.snapshot().threads["thread"].history_revision, 0);
        store.durable(&source, &[event(1), event(4)]).unwrap();
        assert_eq!(store.snapshot().threads["thread"].history_revision, 1);
        store
            .durable(&source, &[KeyDiff::Delete { key: event_key(2) }, event(5)])
            .unwrap();
        assert_eq!(store.snapshot().threads["thread"].history_revision, 2);
    }

    #[tokio::test]
    async fn peer_path_changes_share_threads_and_prefer_the_latest_live_session() {
        let store = ReactiveStore::default();
        store
            .durable(
                &Source::Thread("thread".into()),
                &[put(STATE, &AgentState::default())],
            )
            .unwrap();
        let bindings = Arc::new(PeerPathBindings::new(store.clone()));
        let peer = octoii_tunnel::Keypair::generate().peer_id();
        let key = hex::encode(peer.as_bytes());
        let path = |via, ms| Path {
            via,
            rtt: Duration::from_millis(ms),
        };
        let (original, paths) = watch::channel(Some(path(Via::Relay, 25)));
        bindings.watch(peer, paths);
        let mut updates = store.subscribe();
        let initial = store.snapshot();
        assert_eq!(
            initial.catalog.peer_paths[&key],
            PeerPath {
                via: Via::Relay,
                rtt_ms: 25
            }
        );

        original.send_replace(Some(path(Via::Ice, 8)));
        tokio::time::timeout(Duration::from_secs(2), updates.changed())
            .await
            .unwrap()
            .unwrap();
        let updated = store.snapshot();
        assert_eq!(
            updated.catalog.peer_paths[&key],
            PeerPath {
                via: Via::Ice,
                rtt_ms: 8
            }
        );
        assert!(!Arc::ptr_eq(&initial.catalog, &updated.catalog));
        assert!(Arc::ptr_eq(
            &initial.threads["thread"],
            &updated.threads["thread"]
        ));

        let (replacement, paths) = watch::channel(Some(path(Via::Direct, 3)));
        bindings.watch(peer, paths);
        let current = updates.borrow_and_update().clone();
        original.send_replace(Some(path(Via::Relay, 50)));
        drop(original);
        tokio::task::yield_now().await;
        assert!(Arc::ptr_eq(&current, &store.snapshot()));
        assert_eq!(
            current.catalog.peer_paths[&key],
            PeerPath {
                via: Via::Direct,
                rtt_ms: 3
            }
        );

        drop(replacement);
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            updates.wait_for(|projection| projection.catalog.peer_paths.is_empty()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(store.snapshot().catalog.peer_paths.is_empty());
    }

    #[test]
    fn thread_diffs_project_durable_state_and_share_unchanged_records() {
        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        let meta = ThreadMeta {
            thread_id: "thread".into(),
            title: "Build plan".into(),
            model: "model".into(),
            mode: Mode::Default,
            workspace_id: Some("workspace".into()),
            parent_thread_id: None,
            audience: Audience::Root,
            system_prompt_hash: [1; 32],
            created_hlc: Default::default(),
        };
        let mut state = AgentState::default();
        state.phase = AgentPhase::WaitingApproval;
        state.active_window_start = 7;
        state.active_watches.insert(
            "timer".into(),
            WatchRecord {
                id: "timer".into(),
                trigger: WatchTrigger::Timer { at: 100 },
                reason: "Check status".into(),
            },
        );
        state.pending_approval = Some(ApprovalRequest {
            id: "ask-1".into(),
            review_reason: None,
            kind: ApprovalKind::Question {
                call_id: "call-1".into(),
                tool_name: "question".into(),
                prompt: "Continue?".into(),
            },
        });
        let event = ThreadEvent::AssistantTurn(LlmResponse {
            text: "Committed".into(),
            generation: Some(8),
            live_watermark: Some(15),
            ..Default::default()
        });
        let view = DurableView {
            id: "view".into(),
            title: "Plan".into(),
            revision: 1,
            open: true,
            content: ViewPayload::Target(ViewTarget::File {
                path: "plan.md".into(),
                start_line: None,
                end_line: None,
            }),
        };
        store
            .durable(
                &source,
                &[
                    put(META, &meta),
                    put(STATE, &state),
                    put(event_key(9), &event),
                    put(view_key("view"), &view),
                ],
            )
            .unwrap();

        let initial = store.snapshot();
        let thread = &initial.threads["thread"];
        assert_eq!(thread.meta.as_ref(), Some(&meta));
        assert_eq!(thread.phase, AgentPhase::WaitingApproval);
        assert_eq!(thread.pending_approval.as_ref().unwrap().id, "ask-1");
        assert_eq!(thread.active_watches["timer"].reason, "Check status");
        assert_eq!(thread.active_window_start, 7);
        assert_eq!(thread.committed_generation, Some(8));
        assert_eq!(thread.committed_watermark, 15);
        assert!(
            matches!(thread.events[&9].as_ref(), ThreadEvent::AssistantTurn(reply) if reply.text == "Committed")
        );
        assert_eq!(thread.views["view"].as_ref(), &view);

        state.phase = AgentPhase::RunningTools;
        state.active_window_start = 9;
        state.pending_approval = None;
        state.active_watches.clear();
        store.durable(&source, &[put(STATE, &state)]).unwrap();

        let updated = store.snapshot();
        let active = &updated.threads["thread"];
        assert_eq!(active.phase, AgentPhase::RunningTools);
        assert_eq!(active.active_window_start, 9);
        assert!(active.pending_approval.is_none());
        assert!(active.active_watches.is_empty());
        assert_eq!(active.meta.as_ref(), Some(&meta));
        assert!(Arc::ptr_eq(&thread.events[&9], &active.events[&9]));
        assert!(Arc::ptr_eq(&thread.views["view"], &active.views["view"]));

        let error = store.durable(
            &source,
            &[
                KeyDiff::Delete { key: META.into() },
                KeyDiff::Put {
                    key: STATE.into(),
                    value: Bytes::from_static(b"invalid JSON"),
                },
            ],
        );
        assert!(error.is_err());
        assert!(Arc::ptr_eq(&updated, &store.snapshot()));

        store
            .durable(
                &source,
                &[
                    KeyDiff::Delete { key: META.into() },
                    KeyDiff::Delete { key: STATE.into() },
                    KeyDiff::Delete { key: event_key(9) },
                    KeyDiff::Delete {
                        key: view_key("view"),
                    },
                ],
            )
            .unwrap();
        let cleared = store.snapshot();
        let thread = &cleared.threads["thread"];
        assert!(thread.meta.is_none());
        assert_eq!(thread.phase, AgentPhase::Idle);
        assert_eq!(thread.active_window_start, 0);
        assert!(thread.events.is_empty());
        assert!(thread.views.is_empty());
    }

    #[tokio::test]
    async fn prepared_binding_projects_initial_data_and_consumes_queued_changes() {
        use crate::{LocalProfile, NewThread};
        use siphon_store::Durability;

        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let summary = profile
            .create_thread(NewThread {
                title: "Initial".into(),
                model: "test".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let scope = profile.scope(summary.scope_id).unwrap();
        let store = ReactiveStore::default();
        let mut updates = store.subscribe();
        {
            let binding = store
                .prepare_thread_binding(&summary.id, scope.reader())
                .await
                .unwrap();
            let mut metadata = store.snapshot().threads[&summary.id].meta.clone().unwrap();
            assert_eq!(metadata.title, "Initial");
            metadata.title = "Updated".into();
            let mut tx = scope.begin().await.unwrap();
            let at = profile.commit_time(tx.snapshot()).unwrap();
            tx.put(META, encode(&metadata).unwrap());
            scope.commit(tx, at, Durability::FullSync).await.unwrap();

            let observe = async {
                loop {
                    let snapshot = updates.borrow_and_update().clone();
                    let thread = &snapshot.threads[&summary.id];
                    if thread.meta.as_ref() == Some(&metadata) {
                        break;
                    }
                    updates.changed().await.unwrap();
                }
            };
            tokio::select! {
                result = binding => panic!("binding ended before projection converged: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(5), observe) => result.unwrap(),
            }
        }
        store.focus_thread(Some(summary.id.clone())).unwrap();
        store.focus_view(summary.id.clone(), "view".into()).unwrap();
        store.remove_thread(&summary.id).unwrap();
        let removed = store.snapshot();
        assert!(!removed.threads.contains_key(&summary.id));
        assert!(!removed.focused_views.contains_key(&summary.id));
        assert!(removed.foreground.is_none());
    }

    #[test]
    fn durable_diffs_preserve_device_local_focus() {
        let mac = ReactiveStore::default();
        let phone = ReactiveStore::default();
        mac.focus_thread(Some("a".into())).unwrap();
        mac.focus_view("a".into(), "local".into()).unwrap();
        phone.focus_thread(Some("b".into())).unwrap();
        let event = ThreadEvent::AssistantTurn(LlmResponse {
            text: "committed".into(),
            ..Default::default()
        });
        let diffs = vec![KeyDiff::Put {
            key: event_key(1),
            value: encode(&event).unwrap(),
        }];
        mac.durable(&Source::Thread("b".into()), &diffs).unwrap();
        phone.durable(&Source::Thread("b".into()), &diffs).unwrap();
        let state = mac.snapshot();
        assert_eq!(state.foreground.as_deref(), Some("a"));
        assert_eq!(state.focused_views["a"], "local");
        assert_eq!(state.threads["b"].events.len(), 1);
        assert_eq!(phone.snapshot().foreground.as_deref(), Some("b"));
    }
    #[test]
    fn catalog_search_tracks_diffs() {
        use octoii_core::catalog::{ThreadStatus, ThreadSummary, thread_key};
        use siphon_store::{HlcTimestamp, ScopeId};
        let store = ReactiveStore::default();
        let summary = ThreadSummary {
            id: "t".into(),
            scope_id: ScopeId([1; 16]),
            title: "Searchable result".into(),
            pinned: false,
            archived: false,
            status: ThreadStatus::Idle,
            workspace_id: None,
            parent_thread_id: None,
            active_watch_count: 0,
            active_view_id: None,
            updated_hlc: HlcTimestamp {
                physical_ms: 1,
                logical: 0,
                node_id: 0,
            },
        };
        store
            .durable(
                &Source::Catalog,
                &[KeyDiff::Put {
                    key: thread_key("t"),
                    value: encode(&summary).unwrap(),
                }],
            )
            .unwrap();
        assert_eq!(store.search("searchable").unwrap().len(), 1);
        store
            .durable(
                &Source::Catalog,
                &[KeyDiff::Delete {
                    key: thread_key("t"),
                }],
            )
            .unwrap();
        assert!(store.search("searchable").unwrap().is_empty());
    }
    #[test]
    fn live_tokens_never_notify_durable_readers() {
        use octoii_core::stream::{LiveEvent, LiveEventBus};
        use std::num::NonZeroUsize;

        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        store
            .durable(&source, &[put(STATE, &AgentState::default())])
            .unwrap();
        let before = store.snapshot();
        let updates = store.subscribe();
        let live = LiveEventBus::new(NonZeroUsize::MIN).for_generation(2);
        for _ in 0..1000 {
            live.publish(LiveEvent::TokenDelta("λ".into()));
        }
        let subscription = live.subscribe_with_snapshot();
        assert_eq!(subscription.snapshot.text, "λ".repeat(1000));
        assert!(!updates.has_changed().unwrap());
        assert!(Arc::ptr_eq(&before, &store.snapshot()));

        let reply = ThreadEvent::AssistantTurn(LlmResponse {
            text: subscription.snapshot.text,
            generation: Some(2),
            live_watermark: Some(subscription.snapshot.sequence),
            ..LlmResponse::default()
        });
        store
            .durable(&source, &[put(event_key(3), &reply)])
            .unwrap();
        assert!(updates.has_changed().unwrap());
        let snapshot = store.snapshot();
        assert_eq!(snapshot.threads["thread"].committed_generation, Some(2));
        assert_eq!(snapshot.threads["thread"].committed_watermark, 1000);
    }
}
