//! Persistent scope projections and device-local UI focus.
use crate::{Error, Result};
use bytes::Bytes;
use octoii_core::index::{SearchIndex, SearchScope};
use octoii_core::{
    advisory::{ADVISORIES, Advisory},
    agent::{
        AgentPhase, AgentState, ApprovalRequest, INBOX_TOPIC, InboxItem, QueuedMessage,
        QueuedMessageAction, ThreadEvent, UserMessage, WatchRecord,
    },
    catalog::{
        DEVICES, DeviceProfile, HARNESS_INSTANCES, HarnessInstanceDescriptor, MCP, McpConfig,
        PREFS, Preferences, THREADS, ThreadSummary, WORKSPACES, WorkspaceSpec, mcp_key, thread_key,
        workspace_key,
    },
    driver::ProviderHandleChain,
    handoff::Handoff,
    schema::{
        EVENTS, HANDOFF, INBOX, META, PROVIDER_HANDLE_CHAIN, STATE, ThreadMeta, WatchId,
        artifact_key, decode, view_key,
    },
    secrets::{SECRETS, secret_key},
    stream::AssistantItemId,
    view::{ArtifactManifest, DurableView},
};
use serde::{Deserialize, Serialize};
use siphon_db::{DerivedIndex, GcsParams, KeyDiff};
use siphon_durable::RoutedSignal;
use siphon_store::DeviceId;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

pub(crate) const VIEWS: &[u8] = b"v/";
pub(crate) const ARTIFACTS: &[u8] = b"a/";
const RETAINED_HISTORY_TURNS: usize = 120;
const RETAINED_HISTORY_EVENTS: usize = 768;

