//! One subscription surface for durable data, transient output and local focus.
use crate::{Error, Result};
use octoii_core::{
    agent::ThreadEvent,
    catalog::{DEVICES, DeviceProfile, THREADS, ThreadSummary, WORKSPACES, WorkspaceSpec},
    schema::{EVENTS, decode},
    stream::{LiveEvent, LiveEventBus},
    view::DurableView,
};
use siphon_db::{KeyDiff, KeyRange, ScopeReader};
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
    updates: watch::Sender<Arc<Projection>>,
}
impl Default for ReactiveStore {
    fn default() -> Self {
        let (updates, _) = watch::channel(Arc::new(Projection::default()));
        Self {
            state: Arc::default(),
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
                                let event: ThreadEvent = decode(value)?;
                                if matches!(
                                    event,
                                    ThreadEvent::AssistantTurn(_)
                                        | ThreadEvent::TurnCancelled
                                        | ThreadEvent::TurnFailed { .. }
                                ) {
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
            Ok(())
        })
    }
    pub fn live(&self, thread: &str, event: LiveEvent) -> Result<()> {
        self.change(|p| {
            let projection = p.threads.entry(thread.into()).or_default();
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
            Ok(())
        })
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
        let snapshot = reader.snapshot().await?;
        let initial = reader
            .range(&snapshot, KeyRange::default())
            .await?
            .into_iter()
            .map(|(key, value)| KeyDiff::Put { key, value })
            .collect::<Vec<_>>();
        self.durable(&source, &initial)?;
        let mut events = live.subscribe();
        loop {
            tokio::select! {
                diffs=changes.recv()=>{let Some(diffs)=diffs? else{return Ok(())};self.durable(&source,&diffs)?;},
                event=events.recv()=>match event {Ok(event)=>self.live(thread,event)?,Err(octoii_core::stream::LiveRecvError::Closed)=>return Ok(()),Err(_)=>{}}
            }
        }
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
}
