//! One subscription surface for durable data, transient output and local focus.
use crate::{Error, Result};
use octoii_core::index::{SearchIndex, SearchScope};
use octoii_core::{
    agent::ThreadEvent,
    catalog::{DEVICES, DeviceProfile, THREADS, ThreadSummary, WORKSPACES, WorkspaceSpec},
    schema::{EVENTS, decode},
    stream::{LiveEnvelope, LiveEvent, LiveEventBus},
    view::DurableView,
};
use siphon_db::{DerivedIndex, GcsParams, KeyDiff, KeyRange, ScopeReader};
use siphon_store::{AuthVerifier, ChunkStore, RefStore, ScopeKeyResolver};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

#[derive(Clone, Default)]
pub struct CatalogProjection {
    pub threads: BTreeMap<String, ThreadSummary>,
    pub devices: BTreeMap<String, DeviceProfile>,
    pub workspaces: BTreeMap<String, WorkspaceSpec>,
}
#[derive(Clone, Default)]
pub struct ThreadProjection {
    pub events: BTreeMap<u64, Arc<ThreadEvent>>,
    pub views: BTreeMap<String, Arc<DurableView>>,
    pub committed_watermark: u64,
    pub committed_generation: Option<u64>,
    pub active_generation: Option<u64>,
    pub text: String,
    pub reasoning: String,
    pub tools: BTreeMap<String, String>,
    pub terminals: BTreeMap<String, Vec<u8>>,
}
#[derive(Clone, Default)]
pub struct Projection {
    pub catalog: CatalogProjection,
    pub threads: BTreeMap<String, ThreadProjection>,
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
    state: Arc<Mutex<Projection>>,
    catalog_index: Arc<Mutex<SearchIndex>>,
    updates: watch::Sender<Arc<Projection>>,
}
impl Default for ReactiveStore {
    fn default() -> Self {
        let (updates, _) = watch::channel(Arc::new(Projection::default()));
        Self {
            state: Arc::default(),
            catalog_index: Arc::new(Mutex::new(SearchIndex::new(
                SearchScope::Catalog,
                GcsParams::basic([0; 16]),
            ))),
            updates,
        }
    }
}
impl ReactiveStore {
    pub fn subscribe(&self) -> watch::Receiver<Arc<Projection>> {
        self.updates.subscribe()
    }
    pub fn snapshot(&self) -> Arc<Projection> {
        self.updates.borrow().clone()
    }
    fn change(&self, apply: impl FnOnce(&mut Projection) -> Result<()>) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Error::Extension("projection lock poisoned".into()))?;
        let mut next = state.clone();
        apply(&mut next)?;
        *state = next;
        self.updates.send_replace(Arc::new(state.clone()));
        Ok(())
    }
    pub fn focus_thread(&self, thread: Option<String>) -> Result<()> {
        self.change(|p| {
            p.foreground = thread;
            Ok(())
        })
    }
    pub fn focus_view(&self, thread: String, view: String) -> Result<()> {
        self.change(|p| {
            p.focused_views.insert(thread, view);
            Ok(())
        })
    }
    pub fn durable(&self, source: &Source, diffs: &[KeyDiff]) -> Result<()> {
        let mut index = self
            .catalog_index
            .lock()
            .map_err(|_| Error::Extension("catalog index lock poisoned".into()))?;
        self.change(|projection| {
            for diff in diffs {
                let (key, value) = match diff {
                    KeyDiff::Put { key, value } => (key.as_ref(), Some(value.as_ref())),
                    KeyDiff::Delete { key } => (key.as_ref(), None),
                };
                match source {
                    Source::Catalog => {
                        if let Some(id) = key.strip_prefix(THREADS) {
                            change_record(&mut projection.catalog.threads, id, value)?;
                        }
                        if let Some(id) = key.strip_prefix(DEVICES) {
                            change_record(&mut projection.catalog.devices, id, value)?;
                        }
                        if let Some(id) = key.strip_prefix(WORKSPACES) {
                            change_record(&mut projection.catalog.workspaces, id, value)?;
                        }
                    }
                    Source::Thread(id) => {
                        let thread = projection.threads.entry(id.clone()).or_default();
                        if let Some(seq) = key
                            .strip_prefix(EVENTS)
                            .and_then(|suffix| suffix.try_into().ok())
                            .map(u64::from_be_bytes)
                        {
                            if let Some(value) = value {
                                if thread.events.contains_key(&seq) {continue;}
                                let event: ThreadEvent = decode(value)?;
                                let generation=match &event {ThreadEvent::AssistantTurn(reply)=>reply.generation,ThreadEvent::TurnCancelled|ThreadEvent::TurnFailed {..}=>Some(seq),_=>None};
                                if let Some(generation)=generation {thread.committed_generation=Some(thread.committed_generation.map_or(generation,|previous|previous.max(generation)));}
                                if let ThreadEvent::AssistantTurn(reply) = &event {
                                    thread.committed_watermark = thread
                                        .committed_watermark
                                        .max(reply.live_watermark.unwrap_or(0));
                                }
                                if matches!(
                                    event,
                                    ThreadEvent::AssistantTurn(_)
                                        | ThreadEvent::TurnCancelled
                                        | ThreadEvent::TurnFailed { .. }
                                ) && !matches!((generation,thread.active_generation),(Some(committed),Some(active)) if committed<active) {
                                    thread.text.clear();
                                    thread.reasoning.clear();
                                    thread.tools.clear();
                                }
                                thread.events.insert(seq, Arc::new(event));
                            } else {
                                thread.events.remove(&seq);
                            }
                        }
                        if let Some(id) = key.strip_prefix(b"v/") {
                            let id = str::from_utf8(id)
                                .map_err(|_| Error::InvalidService("view key is not UTF-8"))?;
                            if let Some(value) = value {
                                thread.views.insert(id.into(), Arc::new(decode(value)?));
                            } else {
                                thread.views.remove(id);
                            }
                        }
                    }
                }
            }
            if matches!(source, Source::Catalog) {
                for diff in diffs {
                    index.apply(diff);
                }
            }
            Ok(())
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
    pub fn envelope(&self, thread: &str, envelope: LiveEnvelope) -> Result<()> {
        self.change(|projection| {
            let thread = projection.threads.entry(thread.into()).or_default();
            let progress=matches!(envelope.event,LiveEvent::TokenDelta(_)|LiveEvent::ReasoningDelta(_)|LiveEvent::TurnStateChanged {..});
            let old_generation=matches!((envelope.generation,thread.committed_generation),(Some(generation),Some(committed)) if generation<=committed);
            if !progress || !(old_generation||envelope.sequence<=thread.committed_watermark) {
                if progress&& let Some(generation)=envelope.generation {thread.active_generation=Some(thread.active_generation.map_or(generation,|previous|previous.max(generation)));}
                apply_live(thread,envelope.event);
            }
            Ok(())
        })
    }
    pub fn live(&self, thread: &str, event: LiveEvent) -> Result<()> {
        self.change(|projection| {
            apply_live(projection.threads.entry(thread.into()).or_default(), event);
            Ok(())
        })
    }
    pub async fn bind_catalog<C, R, A, K>(&self, reader: &ScopeReader<C, R, A, K>) -> Result<()>
    where
        C: ChunkStore,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
    {
        let mut changes = reader.watch_range(KeyRange::default()).await?;
        let snapshot = reader.snapshot().await?;
        let diffs = reader
            .range(&snapshot, KeyRange::default())
            .await?
            .into_iter()
            .map(|(key, value)| KeyDiff::Put { key, value })
            .collect::<Vec<_>>();
        self.durable(&Source::Catalog, &diffs)?;
        while let Some(diffs) = changes.recv().await? {
            self.durable(&Source::Catalog, &diffs)?;
        }
        Ok(())
    }
    pub async fn bind_thread<C, R, A, K>(
        &self,
        thread: &str,
        reader: &ScopeReader<C, R, A, K>,
        live: &LiveEventBus,
    ) -> Result<()>
    where
        C: ChunkStore,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
    {
        let source = Source::Thread(thread.into());
        let mut changes = reader.watch_range(KeyRange::default()).await?;
        let mut events = live.subscribe();
        let snapshot = reader.snapshot().await?;
        let initial = reader
            .range(&snapshot, KeyRange::default())
            .await?
            .into_iter()
            .map(|(key, value)| KeyDiff::Put { key, value })
            .collect::<Vec<_>>();
        self.durable(&source, &initial)?;
        loop {
            tokio::select! {
                diffs=changes.recv()=>{let Some(diffs)=diffs? else{return Ok(())};self.durable(&source,&diffs)?;},
                event=events.recv_envelope()=>match event {Ok(event)=>self.envelope(thread,event)?,Err(octoii_core::stream::LiveRecvError::Closed)=>return Ok(()),Err(_)=>{}}
            }
        }
    }
}
fn apply_live(projection: &mut ThreadProjection, event: LiveEvent) {
    match event {
        LiveEvent::TokenDelta(text) => projection.text.push_str(&text),
        LiveEvent::ReasoningDelta(text) => projection.reasoning.push_str(&text),
        LiveEvent::ToolProgress { call_id, message } => {
            projection.tools.insert(call_id, message);
        }
        LiveEvent::TerminalChunk { terminal, data } => {
            let bytes = projection.terminals.entry(terminal).or_default();
            bytes.extend(data);
            let discard = bytes.len().saturating_sub(256 * 1024);
            bytes.drain(..discard);
        }
        LiveEvent::TurnStateChanged { phase } if phase == "running_llm" => {
            projection.text.clear();
            projection.reasoning.clear();
        }
        LiveEvent::ViewTouched { .. } | LiveEvent::TurnStateChanged { .. } => {}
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

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{
        llm::LlmResponse,
        schema::{encode, event_key},
    };
    #[test]
    fn durable_and_live_updates_share_one_stream_without_stealing_focus() {
        let mac = ReactiveStore::default();
        let phone = ReactiveStore::default();
        mac.focus_thread(Some("a".into())).unwrap();
        mac.focus_view("a".into(), "local".into()).unwrap();
        phone.focus_thread(Some("b".into())).unwrap();
        let mut receiver = mac.subscribe();
        mac.live("b", LiveEvent::TokenDelta("streaming".into()))
            .unwrap();
        mac.live(
            "b",
            LiveEvent::TerminalChunk {
                terminal: "pty".into(),
                data: b"output".to_vec(),
            },
        )
        .unwrap();
        mac.live(
            "b",
            LiveEvent::ViewTouched {
                id: "foreign".into(),
                revision: 1,
            },
        )
        .unwrap();
        assert!(receiver.has_changed().unwrap());
        receiver.borrow_and_update();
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
        assert!(state.threads["b"].text.is_empty());
        assert_eq!(state.threads["b"].events.len(), 1);
        assert_eq!(state.threads["b"].terminals["pty"], b"output");
        assert_eq!(phone.snapshot().foreground.as_deref(), Some("b"));
    }
    #[test]
    fn committed_watermarks_drop_late_tokens_and_catalog_search_tracks_diffs() {
        use octoii_core::catalog::{ThreadStatus, ThreadSummary, thread_key};
        use siphon_store::{HlcTimestamp, ScopeId};
        let store = ReactiveStore::default();
        let reply = ThreadEvent::AssistantTurn(LlmResponse {
            text: "whole".into(),
            live_watermark: Some(10),
            ..Default::default()
        });
        store
            .durable(
                &Source::Thread("t".into()),
                &[KeyDiff::Put {
                    key: event_key(1),
                    value: encode(&reply).unwrap(),
                }],
            )
            .unwrap();
        store
            .envelope(
                "t",
                LiveEnvelope {
                    generation: None,
                    sequence: 9,
                    event: LiveEvent::TokenDelta("stale".into()),
                },
            )
            .unwrap();
        assert!(store.snapshot().threads["t"].text.is_empty());
        store
            .envelope(
                "t",
                LiveEnvelope {
                    generation: None,
                    sequence: 11,
                    event: LiveEvent::TokenDelta("next".into()),
                },
            )
            .unwrap();
        assert_eq!(store.snapshot().threads["t"].text, "next");
        store
            .envelope(
                "t",
                LiveEnvelope {
                    generation: None,
                    sequence: 8,
                    event: LiveEvent::TerminalChunk {
                        terminal: "terminal".into(),
                        data: b"independent".to_vec(),
                    },
                },
            )
            .unwrap();
        assert_eq!(
            store.snapshot().threads["t"].terminals["terminal"],
            b"independent"
        );
        let summary = ThreadSummary {
            id: "t".into(),
            scope_id: ScopeId([1; 16]),
            title: "Searchable result".into(),
            pinned: false,
            archived: false,
            status: ThreadStatus::Idle,
            workspace_id: None,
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
    fn cancelled_generations_cannot_revive_streaming_and_late_commits_preserve_new_turns() {
        let store = ReactiveStore::default();
        store
            .envelope(
                "t",
                LiveEnvelope {
                    sequence: 1,
                    generation: Some(0),
                    event: LiveEvent::TokenDelta("old".into()),
                },
            )
            .unwrap();
        store
            .durable(
                &Source::Thread("t".into()),
                &[KeyDiff::Put {
                    key: event_key(2),
                    value: encode(&ThreadEvent::TurnCancelled).unwrap(),
                }],
            )
            .unwrap();
        store
            .envelope(
                "t",
                LiveEnvelope {
                    sequence: 2,
                    generation: Some(0),
                    event: LiveEvent::TokenDelta("late old".into()),
                },
            )
            .unwrap();
        assert!(store.snapshot().threads["t"].text.is_empty());
        store
            .envelope(
                "t",
                LiveEnvelope {
                    sequence: 3,
                    generation: Some(3),
                    event: LiveEvent::TurnStateChanged {
                        phase: "running_llm".into(),
                    },
                },
            )
            .unwrap();
        store
            .envelope(
                "t",
                LiveEnvelope {
                    sequence: 4,
                    generation: Some(3),
                    event: LiveEvent::TokenDelta("new".into()),
                },
            )
            .unwrap();
        let old = ThreadEvent::AssistantTurn(LlmResponse {
            text: "old committed".into(),
            generation: Some(0),
            live_watermark: Some(1),
            ..Default::default()
        });
        store
            .durable(
                &Source::Thread("t".into()),
                &[KeyDiff::Put {
                    key: event_key(1),
                    value: encode(&old).unwrap(),
                }],
            )
            .unwrap();
        assert_eq!(store.snapshot().threads["t"].text, "new");
    }
}