#[derive(Clone, Default)]
pub struct CatalogProjection {
    pub preferences: Preferences,
    pub threads: BTreeMap<String, ThreadSummary>,
    pub devices: BTreeMap<String, DeviceProfile>,
    /// Devices currently authorized by the catalog's Siphon roster.
    pub paired_devices: BTreeSet<DeviceId>,
    pub workspaces: BTreeMap<String, WorkspaceSpec>,
    pub harness_instances: BTreeMap<String, HarnessInstanceDescriptor>,
    pub advisories: BTreeMap<String, Advisory>,
    pub peer_paths: BTreeMap<String, PeerPath>,
    pub secret_names: BTreeSet<String>,
    pub mcp_servers: BTreeMap<String, McpConfig>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerRoute {
    Direct,
    Ice,
    Relay,
    Custom(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPath {
    pub via: PeerRoute,
    pub rtt_ms: u64,
}

#[derive(Clone, Default)]
pub struct ThreadProjection {
    pub meta: Option<ThreadMeta>,
    pub handoff: Option<Arc<Handoff>>,
    pub provider_handles: Option<Arc<ProviderHandleChain>>,
    pub advisories: Arc<BTreeMap<String, Advisory>>,
    pub phase: AgentPhase,
    pub pending_approval: Option<ApprovalRequest>,
    pub queued_approvals: Arc<Vec<ApprovalRequest>>,
    pub queued_messages: Arc<Vec<QueuedMessage>>,
    /// User envelopes still in the canonical inbox or this device's detached proposal.
    pub pending_inbox_messages: Arc<Vec<PendingInboxMessage>>,
    pub active_watches: Arc<BTreeMap<WatchId, WatchRecord>>,
    pub active_window_start: u64,
    pub events: Arc<BTreeMap<u64, Arc<ThreadEvent>>>,
    /// Exclusive cursor for older history. None means the start of history is loaded.
    pub history_before: Option<u64>,
    /// Advances when loaded events change anywhere other than their append-only tail.
    pub history_revision: u64,
    pub views: Arc<BTreeMap<String, Arc<DurableView>>>,
    pub artifacts: Arc<BTreeMap<String, Arc<ArtifactManifest>>>,
    pub committed_watermark: u64,
    pub committed_generation: Option<u64>,
    active_turn_id: Option<u64>,
    completed_turn: Option<u64>,
    message_inputs: Arc<MessageInputProjection>,
}

pub(crate) struct HistoryPage {
    pub(crate) before: Option<u64>,
    pub(crate) events: BTreeMap<u64, Arc<ThreadEvent>>,
}

#[derive(Clone, Default)]
struct MessageInputProjection {
    queued: VecDeque<QueuedMessage>,
    inbox: BTreeMap<Bytes, MessageInput>,
    proposals: BTreeMap<Bytes, MessageInput>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingInboxMessage {
    pub key: Bytes,
    pub message: UserMessage,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MessageInput {
    Waiting(UserMessage),
    Queued(QueuedMessageAction),
}

impl MessageInput {
    fn from_inbox(item: InboxItem) -> Option<Self> {
        match item {
            InboxItem::SubmitMessage(message) | InboxItem::Steer(message) => {
                Some(Self::Waiting(message))
            }
            InboxItem::QueuedMessage(action) => Some(Self::Queued(action)),
            _ => None,
        }
    }

    pub(crate) fn from_detached_signal(signal: RoutedSignal) -> Result<Option<(Bytes, Self)>> {
        if signal.topic.as_ref() != INBOX_TOPIC {
            return Ok(None);
        }
        Ok(Self::from_inbox(decode(&signal.payload)?)
            .map(|input| (Bytes::copy_from_slice(&signal.id.0), input)))
    }
}

impl MessageInputProjection {
    fn messages(&self) -> (Vec<QueuedMessage>, Vec<PendingInboxMessage>) {
        let mut queued = self.queued.clone();
        let mut pending = Vec::new();
        // Pending local actions overlay the canonical inbox in native signal order.
        for (key, action) in self.inbox.iter().chain(&self.proposals) {
            match action {
                MessageInput::Waiting(message) => pending.push(PendingInboxMessage {
                    key: key.clone(),
                    message: message.clone(),
                }),
                MessageInput::Queued(action) => {
                    action.clone().apply(&mut queued);
                }
            }
        }
        (queued.into(), pending)
    }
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
    Secrets,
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

    pub(crate) fn set_paired_devices(&self, paired: BTreeSet<DeviceId>) {
        self.updates.send_if_modified(|projection| {
            if projection.catalog.paired_devices == paired {
                return false;
            }
            Arc::make_mut(&mut Arc::make_mut(projection).catalog).paired_devices = paired;
            true
        });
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
            let previous = std::mem::replace(&mut Arc::make_mut(projection).foreground, thread);
            if let Some(previous) = previous {
                Self::trim_projected_history(projection, &previous);
            }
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

    pub(crate) fn evict_threads(&self, ids: &[String]) {
        self.updates.send_if_modified(|projection| {
            let threads = &mut Arc::make_mut(projection).threads;
            let old_len = threads.len();
            for id in ids {
                threads.remove(id);
            }
            threads.len() != old_len
        });
    }

    pub fn durable(&self, source: &Source, diffs: &[KeyDiff]) -> Result<()> {
        self.project_durable(source, diffs, None, None)
    }

    pub(crate) fn reset_durable(
        &self,
        source: &Source,
        rows: BTreeMap<Bytes, Bytes>,
        proposals: Option<BTreeMap<Bytes, MessageInput>>,
        history: Option<HistoryPage>,
    ) -> Result<()> {
        let projection = self.snapshot();
        let known_keys = match source {
            Source::Catalog => projection.catalog.record_keys(),
            Source::Secrets => projection
                .catalog
                .secret_names
                .iter()
                .map(|name| secret_key(name))
                .collect(),
            Source::Thread(id) => projection
                .threads
                .get(id)
                .map_or_else(Vec::new, |thread| thread.record_keys()),
        };
        let mut diffs: Vec<_> = known_keys
            .into_iter()
            .filter(|key| !rows.contains_key(key))
            .map(|key| KeyDiff::Delete { key })
            .collect();
        diffs.extend(
            rows.into_iter()
                .map(|(key, value)| KeyDiff::Put { key, value }),
        );
        self.project_durable(source, &diffs, proposals, history)
    }

    pub(crate) fn project_durable(
        &self,
        source: &Source,
        diffs: &[KeyDiff],
        proposals: Option<BTreeMap<Bytes, MessageInput>>,
        history: Option<HistoryPage>,
    ) -> Result<()> {
        self.change(|projection| match source {
            Source::Catalog => {
                if !diffs.iter().any(|diff| catalog_key(diff.key())) {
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
            Source::Secrets => {
                let mut names = projection.catalog.secret_names.clone();
                for diff in diffs {
                    let (key, value) = split_diff(diff);
                    let Some(name) = key.strip_prefix(SECRETS) else {
                        continue;
                    };
                    let name = str::from_utf8(name)
                        .map_err(|_| Error::InvalidService("secret name is not UTF-8"))?;
                    if value.is_some() {
                        names.insert(name.into());
                    } else {
                        names.remove(name);
                    }
                }
                if names == projection.catalog.secret_names {
                    return Ok(false);
                }
                Arc::make_mut(&mut Arc::make_mut(projection).catalog).secret_names = names;
                Ok(true)
            }
            Source::Thread(id) => {
                let current = projection.threads.get(id);
                let history_before = match &history {
                    Some(page) => page.before,
                    None => current.and_then(|thread| thread.history_before),
                };
                let mut records = thread_records(diffs)
                    .filter(|(key, _)| match key {
                        ThreadKey::Event(seq) => history_before.is_none_or(|before| *seq >= before),
                        _ => true,
                    })
                    .peekable();
                if history.is_none()
                    && records.peek().is_none()
                    && proposals.as_ref().is_none_or(|proposed| {
                        current.map_or(proposed.is_empty(), |thread| {
                            thread.message_inputs.proposals == *proposed
                        })
                    })
                {
                    return Ok(false);
                }

                let mut thread = current.cloned().unwrap_or_default();
                let active = Arc::make_mut(&mut thread);
                if let Some(page) = history {
                    active.replace_history(page);
                }
                active.apply(records, proposals)?;
                Arc::make_mut(projection).threads.insert(id.clone(), thread);
                Ok(true)
            }
        })
    }

    pub(crate) fn prepend_history(&self, id: &str, before: u64, page: HistoryPage) {
        self.updates.send_if_modified(|projection| {
            if projection
                .threads
                .get(id)
                .and_then(|thread| thread.history_before)
                != Some(before)
            {
                return false;
            }
            let thread = Arc::make_mut(
                Arc::make_mut(projection)
                    .threads
                    .get_mut(id)
                    .expect("thread owns the history cursor"),
            );
            thread.history_before = page.before;
            if !page.events.is_empty() {
                for (&seq, event) in &page.events {
                    thread.observe_live_commit(seq, event);
                }
                thread.history_revision += 1;
                Arc::make_mut(&mut thread.events).extend(page.events);
            }
            true
        });
    }

    pub(crate) fn trim_history(&self, id: &str) {
        self.updates
            .send_if_modified(|projection| Self::trim_projected_history(projection, id));
    }

    fn trim_projected_history(projection: &mut Arc<Projection>, id: &str) -> bool {
        let Some(first) = projection
            .threads
            .get(id)
            .and_then(|thread| thread.history_trim_start())
        else {
            return false;
        };
        let thread = Arc::make_mut(
            Arc::make_mut(projection)
                .threads
                .get_mut(id)
                .expect("thread owns the retained history"),
        );
        thread.events = Arc::new(
            thread
                .events
                .range(first..)
                .map(|(&seq, event)| (seq, Arc::clone(event)))
                .collect(),
        );
        thread.history_before = Some(first);
        thread.history_revision += 1;
        true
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

pub(crate) fn catalog_key(key: &[u8]) -> bool {
    key == PREFS
        || [
            THREADS,
            DEVICES,
            WORKSPACES,
            MCP,
            HARNESS_INSTANCES,
            ADVISORIES,
        ]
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
    fn record_keys(&self) -> Vec<Bytes> {
        let mut keys = vec![Bytes::from_static(PREFS)];
        keys.extend(self.threads.keys().map(|id| thread_key(id)));
        keys.extend(self.workspaces.keys().map(|id| workspace_key(id)));
        keys.extend(self.devices.keys().map(|id| prefix_key(DEVICES, id)));
        keys.extend(self.mcp_servers.keys().map(|name| mcp_key(name)));
        keys.extend(
            self.harness_instances
                .keys()
                .map(|id| prefix_key(HARNESS_INSTANCES, id)),
        );
        keys.extend(self.advisories.keys().map(|id| prefix_key(ADVISORIES, id)));
        keys
    }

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
            } else if let Some(id) = key.strip_prefix(HARNESS_INSTANCES) {
                change_record(&mut self.harness_instances, id, value)?;
            } else if let Some(id) = key.strip_prefix(ADVISORIES) {
                change_record(&mut self.advisories, id, value)?;
            } else if let Some(name) = key.strip_prefix(MCP) {
                let name = str::from_utf8(name)
                    .map_err(|_| Error::InvalidService("MCP name is not UTF-8"))?;
                if let Some(value) = value {
                    self.mcp_servers.insert(name.into(), decode(value)?);
                } else {
                    self.mcp_servers.remove(name);
                }
            }
        }
        Ok(())
    }
}

fn prefix_key(prefix: &[u8], suffix: &str) -> Bytes {
    let mut key = Vec::with_capacity(prefix.len() + suffix.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(suffix.as_bytes());
    Bytes::from(key)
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
    Handoff,
    ProviderHandleChain,
    State,
    Inbox(&'a [u8]),
    Event(u64),
    View(&'a [u8]),
    Artifact(&'a [u8]),
    Advisory(&'a [u8]),
}

impl<'a> ThreadKey<'a> {
    fn parse(key: &'a [u8]) -> Option<Self> {
        Some(match key {
            META => ThreadKey::Meta,
            HANDOFF => ThreadKey::Handoff,
            PROVIDER_HANDLE_CHAIN => ThreadKey::ProviderHandleChain,
            STATE => ThreadKey::State,
            _ if key.starts_with(INBOX) => ThreadKey::Inbox(key),
            _ if key.starts_with(VIEWS) => ThreadKey::View(&key[VIEWS.len()..]),
            _ if key.starts_with(ARTIFACTS) => ThreadKey::Artifact(&key[ARTIFACTS.len()..]),
            _ if key.starts_with(ADVISORIES) => ThreadKey::Advisory(&key[ADVISORIES.len()..]),
            _ => ThreadKey::Event(u64::from_be_bytes(
                key.strip_prefix(EVENTS)?.try_into().ok()?,
            )),
        })
    }
}

pub(crate) fn thread_key_is_projected(key: &[u8], history_before: Option<u64>) -> bool {
    match ThreadKey::parse(key) {
        Some(ThreadKey::Event(seq)) => seq >= history_before.unwrap_or(1),
        Some(_) => true,
        None => false,
    }
}

fn thread_records(diffs: &[KeyDiff]) -> impl Iterator<Item = (ThreadKey<'_>, Option<&[u8]>)> {
    diffs.iter().filter_map(|diff| {
        let (key, value) = split_diff(diff);
        Some((ThreadKey::parse(key)?, value))
    })
}

impl ThreadProjection {
    /// Identity of the active turn in the last verified thread state.
    pub fn active_turn_id(&self) -> Option<u64> {
        self.active_turn_id
    }

    /// The latest live generation covered by a durable reply or verified terminal state.
    pub fn live_covered_generation(&self) -> Option<u64> {
        // A Reason input can use the terminal event as the newest entry in its own history.
        let terminal = self.completed_turn.and_then(|seq| seq.checked_sub(1));
        self.committed_generation.max(terminal)
    }

    /// Resolves an assistant item to its event in the loaded history window.
    pub fn assistant_sequence(&self, item: AssistantItemId) -> Option<u64> {
        self.events
            .range(item.0..)
            .find_map(|(&seq, event)| match event.as_ref() {
                ThreadEvent::AssistantTurn(reply) if reply.generation == Some(item.0) => Some(seq),
                _ => None,
            })
    }

    fn record_keys(&self) -> Vec<Bytes> {
        let mut keys = [META, HANDOFF, PROVIDER_HANDLE_CHAIN, STATE]
            .map(Bytes::from_static)
            .to_vec();
        keys.extend(self.message_inputs.inbox.keys().cloned());
        keys.extend(self.views.keys().map(|id| view_key(id)));
        keys.extend(self.artifacts.keys().map(|id| artifact_key(id)));
        keys.extend(self.advisories.keys().map(|id| prefix_key(ADVISORIES, id)));
        keys
    }

    fn replace_history(&mut self, history: HistoryPage) {
        let last = self.events.last_key_value().map_or(0, |(&seq, _)| seq);
        let identity = |(&seq, event): (&u64, &Arc<ThreadEvent>)| (seq, Arc::as_ptr(event));
        if (!self.events.is_empty() || self.history_before.is_some())
            && (self.history_before != history.before
                || self
                    .events
                    .iter()
                    .map(identity)
                    .ne(history.events.range(..=last).map(identity)))
        {
            self.history_revision += 1;
        }
        self.history_before = history.before;
        for (&seq, event) in &history.events {
            self.observe_live_commit(seq, event);
        }
        if self
            .events
            .iter()
            .map(identity)
            .ne(history.events.iter().map(identity))
        {
            self.events = Arc::new(history.events);
        }
    }

    fn history_trim_start(&self) -> Option<u64> {
        let mut turns = 0;
        let mut turn_start = None;
        let mut previous = None;
        for (index, (&seq, event)) in self.events.iter().rev().enumerate() {
            if index == RETAINED_HISTORY_EVENTS {
                return turn_start.or(previous);
            }
            if matches!(event.as_ref(), ThreadEvent::UserMessage { .. }) {
                turns += 1;
                if turns == RETAINED_HISTORY_TURNS {
                    turn_start = Some(seq);
                } else if turns > RETAINED_HISTORY_TURNS {
                    return turn_start;
                }
            }
            previous = Some(seq);
        }
        None
    }

    fn observe_live_commit(&mut self, seq: u64, event: &ThreadEvent) {
        if let Some((generation, watermark)) = event.live_commit(seq) {
            self.committed_generation = self.committed_generation.max(generation);
            self.committed_watermark = self.committed_watermark.max(watermark);
        }
    }

    fn insert_event(&mut self, seq: u64, event: Arc<ThreadEvent>) {
        self.observe_live_commit(seq, &event);
        if self
            .events
            .last_key_value()
            .is_some_and(|(&last, _)| seq <= last)
        {
            self.history_revision += 1;
        }
        Arc::make_mut(&mut self.events).insert(seq, event);
    }

    fn apply<'a>(
        &mut self,
        records: impl Iterator<Item = (ThreadKey<'a>, Option<&'a [u8]>)>,
        proposals: Option<BTreeMap<Bytes, MessageInput>>,
    ) -> Result<()> {
        let mut inputs_changed = false;
        if let Some(proposals) = proposals
            && self.message_inputs.proposals != proposals
        {
            Arc::make_mut(&mut self.message_inputs).proposals = proposals;
            inputs_changed = true;
        }
        for (key, value) in records {
            match key {
                ThreadKey::Meta => self.meta = value.map(decode).transpose()?,
                ThreadKey::Handoff => {
                    self.handoff = value.map(decode).transpose()?.map(Arc::new);
                }
                ThreadKey::ProviderHandleChain => {
                    self.provider_handles = value.map(decode).transpose()?.map(Arc::new);
                }
                ThreadKey::Advisory(id) => {
                    change_record(Arc::make_mut(&mut self.advisories), id, value)?;
                }
                ThreadKey::State => {
                    let state: AgentState = value.map(decode).transpose()?.unwrap_or_default();
                    if self.message_inputs.queued != *state.queued_messages() {
                        Arc::make_mut(&mut self.message_inputs).queued =
                            state.queued_messages().clone();
                        inputs_changed = true;
                    }
                    let queued_approvals: Vec<ApprovalRequest> =
                        state.queued_approvals().iter().cloned().collect();
                    self.phase = state.phase;
                    self.pending_approval = state.pending_approval;
                    if self.queued_approvals.len() != queued_approvals.len()
                        || self
                            .queued_approvals
                            .iter()
                            .zip(&queued_approvals)
                            .any(|(left, right)| left.id != right.id)
                    {
                        self.queued_approvals = Arc::new(queued_approvals);
                    }
                    if *self.active_watches != state.active_watches {
                        self.active_watches = Arc::new(state.active_watches);
                    }
                    self.active_window_start = state.active_window_start;
                    self.committed_watermark = self.committed_watermark.max(state.live_watermark);
                    self.active_turn_id = state.active_turn_id;
                    self.completed_turn = state.completed_turn;
                }
                ThreadKey::Inbox(key) => {
                    let item: Option<InboxItem> = value.map(decode).transpose()?;
                    if let Some(input) = item.and_then(MessageInput::from_inbox) {
                        Arc::make_mut(&mut self.message_inputs)
                            .inbox
                            .insert(Bytes::copy_from_slice(key), input);
                        inputs_changed = true;
                    } else if self.message_inputs.inbox.contains_key(key) {
                        Arc::make_mut(&mut self.message_inputs).inbox.remove(key);
                        inputs_changed = true;
                    }
                }
                ThreadKey::Event(seq) => {
                    if let Some(value) = value {
                        self.insert_event(seq, Arc::new(decode(value)?));
                    } else if self.events.contains_key(&seq) {
                        Arc::make_mut(&mut self.events).remove(&seq);
                        self.history_revision += 1;
                    }
                }
                ThreadKey::View(id) => {
                    let id = str::from_utf8(id)
                        .map_err(|_| Error::InvalidService("view key is not UTF-8"))?;
                    if let Some(value) = value {
                        let view = decode(value)?;
                        if self.views.get(id).is_none_or(|current| **current != view) {
                            Arc::make_mut(&mut self.views).insert(id.into(), Arc::new(view));
                        }
                    } else if self.views.contains_key(id) {
                        Arc::make_mut(&mut self.views).remove(id);
                    }
                }
                ThreadKey::Artifact(id) => {
                    let id = str::from_utf8(id)
                        .map_err(|_| Error::InvalidService("artifact key is not UTF-8"))?;
                    if let Some(value) = value {
                        let artifact = decode(value)?;
                        if self
                            .artifacts
                            .get(id)
                            .is_none_or(|current| **current != artifact)
                        {
                            Arc::make_mut(&mut self.artifacts)
                                .insert(id.into(), Arc::new(artifact));
                        }
                    } else if self.artifacts.contains_key(id) {
                        Arc::make_mut(&mut self.artifacts).remove(id);
                    }
                }
            }
        }
        if inputs_changed {
            let (queued, pending) = self.message_inputs.messages();
            if *self.queued_messages != queued {
                self.queued_messages = Arc::new(queued);
            }
            if *self.pending_inbox_messages != pending {
                self.pending_inbox_messages = Arc::new(pending);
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
        agent::{ApprovalKind, MessagePart, QueuedMessageId, UserMessage, WatchTrigger},
        llm::{InputContent, LlmResponse},
        permissions::Mode,
        schema::{Audience, encode, event_key, view_key},
        view::{ViewPayload, ViewTarget},
    };
    use siphon_durable::SignalId;
    use siphon_store::ScopeId;

    fn put(key: impl Into<Bytes>, record: &impl serde::Serialize) -> KeyDiff {
        KeyDiff::Put {
            key: key.into(),
            value: encode(record).unwrap(),
        }
    }

    #[test]
    fn secret_names_follow_the_secrets_scope() {
        use octoii_core::secrets::secret_key;

        let store = ReactiveStore::default();
        let key = secret_key("provider");
        let diff = put(key.clone(), &"first value");
        store
            .durable(&Source::Catalog, std::slice::from_ref(&diff))
            .unwrap();
        assert!(store.snapshot().catalog.secret_names.is_empty());

        store.durable(&Source::Secrets, &[diff]).unwrap();
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.catalog.secret_names,
            BTreeSet::from(["provider".into()])
        );

        store
            .durable(&Source::Secrets, &[put(key.clone(), &"second value")])
            .unwrap();
        assert!(Arc::ptr_eq(&store.snapshot(), &snapshot));

        store
            .durable(&Source::Secrets, &[KeyDiff::Delete { key }])
            .unwrap();
        assert!(store.snapshot().catalog.secret_names.is_empty());
    }

    #[test]
    fn queue_projection_keeps_its_rows_when_pending_actions_are_committed() {
        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        let id = QueuedMessageId([3; 16]);
        let message = |text| UserMessage {
            parts: vec![MessagePart::Content(InputContent::text(text))],
            active_view: None,
            sender_device: siphon_store::DeviceId([1; 32]),
        };
        let add = Bytes::from_static(b"inbox/a");
        let edit = Bytes::from_static(&[1; 16]);
        let pending = InboxItem::QueuedMessage(QueuedMessageAction::Add(QueuedMessage {
            id,
            message: message("initial"),
        }));
        let amended = QueuedMessage {
            id,
            message: message("amended"),
        };
        store
            .project_durable(
                &source,
                &[put(add.clone(), &pending)],
                Some(
                    [(
                        edit,
                        MessageInput::Queued(QueuedMessageAction::Edit {
                            id,
                            text: "amended".into(),
                        }),
                    )]
                    .into(),
                ),
                None,
            )
            .unwrap();
        let queued = Arc::clone(&store.snapshot().threads["thread"].queued_messages);
        assert_eq!(queued.as_slice(), std::slice::from_ref(&amended));

        let mut state = serde_json::to_value(AgentState::default()).unwrap();
        state["queued_messages"] = serde_json::to_value([amended]).unwrap();
        store
            .project_durable(
                &source,
                &[KeyDiff::Delete { key: add }, put(STATE, &state)],
                Some(BTreeMap::new()),
                None,
            )
            .unwrap();
        assert!(Arc::ptr_eq(
            &queued,
            &store.snapshot().threads["thread"].queued_messages,
        ));
    }

    #[test]
    fn detached_inbox_projects_product_messages_until_acknowledged() {
        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        let message = UserMessage {
            parts: vec![MessagePart::Content(InputContent::text(
                "waiting for my host",
            ))],
            active_view: None,
            sender_device: siphon_store::DeviceId([1; 32]),
        };
        let signal = RoutedSignal {
            id: SignalId([11; 16]),
            target: ScopeId([5; 16]),
            topic: Bytes::from_static(INBOX_TOPIC),
            payload: encode(&InboxItem::Steer(message.clone())).unwrap(),
        };
        assert!(
            MessageInput::from_detached_signal(RoutedSignal {
                topic: Bytes::from_static(b"thread.signal"),
                payload: Bytes::from_static(b"arbitrary signal bytes"),
                ..signal.clone()
            })
            .unwrap()
            .is_none()
        );
        let (key, input) = MessageInput::from_detached_signal(signal).unwrap().unwrap();
        assert_eq!(key.as_ref(), &[11; 16]);
        let proposals = BTreeMap::from([(key.clone(), input)]);
        store
            .project_durable(&source, &[], Some(proposals.clone()), None)
            .unwrap();
        let pending = Arc::clone(&store.snapshot().threads["thread"].pending_inbox_messages);
        assert_eq!(pending.as_slice(), [PendingInboxMessage { key, message }]);
        store
            .project_durable(&source, &[], Some(proposals), None)
            .unwrap();
        assert!(Arc::ptr_eq(
            &pending,
            &store.snapshot().threads["thread"].pending_inbox_messages
        ));
        store
            .project_durable(&source, &[], Some(BTreeMap::new()), None)
            .unwrap();
        assert!(
            store.snapshot().threads["thread"]
                .pending_inbox_messages
                .is_empty()
        );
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
    fn thread_reset_reconciles_missing_rows_and_keeps_local_focus() {
        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        let event = Arc::new(ThreadEvent::ThreadSignal(5.into()));
        let view = DurableView {
            id: "plan".into(),
            title: "Plan".into(),
            revision: 1,
            open: true,
            content: ViewPayload::Target(ViewTarget::File {
                path: "plan.md".into(),
                start_line: None,
                end_line: None,
            }),
        };
        let mut state = AgentState::default();
        state.phase = AgentPhase::WaitingApproval;
        let rows = [
            (view_key("plan"), encode(&view).unwrap()),
            (Bytes::from_static(STATE), encode(&state).unwrap()),
        ];
        store
            .reset_durable(
                &source,
                rows.into(),
                None,
                Some(HistoryPage {
                    before: Some(5),
                    events: [(5, Arc::clone(&event))].into(),
                }),
            )
            .unwrap();
        store.focus_thread(Some("thread".into())).unwrap();
        store.focus_view("thread".into(), "plan".into()).unwrap();

        store
            .reset_durable(
                &source,
                BTreeMap::new(),
                None,
                Some(HistoryPage {
                    before: Some(5),
                    events: [(5, Arc::clone(&event))].into(),
                }),
            )
            .unwrap();
        let projection = store.snapshot();
        let thread = &projection.threads["thread"];
        assert_eq!(thread.phase, AgentPhase::Idle);
        assert!(thread.views.is_empty());
        assert!(Arc::ptr_eq(&thread.events[&5], &event));
        assert_eq!(thread.history_revision, 0);
        assert_eq!(projection.foreground.as_deref(), Some("thread"));
        assert_eq!(projection.focused_views["thread"], "plan");
    }

    #[test]
    fn unloaded_events_do_not_change_the_projection_and_deleted_threads_drop_pages() {
        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        let event = |seq| Arc::new(ThreadEvent::ThreadSignal(seq));
        let start = HistoryPage {
            before: Some(4),
            events: [(4, event(4.into()))].into(),
        };
        store
            .project_durable(&source, &[], None, Some(start))
            .unwrap();
        let initial = store.snapshot();
        store
            .durable(
                &source,
                &[
                    KeyDiff::Put {
                        key: event_key(1),
                        value: Bytes::from_static(b"invalid JSON"),
                    },
                    KeyDiff::Delete { key: event_key(2) },
                ],
            )
            .unwrap();
        assert!(Arc::ptr_eq(&initial, &store.snapshot()));

        store.prepend_history(
            "thread",
            4,
            HistoryPage {
                before: Some(2),
                events: [(3, event(3.into()))].into(),
            },
        );
        let loaded = store.snapshot();
        assert_eq!(loaded.threads["thread"].history_before, Some(2));
        assert_eq!(loaded.threads["thread"].history_revision, 1);
        assert!(Arc::ptr_eq(
            &initial.threads["thread"].events[&4],
            &loaded.threads["thread"].events[&4]
        ));
        store
            .durable(&source, &[KeyDiff::Delete { key: event_key(3) }])
            .unwrap();
        assert_eq!(store.snapshot().threads["thread"].history_revision, 2);

        store.remove_thread("thread").unwrap();
        store.prepend_history(
            "thread",
            2,
            HistoryPage {
                before: None,
                events: [(0, event(0.into()))].into(),
            },
        );
        assert!(!store.snapshot().threads.contains_key("thread"));
    }

    #[test]
    fn trim_caps_tool_heavy_history_and_keeps_existing_event_identity() {
        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        let entries = (0..1_000)
            .map(|seq| put(event_key(seq), &ThreadEvent::ThreadSignal(seq.into())))
            .collect::<Vec<_>>();
        store.durable(&source, &entries).unwrap();
        let full = store.snapshot();
        store.trim_history("thread");
        let trimmed = store.snapshot();
        let thread = &trimmed.threads["thread"];
        assert_eq!(thread.events.len(), RETAINED_HISTORY_EVENTS);
        assert_eq!(thread.history_before, Some(232));
        assert_eq!(thread.history_revision, 1);
        assert!(Arc::ptr_eq(
            &full.threads["thread"].events[&999],
            &thread.events[&999]
        ));
        store.trim_history("thread");
        assert!(Arc::ptr_eq(&trimmed, &store.snapshot()));
    }

    #[test]
    fn a_verified_terminal_state_retires_live_items_after_interruption() {
        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        let mut state = AgentState::default();
        state.phase = AgentPhase::RunningLlm;
        state.active_turn_id = Some(3);
        store.durable(&source, &[put(STATE, &state)]).unwrap();
        assert_eq!(store.snapshot().threads["thread"].active_turn_id(), Some(3));
        assert_eq!(
            store.snapshot().threads["thread"].live_covered_generation(),
            None
        );

        state.phase = AgentPhase::Idle;
        state.active_turn_id = None;
        state.completed_turn = Some(6);
        store
            .durable(
                &source,
                &[
                    put(STATE, &state),
                    put(
                        event_key(6),
                        &ThreadEvent::InterruptNotice {
                            effect_id: [1; 16],
                            started_epoch: 1,
                            summary: "LLM generation interrupted".into(),
                        },
                    ),
                ],
            )
            .unwrap();
        let snapshot = store.snapshot();
        let thread = &snapshot.threads["thread"];
        assert_eq!(thread.active_turn_id(), None);
        assert_eq!(thread.committed_generation, None);
        assert_eq!(thread.live_covered_generation(), Some(5));
        assert!(matches!(
            thread.events[&6].as_ref(),
            ThreadEvent::InterruptNotice { .. }
        ));
    }

    #[test]
    fn thread_diffs_project_durable_state_and_share_unchanged_records() {
        let store = ReactiveStore::default();
        let source = Source::Thread("thread".into());
        let meta = ThreadMeta {
            thread_id: "thread".into(),
            title: "Build plan".into(),
            model: "model".into(),
            driver_binding: octoii_core::driver::DriverBinding::OctoiiNative,
            mode: Mode::Default,
            workspace_id: Some("workspace".into()),
            lineage: octoii_core::schema::ThreadLineage::Root,
            audience: Audience::Root,
            system_prompt_hash: [1; 32],
            created_hlc: Default::default(),
        };
        let mut state = AgentState::default();
        state.phase = AgentPhase::WaitingApproval;
        state.active_window_start = 7;
        state.active_watches.insert(
            "timer".into(),
            WatchRecord::new(
                "timer".into(),
                WatchTrigger::Timer { at: 100 },
                "Check status".into(),
            ),
        );
        state.pending_approval = Some(ApprovalRequest {
            id: "ask-1".into(),
            review_reason: None,
            kind: ApprovalKind::Question {
                call_id: "call-1".into(),
                tool_name: "question".into(),
                prompt: "Continue?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_custom: true,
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
            lineage: octoii_core::schema::ThreadLineage::Root,
            latest_excerpt: None,
            context_label: None,
            active_watch_count: 0,
            completed_turn: None,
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
