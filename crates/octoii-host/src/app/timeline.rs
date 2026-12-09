//! Deterministic turns over the existing committed and provisional entry fold.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use futures_util::StreamExt;
use octoii_core::{
    AccessMode, ArtifactLink, DispatchId, EntryBody, EntryKey, ExecState, InspectOp,
    InteractionPrompt, MessageRole, NoticeKind, PlanStep, ProcAction, ProcEntry, ProcInstance,
    RunId, StatusEntry, WorkMode, command_output_tail,
};
use octoii_protocol::{
    attachments::ComposerAttachment,
    rpc::EntryFrame,
    settings::{ModelInfo, ModelSelection},
};
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::{
    HostError, HostRuntime, Result,
    live_entries::{EntryConnection, EntryTimeline},
    runtime::AbortOnDrop,
};

use super::{
    AppBackend, OverviewStore, Retry, SendOutcome,
    diff::{PatchFile, parse_unified_patch, patch_from_file_edit},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimelineSnapshot {
    pub target: ProcInstance,
    pub connection: EntryConnection,
    pub active_turn: Option<DispatchId>,
    pub has_older_entries: bool,
    pub turns: Vec<TimelineTurn>,
    pub queued_offline: Vec<QueuedOfflineItem>,
    pub latest_plan: Option<Vec<PlanStep>>,
    pub interactions: Vec<InteractionPrompt>,
    pub last_committed_seq: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueuedOfflineItem {
    pub dispatch_id: DispatchId,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum TurnKey {
    Dispatch(DispatchId),
    Run(RunId),
}

impl From<&ProcEntry> for TurnKey {
    fn from(entry: &ProcEntry) -> Self {
        entry
            .dispatch_id
            .map_or_else(|| Self::Run(entry.key.run_id.clone()), Self::Dispatch)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UserPromptView {
    pub markdown: String,
    pub attachments: Vec<ArtifactLink>,
    pub timestamp_ms: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimelineTurn {
    pub id: TurnKey,
    pub user: Option<UserPromptView>,
    pub work: Option<TurnWorkView>,
    pub assistant_markdown: String,
    pub assistant_timestamp_ms: Option<u64>,
    pub artifacts: Vec<ArtifactLink>,
    pub checkpoint: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TurnWorkView {
    Working {
        started_ms: Option<u64>,
        active_steps: Vec<TimelineStep>,
    },
    Settled(RunFoldView),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RunFoldView {
    pub duration_ms: Option<u64>,
    pub step_count: usize,
    pub additions: u32,
    pub deletions: u32,
    pub steps: Vec<TimelineStep>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TimelineStep {
    Thought {
        summary: Option<String>,
        detail: String,
    },
    Explored {
        operations: Vec<InspectOp>,
        state: ExecState,
    },
    Edited {
        files: Vec<PatchFile>,
        state: ExecState,
    },
    Command {
        label: String,
        command: Option<String>,
        state: ExecState,
        exit_code: Option<i32>,
        output_tail: Option<String>,
        output_artifact: Option<ArtifactLink>,
    },
    ToolCall {
        name: String,
        state: ExecState,
        summary: Option<String>,
    },
    Subagent {
        instance: ProcInstance,
        label: String,
    },
}

struct State {
    live: EntryTimeline,
    older: BTreeMap<u64, ProcEntry>,
    keep_history: bool,
    no_older: bool,
    queued: Vec<QueuedOfflineItem>,
}

impl State {
    fn new(target: ProcInstance) -> Self {
        Self {
            live: EntryTimeline::new(target, None),
            older: BTreeMap::new(),
            keep_history: false,
            no_older: false,
            queued: vec![],
        }
    }

    fn first_seq(&self) -> Option<u64> {
        self.older
            .first_key_value()
            .map(|(&seq, _)| seq)
            .or_else(|| self.live.latest().committed.front().map(|(seq, _)| *seq))
    }

    fn snapshot(&self) -> TimelineSnapshot {
        let view = self.live.latest();
        let (turns, latest_plan, interactions) = fold(
            self.older
                .values()
                .chain(view.committed.iter().map(|(_, item)| item)),
            &view.provisional,
            view.active_turn,
        );
        TimelineSnapshot {
            target: view.target,
            connection: view.connection,
            active_turn: view.active_turn,
            has_older_entries: !self.no_older && self.first_seq().is_some_and(|seq| seq > 1),
            turns,
            queued_offline: self.queued.clone(),
            latest_plan,
            interactions,
            last_committed_seq: view.after,
        }
    }

    fn apply(&mut self, frame: EntryFrame) -> EntryConnection {
        let evicted = self
            .keep_history
            .then(|| self.live.latest().committed.front().cloned())
            .flatten();
        if let EntryFrame::Committed { item, .. } = &frame
            && let Some(id) = item.dispatch_id
        {
            self.queued.retain(|item| item.dispatch_id != id);
        }
        let result = self.live.apply(frame);
        if let Some((seq, item)) = evicted
            && self
                .live
                .latest()
                .committed
                .front()
                .is_some_and(|(first, _)| *first > seq)
        {
            self.older.insert(seq, item);
        }
        result
    }

    fn track_pending(&mut self, dispatch_id: DispatchId) -> bool {
        let committed = self
            .live
            .latest()
            .committed
            .iter()
            .map(|(_, row)| row)
            .chain(self.older.values());
        if self
            .queued
            .iter()
            .any(|item| item.dispatch_id == dispatch_id)
            || committed
                .into_iter()
                .any(|entry| entry.dispatch_id == Some(dispatch_id))
        {
            return false;
        }
        self.queued.push(QueuedOfflineItem { dispatch_id });
        true
    }
}

pub struct ProcTimelineHandle {
    target: ProcInstance,
    backend: Arc<dyn AppBackend>,
    state: Arc<Mutex<State>>,
    publish: Arc<watch::Sender<Arc<TimelineSnapshot>>>,
    paging: AsyncMutex<()>,
    _task: AbortOnDrop,
    _runtime: Arc<HostRuntime>,
}

impl ProcTimelineHandle {
    pub(super) fn start(
        target: ProcInstance,
        runtime: Arc<HostRuntime>,
        backend: Arc<dyn AppBackend>,
        overview: Arc<OverviewStore>,
    ) -> Self {
        let state = State::new(target);
        let (publish, _) = watch::channel(Arc::new(state.snapshot()));
        let state = Arc::new(Mutex::new(state));
        let publish = Arc::new(publish);
        let task = runtime.handle().spawn(observe(
            target,
            backend.clone(),
            state.clone(),
            publish.clone(),
            overview,
        ));
        Self {
            target,
            backend,
            state,
            publish,
            paging: AsyncMutex::new(()),
            _task: AbortOnDrop(task.abort_handle()),
            _runtime: runtime,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<TimelineSnapshot>> {
        self.publish.subscribe()
    }

    pub fn latest(&self) -> Arc<TimelineSnapshot> {
        self.publish.borrow().clone()
    }

    pub async fn load_older(&self, limit: u16) -> Result<usize> {
        let _paging = self.paging.lock().await;
        let before = {
            let mut state = self.state.lock().expect("timeline state");
            if state.no_older || limit == 0 {
                return Ok(0);
            }
            let Some(before) = state.first_seq().filter(|seq| *seq > 1) else {
                return Ok(0);
            };
            state.keep_history = true;
            before
        };
        let page = self
            .backend
            .read_entries_before(self.target, before, limit)
            .await?;
        if page.entries.len() > usize::from(limit)
            || page.entries.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || page
                .entries
                .iter()
                .any(|(seq, _)| *seq == 0 || *seq >= before)
        {
            return Err(HostError::InvalidReply);
        }
        let mut state = self.state.lock().expect("timeline state");
        let count = page.entries.len();
        state.no_older = page.cold_gap
            || page.entries.is_empty()
            || page.entries.first().is_some_and(|(seq, _)| *seq == 1);
        for (seq, item) in page.entries {
            if let Some(dispatch) = item.dispatch_id {
                state.queued.retain(|queued| queued.dispatch_id != dispatch);
            }
            state.older.insert(seq, item);
        }
        self.publish.send_replace(Arc::new(state.snapshot()));
        Ok(count)
    }

    pub async fn send(
        &self,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> Result<SendOutcome> {
        let outcome = self
            .backend
            .send_message(self.target, text, attachments)
            .await?;
        if let SendOutcome::QueuedOffline { dispatch_id } = outcome {
            let mut state = self.state.lock().expect("timeline state");
            if state.track_pending(dispatch_id) {
                self.publish.send_replace(Arc::new(state.snapshot()));
            }
        }
        Ok(outcome)
    }

    pub async fn cancel_turn(&self, dispatch: DispatchId) -> Result<()> {
        self.backend.cancel_turn(self.target, dispatch).await
    }

    pub async fn configure(&self, work: WorkMode, access: AccessMode) -> Result<()> {
        self.backend.configure_proc(self.target, work, access).await
    }

    pub async fn model(&self, selection: Option<ModelSelection>) -> Result<Option<ModelInfo>> {
        self.backend.proc_model(self.target, selection).await
    }
}

async fn observe(
    target: ProcInstance,
    backend: Arc<dyn AppBackend>,
    state: Arc<Mutex<State>>,
    publish: Arc<watch::Sender<Arc<TimelineSnapshot>>>,
    overview: Arc<OverviewStore>,
) {
    let mut retry = Retry::default();
    loop {
        let after = state.lock().expect("timeline state").live.latest().after;
        if let Ok(mut stream) = backend.observe_entries(target, after).await {
            let pending = backend.pending_inputs(target).await.unwrap_or_default();
            {
                let mut state = state.lock().expect("timeline state");
                state.live.reconnect();
                for dispatch in pending {
                    state.track_pending(dispatch);
                }
                publish.send_replace(Arc::new(state.snapshot()));
            }
            while let Some(Ok(frame)) = stream.next().await {
                let completion = match &frame {
                    EntryFrame::Committed { seq, item }
                        if matches!(
                            &item.body,
                            EntryBody::Status(StatusEntry::Notice {
                                kind: NoticeKind::Completed,
                                ..
                            }) | EntryBody::Message {
                                role: MessageRole::Assistant,
                                ..
                            }
                        ) =>
                    {
                        Some((*seq, item.timestamp_ms))
                    }
                    _ => None,
                };
                let connection = {
                    let mut state = state.lock().expect("timeline state");
                    let connection = state.apply(frame);
                    publish.send_replace(Arc::new(state.snapshot()));
                    connection
                };
                if let Some((seq, timestamp)) = completion
                    && connection == EntryConnection::Live
                {
                    overview.complete_entry(target, seq, timestamp);
                }
                match connection {
                    EntryConnection::Ended | EntryConnection::ColdGap => return,
                    EntryConnection::Resyncing | EntryConnection::Disconnected => break,
                    EntryConnection::Live => retry.reset(),
                }
            }
        }
        {
            let mut state = state.lock().expect("timeline state");
            state.live.disconnect();
            publish.send_replace(Arc::new(state.snapshot()));
        }
        retry.wait().await;
    }
}

struct Folded {
    turn: TimelineTurn,
    steps: RunFoldView,
    start: Option<u64>,
    end: Option<u64>,
}

impl Folded {
    fn new(id: TurnKey) -> Self {
        Self {
            turn: TimelineTurn {
                id,
                user: None,
                work: None,
                assistant_markdown: String::new(),
                assistant_timestamp_ms: None,
                artifacts: vec![],
                checkpoint: None,
            },
            steps: RunFoldView::default(),
            start: None,
            end: None,
        }
    }

    fn apply(&mut self, item: &ProcEntry) {
        if let Some(timestamp) = item.timestamp_ms {
            self.start.get_or_insert(timestamp);
            if !matches!(
                &item.body,
                EntryBody::Message {
                    role: MessageRole::User,
                    ..
                }
            ) {
                self.end = Some(timestamp);
            }
        }
        match &item.body {
            EntryBody::Message {
                role: MessageRole::User,
                markdown,
                attachments,
            } => {
                let user = self.turn.user.get_or_insert_with(UserPromptView::default);
                append_message(&mut user.markdown, markdown);
                user.attachments.extend(attachments.iter().cloned());
                user.timestamp_ms = user.timestamp_ms.or(item.timestamp_ms);
            }
            EntryBody::Message {
                role: MessageRole::Assistant,
                markdown,
                attachments,
            } => {
                append_message(&mut self.turn.assistant_markdown, markdown);
                self.turn.assistant_timestamp_ms =
                    item.timestamp_ms.or(self.turn.assistant_timestamp_ms);
                self.turn.artifacts.extend(attachments.iter().cloned());
            }
            EntryBody::Artifact(artifact) => self.turn.artifacts.push(artifact.clone()),
            EntryBody::Checkpoint { summary, .. } => self.turn.checkpoint = Some(summary.clone()),
            _ => {
                if let Some(step) = step(&item.body) {
                    if let TimelineStep::Edited { files, .. } = &step {
                        for file in files {
                            self.steps.additions =
                                self.steps.additions.saturating_add(file.additions);
                            self.steps.deletions =
                                self.steps.deletions.saturating_add(file.deletions);
                        }
                    }
                    self.steps.steps.push(step);
                }
            }
        }
    }

    fn finish(mut self, active: Option<TurnKey>) -> TimelineTurn {
        let working = active.as_ref() == Some(&self.turn.id);
        if working {
            self.turn.work = Some(TurnWorkView::Working {
                started_ms: self.start,
                active_steps: self.steps.steps,
            });
        } else if !self.steps.steps.is_empty() {
            self.steps.duration_ms = self
                .start
                .zip(self.end)
                .and_then(|(start, end)| end.checked_sub(start));
            self.steps.step_count = self.steps.steps.len();
            self.turn.work = Some(TurnWorkView::Settled(self.steps));
        }
        self.turn
    }
}

fn append_message(text: &mut String, next: &str) {
    if !text.is_empty() && !next.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(next);
}

type FoldView = (
    Vec<TimelineTurn>,
    Option<Vec<PlanStep>>,
    Vec<InteractionPrompt>,
);

fn fold<'a>(
    committed: impl IntoIterator<Item = &'a ProcEntry>,
    provisional: &'a [ProcEntry],
    active: Option<DispatchId>,
) -> FoldView {
    let active = active.map(TurnKey::Dispatch);
    let mut provisional_by_key: BTreeMap<(&EntryKey, Option<DispatchId>), &ProcEntry> = provisional
        .iter()
        .map(|item| ((&item.key, item.dispatch_id), item))
        .collect();
    let committed: Vec<_> = committed
        .into_iter()
        .map(|item| {
            provisional_by_key
                .remove(&(&item.key, item.dispatch_id))
                .filter(|live| live.revision > item.revision)
                .unwrap_or(item)
        })
        .collect();
    let mut indices = BTreeMap::new();
    let mut turns = Vec::new();
    let mut plan = None;
    let mut interactions = Vec::new();
    let mut seen = BTreeSet::new();
    for item in committed.into_iter().chain(
        provisional
            .iter()
            .filter(|item| provisional_by_key.contains_key(&(&item.key, item.dispatch_id))),
    ) {
        let key = TurnKey::from(item);
        let index = *indices.entry(key.clone()).or_insert_with(|| {
            turns.push(Folded::new(key.clone()));
            turns.len() - 1
        });
        turns[index].apply(item);
        if let EntryBody::Plan(steps) = &item.body {
            plan = (!steps.is_empty()).then(|| steps.clone());
        }
        if let EntryBody::Interaction(prompt) = &item.body
            && active.as_ref().is_none_or(|active| active == &key)
            && seen.insert(&prompt.request_id)
        {
            interactions.push(prompt.clone());
        }
    }
    if let Some(active) = &active
        && !indices.contains_key(active)
    {
        turns.push(Folded::new(active.clone()));
    }
    let turns = turns
        .into_iter()
        .map(|turn| turn.finish(active.clone()))
        .collect();
    (turns, plan, interactions)
}

fn step(body: &EntryBody) -> Option<TimelineStep> {
    Some(match body {
        EntryBody::Reasoning { summary, detail } => TimelineStep::Thought {
            summary: summary.clone(),
            detail: detail.clone(),
        },
        EntryBody::Action(ProcAction::Explore { operations, state }) => TimelineStep::Explored {
            operations: operations.clone(),
            state: *state,
        },
        EntryBody::Action(ProcAction::FileEdit {
            files,
            state,
            unified_patch,
        }) => {
            let files = unified_patch
                .as_deref()
                .and_then(|patch| parse_unified_patch(String::new(), None, patch).ok())
                .map_or_else(
                    || files.iter().map(patch_from_file_edit).collect(),
                    |patch| patch.files,
                );
            TimelineStep::Edited {
                files,
                state: *state,
            }
        }
        EntryBody::Action(ProcAction::Command {
            label,
            command,
            state,
            exit_code,
            output_tail,
            output_artifact,
        }) => TimelineStep::Command {
            label: label.clone(),
            command: command.clone(),
            state: *state,
            exit_code: *exit_code,
            output_tail: output_tail
                .as_deref()
                .map(command_output_tail)
                .map(str::to_owned),
            output_artifact: output_artifact.clone(),
        },
        EntryBody::Action(ProcAction::ToolCall {
            name,
            state,
            summary,
        }) => TimelineStep::ToolCall {
            name: name.clone(),
            state: *state,
            summary: summary.clone(),
        },
        EntryBody::Status(StatusEntry::SubProc { instance, label }) => TimelineStep::Subagent {
            instance: *instance,
            label: label.clone(),
        },
        _ => return None,
    })
}
