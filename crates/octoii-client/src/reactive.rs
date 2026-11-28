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
use serde::{Deserialize, Serialize};
use siphon_db::{DerivedIndex, GcsParams, KeyDiff};
use std::{
    collections::{BTreeMap, BTreeSet},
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
pub enum PeerRoute {
    Direct,
    Ice,
    Relay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPath {
    pub via: PeerRoute,
    pub rtt_ms: u64,
}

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

    pub fn set_peer_path(&self, peer: &str, path: Option<PeerPath>) {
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
            Arc::make_mut(projection).forget_thread(thread);
            Ok(true)
        })
    }

    pub fn durable(&self, source: &Source, diffs: &[KeyDiff]) -> Result<()> {
        self.change(|projection| match source {
            Source::Catalog => {
                if !diffs.iter().any(|diff| is_catalog_key(diff.key())) {
                    return Ok(false);
                }

                let previous = Arc::clone(&projection.catalog);
                let mut catalog = Arc::clone(&previous);
                Arc::make_mut(&mut catalog).apply(diffs)?;
                let mut index = self
                    .catalog_index
                    .lock()
                    .map_err(|_| Error::Projection("catalog index lock poisoned"))?;
                for diff in diffs {
                    index.apply(diff);
                }
                let projection = Arc::make_mut(projection);
                for diff in diffs {
                    if let Some(id) = diff
                        .key()
                        .strip_prefix(THREADS)
                        .and_then(|key| str::from_utf8(key).ok())
                        && let Some(thread) = previous.threads.get(id)
                        && catalog.threads.get(id).map(|current| current.scope_id)
                            != Some(thread.scope_id)
                    {
                        projection.forget_thread(id);
                    }
                }
                projection.catalog = catalog;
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
            .map_err(|_| Error::Projection("catalog index lock poisoned"))?;
        index
            .search(query)
            .into_iter()
            .filter_map(|key| index.get(key))
            .map(|value| Ok(decode(value)?))
            .collect()
    }
}

impl Projection {
    fn forget_thread(&mut self, thread: &str) {
        self.threads.remove(thread);
        self.focused_views.remove(thread);
        if self.foreground.as_deref() == Some(thread) {
            self.foreground = None;
        }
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
