//! A deterministic in-memory backend for offline-independent UI development.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, Weak},
};

use futures_util::{StreamExt, stream};
use octoii_core::*;
use octoii_protocol::{
    approval::ApprovalRequest,
    attachments::ComposerAttachment,
    config_rpc::{ConfigEvent, ConfigSnapshot},
    interaction::InteractionReply,
    orchestration::{MailboxSnapshot, ProcReadReply, ProcTreeNode},
    overview::{OverviewEvent, OverviewSnapshot},
    rpc::{EntryFrame, SessionHealthView},
    settings::{ModelInfo, ModelSelection, SettingsReply, SettingsRequest},
    synced_home::{SyncedHomeReply, SyncedHomeRequest},
    syscall::{EntryPage, WorktreeDiff},
    terminal::TerminalHistory,
};
use tokio::sync::{broadcast, watch};

use crate::{
    HostError, Result,
    terminal::{TerminalPresentation, TerminalSnapshot},
};

use super::{backend::*, overview::OverviewState};

mod demo;
pub use demo::DemoIds;
mod settings;

const EVENTS: usize = 64;

#[derive(Clone)]
pub struct FixtureBackend(Arc<Fixture>);

struct Fixture {
    state: Mutex<Data>,
    overview: broadcast::Sender<OverviewEvent>,
    connectivity: watch::Sender<ConnectivityState>,
}

#[derive(Default)]
struct Data {
    view: OverviewState,
    entries: BTreeMap<ProcInstance, Tape>,
    health: BTreeMap<SessionId, watch::Sender<SessionHealthView>>,
    config: BTreeMap<Option<WorkspaceId>, watch::Sender<ConfigSnapshot>>,
    terminals: BTreeMap<ProcInstance, Terminal>,
    controls: BTreeSet<ProcInstance>,
    approvals: BTreeMap<String, ApprovalRequest>,
    inbox: VecDeque<Queued>,
    mailbox: BTreeMap<ProcInstance, Vec<MailboxEnvelope>>,
    deliveries: BTreeMap<ProcInstance, WorktreeDelivery>,
    patches: BTreeMap<ProcInstance, WorktreeDiff>,
    artifacts: BTreeMap<(SessionId, [u8; 32]), Vec<u8>>,
    settings: settings::FixtureSettings,
    models: BTreeMap<ProcInstance, ModelInfo>,
    milliseconds: u64,
    next_id: u128,
}

impl Default for FixtureBackend {
    fn default() -> Self {
        Self(Arc::new(Fixture {
            state: Mutex::new(Data {
                view: OverviewState {
                    connectivity: ConnectivityState::Live,
                    ..OverviewState::default()
                },
                milliseconds: 20_000,
                next_id: 1,
                ..Default::default()
            }),
            overview: broadcast::channel(EVENTS).0,
            connectivity: watch::channel(ConnectivityState::Live).0,
        }))
    }
}

impl FixtureBackend {
    pub fn demo() -> Self {
        let fixture = Self::default();
        demo::populate(&fixture);
        fixture
    }

    pub fn snapshot(&self) -> OverviewState {
        self.0.state.lock().expect("fixture state").view.clone()
    }

    pub fn advance_to(&self, milliseconds: u64) {
        let mut state = self.0.state.lock().expect("fixture state");
        state.milliseconds = state.milliseconds.max(milliseconds);
    }

    pub fn set_connectivity(&self, connectivity: ConnectivityState) {
        let mut state = self.0.state.lock().expect("fixture state");
        state.view.connectivity = connectivity;
        self.0.connectivity.send_replace(connectivity);
        if connectivity == ConnectivityState::Live {
            let inbox = std::mem::take(&mut state.inbox);
            for item in inbox {
                if state.proc(item.target).is_ok_and(|proc| {
                    !proc.state.is_terminal() && !super::overview::blocked(&proc.state)
                }) {
                    commit_input(self, &mut state, item);
                } else {
                    state.inbox.push_back(item);
                }
            }
        }
    }

    pub fn publish_overview(&self, event: OverviewEvent) {
        let mut state = self.0.state.lock().expect("fixture state");
        self.publish(&mut state, event);
    }

    pub fn set_proc_state(&self, target: ProcInstance, status: ProcState) -> Result<()> {
        let mut state = self.0.state.lock().expect("fixture state");
        self.transition(&mut state, target, status)
    }

    pub fn append_entry(&self, target: ProcInstance, entry: ProcEntry) -> Result<u64> {
        let mut state = self.0.state.lock().expect("fixture state");
        state.proc(target)?;
        Ok(state.tape(target).append(entry))
    }

    pub fn emit_delta(&self, target: ProcInstance, delta: EntryDelta) -> Result<()> {
        let mut state = self.0.state.lock().expect("fixture state");
        state.proc(target)?;
        let tape = state.tape(target);
        if tape.provisional.apply_live(delta.clone()) == EntryApply::Gap {
            return Err(HostError::InvalidReply);
        }
        let _ = tape.events.send(EntryFrame::Live(delta));
        Ok(())
    }

    pub fn set_active_turn(
        &self,
        target: ProcInstance,
        dispatch: Option<DispatchId>,
    ) -> Result<()> {
        let mut state = self.0.state.lock().expect("fixture state");
        state.proc(target)?;
        state.tape(target).active(dispatch);
        Ok(())
    }

    pub fn set_session_health(&self, session: SessionId, health: SessionHealthView) -> Result<()> {
        let mut state = self.0.state.lock().expect("fixture state");
        state.health(session)?.send_replace(health);
        Ok(())
    }

    pub fn set_config(&self, config: ConfigSnapshot) -> Result<()> {
        let mut state = self.0.state.lock().expect("fixture state");
        state.config(config.workspace)?.send_replace(config);
        Ok(())
    }

    pub fn present_terminal(&self, target: ProcInstance, size: PtySize, ansi: &[u8]) -> Result<()> {
        let mut state = self.0.state.lock().expect("fixture state");
        let proc = state.proc(target)?;
        let attachment = TerminalAttachment {
            target,
            session: proc.session_id,
            attachment_id: TerminalAttachmentId(1),
            attachment_gen: 1,
            owner_epoch: None,
            size,
            stream_offset: 0,
            ansi: ansi.to_vec(),
        };
        let presentation = TerminalPresentation::start(&attachment)?;
        if let Some(terminal) = state.terminals.get_mut(&target) {
            terminal.state.send_replace(presentation.snapshot());
            terminal.attachment = attachment;
        } else {
            state.terminals.insert(
                target,
                Terminal {
                    state: watch::channel(presentation.snapshot()).0,
                    attachment,
                },
            );
        }
        Ok(())
    }

    fn publish(&self, state: &mut Data, event: OverviewEvent) {
        state.view.apply(event.clone(), state.milliseconds);
        let _ = self.0.overview.send(event);
    }

    fn transition(&self, state: &mut Data, target: ProcInstance, status: ProcState) -> Result<()> {
        let mut proc = state.proc(target)?.clone();
        if status.is_terminal() {
            proc.exited_ms = Some(state.milliseconds);
        }
        proc.state = status;
        self.publish(state, OverviewEvent::ProcUpdated(Box::new(proc)));
        Ok(())
    }

    fn perform<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self, &mut Data) -> Result<T> + Send + 'static,
    ) -> HostFuture<T> {
        let fixture = self.clone();
        Box::pin(async move {
            let mut data = fixture.0.state.lock().expect("fixture state");
            work(&fixture, &mut data)
        })
    }
    fn live<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self, &mut Data) -> Result<T> + Send + 'static,
    ) -> HostFuture<T> {
        self.perform(move |fixture, state| {
            state.require_live()?;
            work(fixture, state)
        })
    }
}

impl Data {
    fn require_live(&self) -> Result<()> {
        if self.view.connectivity != ConnectivityState::Live {
            return Err(HostError::Disconnected);
        }
        Ok(())
    }

    fn proc(&self, target: ProcInstance) -> Result<&ProcRecord> {
        self.view
            .procs
            .get(&target.proc_id)
            .filter(|row| row.instance() == target)
            .ok_or(HostError::InvalidReply)
    }

    fn resolve(&self, reference: &ProcRef) -> Result<ProcInstance> {
        let host = match &reference.host {
            Some(ProcHost::Id(host)) => Some(*host),
            Some(ProcHost::Name(name)) => Some(
                self.view
                    .hosts
                    .values()
                    .find(|host| host.name.eq_ignore_ascii_case(name))
                    .ok_or(HostError::InvalidReply)?
                    .host_id,
            ),
            None => self.view.local_host,
        };
        self.view
            .procs
            .values()
            .find(|row| {
                Some(row.host) == host
                    && (row.id.to_string() == reference.handle
                        || row.display_ref == reference.handle
                        || row.name.as_deref() == Some(&reference.handle))
            })
            .map(ProcRecord::instance)
            .ok_or(HostError::InvalidReply)
    }

    fn allocate(&mut self) -> [u8; 16] {
        let id = self.next_id;
        self.next_id += 1;
        id.to_be_bytes()
    }

    fn tape(&mut self, target: ProcInstance) -> &mut Tape {
        self.entries.entry(target).or_insert_with(Tape::new)
    }

    fn health(&mut self, session: SessionId) -> Result<&watch::Sender<SessionHealthView>> {
        if !self.view.sessions.contains_key(&session) {
            return Err(HostError::InvalidReply);
        }
        Ok(self
            .health
            .entry(session)
            .or_insert_with(|| watch::channel(SessionHealthView::Healthy { lease_gen: 1 }).0))
    }

    fn config(&mut self, workspace: Option<WorkspaceId>) -> Result<&watch::Sender<ConfigSnapshot>> {
        if workspace.is_some_and(|id| !self.view.workspaces.contains_key(&id)) {
            return Err(HostError::InvalidReply);
        }
        Ok(self.config.entry(workspace).or_insert_with(|| {
            watch::channel(ConfigSnapshot {
                workspace,
                digest: [0; 32],
                effective_json: "{}".into(),
                pending: None,
            })
            .0
        }))
    }

    fn create_session(
        &mut self,
        fixture: &FixtureBackend,
        workspace: WorkspaceId,
        title: String,
    ) -> Result<SessionRecord> {
        if !self.view.workspaces.contains_key(&workspace) {
            return Err(HostError::InvalidReply);
        }
        let session = SessionRecord {
            id: SessionId(self.allocate()),
            workspace,
            title,
            created_ms: self.milliseconds,
        };
        fixture.publish(self, OverviewEvent::SessionUpdated(session.clone()));
        Ok(session)
    }

    fn spawn(
        &mut self,
        fixture: &FixtureBackend,
        session: SessionId,
        spec: SpawnRequest,
    ) -> Result<ProcRecord> {
        let workspace = self
            .view
            .sessions
            .get(&session)
            .ok_or(HostError::InvalidReply)?
            .workspace;
        let cwd = self
            .view
            .workspaces
            .get(&workspace)
            .ok_or(HostError::InvalidReply)?
            .root
            .to_string_lossy()
            .into_owned();
        let host = self.view.local_host.ok_or(HostError::InvalidReply)?;
        let id = ProcId(self.allocate());
        let proc = ProcRecord {
            id,
            instance_gen: 1,
            display_ref: format!("%{}", self.next_id),
            name: spec.name,
            session_id: session,
            kind: spec.kind,
            spawned_by: None,
            depth: 0,
            budget: spec.budget.unwrap_or_default(),
            isolation: spec.isolation,
            host,
            driver: spec.driver,
            provider_binding: None,
            account_source: spec.account_source,
            access_mode: spec.access_mode,
            work_mode: spec.work_mode,
            state: ProcState::Idle,
            cwd_hint: cwd,
            created_ms: self.milliseconds,
            exited_ms: None,
        };
        fixture.publish(self, OverviewEvent::ProcUpdated(Box::new(proc.clone())));
        if let Some(text) = spec.initial_input {
            let id = DispatchId(self.allocate());
            commit_input(
                fixture,
                self,
                Queued {
                    id,
                    target: proc.instance(),
                    text,
                    attachments: vec![],
                },
            );
        }
        Ok(proc)
    }
}

struct Tape {
    rows: Vec<(u64, ProcEntry)>,
    provisional: EntryProjection,
    active: Option<DispatchId>,
    events: broadcast::Sender<EntryFrame>,
}

impl Tape {
    fn new() -> Self {
        Self {
            rows: vec![],
            provisional: EntryProjection::default(),
            active: None,
            events: broadcast::channel(EVENTS).0,
        }
    }

    fn append(&mut self, entry: ProcEntry) -> u64 {
        let seq = self.rows.len() as u64 + 1;
        if self.active.is_some() && self.active == entry.dispatch_id {
            self.provisional.apply_committed(
                EntryPosition {
                    source_seq: seq,
                    entry_offset: 0,
                },
                entry.clone(),
            );
        }
        self.rows.push((seq, entry.clone()));
        let _ = self.events.send(EntryFrame::Committed { seq, item: entry });
        seq
    }

    fn active(&mut self, dispatch: Option<DispatchId>) {
        if self.active != dispatch {
            self.provisional = EntryProjection::default();
            self.active = dispatch;
            let _ = self.events.send(EntryFrame::ActiveTurn(dispatch));
        }
    }

    fn subscribe(&self, after: Option<u64>) -> EntryStream {
        let initial = std::iter::once(EntryFrame::ActiveTurn(self.active))
            .chain(
                self.rows
                    .iter()
                    .filter(|(seq, _)| *seq > after.unwrap_or(0))
                    .map(|(seq, item)| EntryFrame::Committed {
                        seq: *seq,
                        item: item.clone(),
                    }),
            )
            .chain(self.provisional.provisional_entries().map(|item| {
                EntryFrame::Live(EntryDelta {
                    key: item.key.clone(),
                    dispatch_id: item.dispatch_id,
                    revision: item.revision,
                    update: EntryPatch::Replace(item.body.clone()),
                })
            }))
            .collect();
        events(initial, self.events.subscribe(), EntryFrame::ResyncRequired)
    }
}

struct Queued {
    id: DispatchId,
    target: ProcInstance,
    text: String,
    attachments: Vec<ComposerAttachment>,
}

fn commit_input(fixture: &FixtureBackend, state: &mut Data, item: Queued) {
    let proc = state.view.procs[&item.target.proc_id].clone();
    let links = item
        .attachments
        .into_iter()
        .map(|item| {
            let (title, bytes) = item.into_parts();
            let content = ArtifactPointer {
                origin: proc.host,
                size: bytes.len() as u32,
                digest: *blake3::hash(&bytes).as_bytes(),
            };
            state
                .artifacts
                .insert((proc.session_id, content.digest), bytes);
            ArtifactLink {
                session_id: proc.session_id,
                title,
                content,
            }
        })
        .collect();
    let time = state.milliseconds;
    let _ = fixture.transition(state, item.target, ProcState::Running);
    let tape = state.tape(item.target);
    tape.active(Some(item.id));
    tape.append(ProcEntry {
        key: EntryKey {
            run_id: RunId(item.id.to_string()),
            entry_id: EntryId("input".into()),
        },
        dispatch_id: Some(item.id),
        revision: 1,
        timestamp_ms: Some(time),
        body: EntryBody::Message {
            role: MessageRole::User,
            markdown: item.text,
            attachments: links,
        },
    });
}

impl AppBackend for FixtureBackend {
    fn connectivity(&self) -> watch::Receiver<ConnectivityState> {
        self.0.connectivity.subscribe()
    }

    fn observe_overview(&self) -> HostFuture<OverviewFeed> {
        self.perform(|fixture, state| {
            let view = &state.view;
            let snapshot = OverviewSnapshot {
                local_host: view.local_host.ok_or(HostError::Disconnected)?,
                hosts: view.hosts.values().cloned().collect(),
                workspaces: view.workspaces.values().cloned().collect(),
                sessions: view.sessions.values().cloned().collect(),
                procs: view.procs.values().cloned().collect(),
            };
            Ok(events(
                vec![OverviewEvent::Snapshot(snapshot)],
                fixture.0.overview.subscribe(),
                OverviewEvent::ResyncRequired,
            ))
        })
    }

    fn create_session(&self, workspace: WorkspaceId, title: String) -> HostFuture<SessionRecord> {
        self.live(move |fixture, state| state.create_session(fixture, workspace, title))
    }

    fn spawn_proc(&self, session: SessionId, spec: SpawnRequest) -> HostFuture<ProcRecord> {
        self.live(move |fixture, state| state.spawn(fixture, session, spec))
    }

    fn stop_proc(&self, target: ProcRef, cascade: Cascade) -> HostFuture<Vec<ProcInstance>> {
        self.live(move |fixture, state| {
            let root = state.resolve(&target)?;
            let mut ids = vec![root];
            if cascade == Cascade::All {
                let mut index = 0;
                while index < ids.len() {
                    let parent = ids[index].proc_id;
                    let children: Vec<_> = state
                        .view
                        .procs
                        .values()
                        .filter(|row| row.spawned_by == Some(parent))
                        .map(ProcRecord::instance)
                        .filter(|row| !ids.contains(row))
                        .collect();
                    ids.extend(children);
                    index += 1;
                }
            }
            for &target in &ids {
                fixture.transition(state, target, ProcState::Exited { code: Some(0) })?;
                let _ = state.tape(target).events.send(EntryFrame::Ended);
            }
            Ok(ids)
        })
    }

    fn observe_entries(&self, target: ProcInstance, after: Option<u64>) -> HostFuture<EntryStream> {
        self.perform(move |_, state| {
            let terminal = state.proc(target)?.state.is_terminal();
            let feed = state.tape(target).subscribe(after);
            // Terminal Proc subscriptions replay their committed tail and end.
            if terminal {
                let rows: Vec<_> = state
                    .tape(target)
                    .rows
                    .iter()
                    .filter(|(seq, _)| *seq > after.unwrap_or(0))
                    .map(|(seq, item)| {
                        Ok(EntryFrame::Committed {
                            seq: *seq,
                            item: item.clone(),
                        })
                    })
                    .chain(std::iter::once(Ok(EntryFrame::Ended)))
                    .collect();
                return Ok(Box::pin(stream::iter(rows)) as EntryStream);
            }
            Ok(feed)
        })
    }

    fn read_entries_before(
        &self,
        target: ProcInstance,
        before_seq: u64,
        limit: u16,
    ) -> HostFuture<EntryPage> {
        self.perform(move |_, state| {
            state.proc(target)?;
            let rows = &state.tape(target).rows;
            let end = rows.partition_point(|(seq, _)| *seq < before_seq);
            let entries = rows[end.saturating_sub(usize::from(limit))..end].to_vec();
            Ok(EntryPage {
                entries,
                next_after: None,
                cold_gap: false,
            })
        })
    }

    fn send_message(
        &self,
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> HostFuture<SendOutcome> {
        self.perform(move |fixture, state| {
            let proc = state.proc(target)?;
            if proc.state.is_terminal() || crate::app::overview::blocked(&proc.state) {
                return Err(HostError::InvalidReply);
            }
            ComposerAttachment::validate(&attachments).map_err(|_| HostError::InvalidReply)?;
            let id = DispatchId(state.allocate());
            let input = Queued {
                id,
                target,
                text,
                attachments,
            };
            match state.view.connectivity {
                ConnectivityState::Live => {
                    commit_input(fixture, state, input);
                    Ok(SendOutcome::Live(SendReceipt::Queued))
                }
                ConnectivityState::SyncedOffline => {
                    state.inbox.push_back(input);
                    Ok(SendOutcome::QueuedOffline { dispatch_id: id })
                }
                ConnectivityState::Degraded { .. } => Err(HostError::Disconnected),
            }
        })
    }

    fn cancel_turn(&self, target: ProcInstance, dispatch: DispatchId) -> HostFuture<()> {
        self.live(move |fixture, state| {
            state.proc(target)?;
            let tape = state.tape(target);
            if tape.active != Some(dispatch) {
                return Err(HostError::InvalidReply);
            }
            tape.active(None);
            fixture.transition(state, target, ProcState::Idle)
        })
    }

    fn pending_inputs(&self, target: ProcInstance) -> HostFuture<Vec<DispatchId>> {
        self.perform(move |_, state| {
            state.proc(target)?;
            Ok(state
                .inbox
                .iter()
                .filter(|item| item.target == target)
                .map(|item| item.id)
                .collect())
        })
    }

    fn fork_session(
        &self,
        session: SessionId,
        title: String,
        spec: SpawnRequest,
    ) -> HostFuture<SessionRecord> {
        self.live(move |fixture, state| {
            let workspace = state
                .view
                .sessions
                .get(&session)
                .ok_or(HostError::InvalidReply)?
                .workspace;
            let new = state.create_session(fixture, workspace, title)?;
            state.spawn(fixture, new.id, spec)?;
            Ok(new)
        })
    }

    fn configure_proc(
        &self,
        target: ProcInstance,
        work_mode: WorkMode,
        access_mode: AccessMode,
    ) -> HostFuture<()> {
        self.live(move |fixture, state| {
            let mut record = state.proc(target)?.clone();
            record.access_mode = access_mode;
            record.work_mode = work_mode;
            fixture.publish(state, OverviewEvent::ProcUpdated(Box::new(record)));
            Ok(())
        })
    }

    fn proc_model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> HostFuture<Option<ModelInfo>> {
        self.perform(move |_, state| {
            state.proc(target)?;
            if let Some(selection) = selection {
                state.require_live()?;
                let model = state.models.entry(target).or_insert_with(|| ModelInfo {
                    selected: selection.clone(),
                    choices: state.settings.models.clone(),
                    context_percent: Some(12),
                });
                model.selected = selection;
            }
            Ok(state.models.get(&target).cloned())
        })
    }

    fn review_approval(&self, ticket: String) -> HostFuture<ApprovalRequest> {
        self.perform(move |_, state| {
            state
                .approvals
                .get(&ticket)
                .cloned()
                .ok_or(HostError::InvalidReply)
        })
    }

    fn decide_approval(&self, ticket: String, approved: bool, digest: [u8; 32]) -> HostFuture<()> {
        self.live(move |fixture, state| {
            let review = state
                .approvals
                .get(&ticket)
                .filter(|review| review.ticket.review_digest() == digest)
                .ok_or(HostError::InvalidReply)?;
            let target = review.ticket.target;
            fixture.transition(
                state,
                target,
                if approved {
                    ProcState::Running
                } else {
                    ProcState::Idle
                },
            )?;
            state.approvals.remove(&ticket);
            Ok(())
        })
    }

    fn respond_interaction(
        &self,
        request_id: String,
        response: InteractionReply,
    ) -> HostFuture<()> {
        self.live(move |fixture, state| {
            let target = state
                .view
                .procs
                .values()
                .find(|row| match (&row.state, &response) {
                    (
                        ProcState::Blocked {
                            reason: BlockReason::Question { request_id: id },
                            ..
                        },
                        InteractionReply::Text(_) | InteractionReply::Option(_),
                    )
                    | (
                        ProcState::Blocked {
                            reason: BlockReason::Secret { request_id: id },
                            ..
                        },
                        InteractionReply::Secret(_),
                    ) => id == &request_id,
                    _ => false,
                })
                .map(ProcRecord::instance)
                .ok_or(HostError::InvalidReply)?;
            drop(response);
            fixture.transition(state, target, ProcState::Running)
        })
    }

    fn observe_config(&self, workspace: Option<WorkspaceId>) -> HostFuture<ConfigStream> {
        self.perform(move |_, state| {
            Ok(Box::pin(
                watched(state.config(workspace)?.subscribe())
                    .map(|state| Ok(ConfigEvent::Snapshot(state))),
            ) as ConfigStream)
        })
    }

    fn approve_workspace_config(
        &self,
        workspace: WorkspaceId,
        digest: [u8; 32],
    ) -> HostFuture<ConfigSnapshot> {
        self.live(move |_, state| {
            let config = state.config(Some(workspace))?;
            let mut snapshot = config.borrow().clone();
            let review = snapshot
                .pending
                .take()
                .filter(|review| review.digest == digest)
                .ok_or(HostError::InvalidReply)?;
            snapshot.effective_json = review.candidate_json;
            config.send_replace(snapshot.clone());
            Ok(snapshot)
        })
    }

    fn read_artifact(&self, session: SessionId, pointer: ArtifactPointer) -> HostFuture<Vec<u8>> {
        self.perform(move |_, state| {
            state
                .artifacts
                .get(&(session, pointer.digest))
                .filter(|bytes| pointer.matches_bytes(bytes))
                .cloned()
                .ok_or(HostError::InvalidReply)
        })
    }

    fn read_mailbox(
        &self,
        target: ProcInstance,
        include_mailbox: bool,
    ) -> HostFuture<ProcReadReply> {
        self.perform(move |_, state| {
            let proc = state.proc(target)?;
            Ok(ProcReadReply {
                session: proc.session_id,
                process: ProcTreeNode::from(proc),
                summary: None,
                tail: vec![],
                artifacts: vec![],
                mailbox: include_mailbox.then(|| MailboxSnapshot {
                    owner: target,
                    envelopes: state.mailbox.get(&target).cloned().unwrap_or_default(),
                    has_more: false,
                }),
                worktree: state.deliveries.get(&target).cloned(),
            })
        })
    }

    fn read_worktree_diff(&self, target: ProcRef) -> HostFuture<WorktreeDiff> {
        self.perform(move |_, state| {
            state
                .patches
                .get(&state.resolve(&target)?)
                .cloned()
                .ok_or(HostError::InvalidReply)
        })
    }

    fn observe_session_health(&self, session: SessionId) -> HostFuture<SessionHealthStream> {
        self.perform(move |_, state| {
            Ok(
                Box::pin(watched(state.health(session)?.subscribe()).map(Ok))
                    as SessionHealthStream,
            )
        })
    }

    fn recover_session_writer(&self, session: SessionId) -> HostFuture<SessionHealthView> {
        self.live(move |_, state| {
            let health = SessionHealthView::Healthy { lease_gen: 2 };
            state.health(session)?.send_replace(health);
            Ok(health)
        })
    }

    fn observe_terminal(&self, target: ProcInstance) -> HostFuture<TerminalObserverHandle> {
        self.perform(move |_, state| {
            let terminal = state.terminals.get(&target).ok_or(HostError::Unsupported)?;
            Ok(Box::pin(watched(terminal.state.subscribe()).map(Ok)) as TerminalObserverHandle)
        })
    }

    fn control_terminal(&self, target: ProcInstance) -> HostFuture<TerminalControlHandle> {
        self.live(move |fixture, state| {
            if !state.terminals.contains_key(&target) || !state.controls.insert(target) {
                return Err(HostError::TerminalBusy);
            }
            Ok(Arc::new(FixtureControl {
                fixture: Arc::downgrade(&fixture.0),
                target,
            }) as TerminalControlHandle)
        })
    }

    fn read_terminal_history(
        &self,
        session: SessionId,
        target: ProcInstance,
        _before_line: u64,
        _limit: u16,
    ) -> HostFuture<TerminalHistory> {
        self.perform(move |_, state| {
            if state.proc(target)?.session_id != session || !state.terminals.contains_key(&target) {
                return Err(HostError::InvalidReply);
            }
            Ok(TerminalHistory {
                lines: vec![],
                next_before: None,
                truncated: false,
            })
        })
    }

    fn settings_request(&self, request: SettingsRequest) -> HostFuture<SettingsReply> {
        self.perform(move |_, state| state.setting_request(request))
    }

    fn preferences(&self) -> HostFuture<Preferences> {
        self.perform(|_, state| Ok(state.settings.preferences.clone()))
    }

    fn synced_home(&self, request: SyncedHomeRequest) -> HostFuture<SyncedHomeReply> {
        self.perform(move |_, state| {
            if matches!(
                request,
                SyncedHomeRequest::Write { .. } | SyncedHomeRequest::Delete { .. }
            ) {
                state.require_live()?;
            }
            state.settings.synced_home(
                request,
                state.view.local_host.ok_or(HostError::Disconnected)?,
                state.milliseconds,
            )
        })
    }
}

fn events<T: Clone + Send + 'static>(
    initial: Vec<T>,
    receiver: broadcast::Receiver<T>,
    resync: T,
) -> HostStream<T> {
    let live = stream::unfold(Some((receiver, resync)), |state| async move {
        let (mut receiver, resync) = state?;
        match receiver.recv().await {
            Ok(event) => Some((Ok(event), Some((receiver, resync)))),
            Err(broadcast::error::RecvError::Lagged(_)) => Some((Ok(resync), None)),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    });
    Box::pin(stream::iter(initial.into_iter().map(Ok)).chain(live))
}

fn watched<T: Clone + Send + Sync + 'static>(
    receiver: watch::Receiver<T>,
) -> impl futures_util::Stream<Item = T> + Send {
    stream::unfold((receiver, true), |(mut receiver, first)| async move {
        if !first && receiver.changed().await.is_err() {
            return None;
        }
        let value = receiver.borrow_and_update().clone();
        Some((value, (receiver, false)))
    })
}

struct Terminal {
    state: watch::Sender<TerminalSnapshot>,
    attachment: TerminalAttachment,
}

struct FixtureControl {
    fixture: Weak<Fixture>,
    target: ProcInstance,
}

impl Drop for FixtureControl {
    fn drop(&mut self) {
        if let Some(fixture) = self.fixture.upgrade() {
            fixture
                .state
                .lock()
                .expect("fixture state")
                .controls
                .remove(&self.target);
        }
    }
}

impl TerminalControl for FixtureControl {
    fn is_connected(&self) -> bool {
        self.fixture.upgrade().is_some_and(|fixture| {
            fixture
                .state
                .lock()
                .expect("fixture state")
                .proc(self.target)
                .is_ok_and(|proc| !proc.state.is_terminal())
        })
    }

    fn send_keys(&self, _keys: Vec<TerminalKey>) -> HostFuture<SendReceipt> {
        let connected = self.is_connected();
        Box::pin(async move {
            connected
                .then_some(SendReceipt::Written)
                .ok_or(HostError::Disconnected)
        })
    }

    fn resize(&self, size: PtySize) -> HostFuture<()> {
        let fixture = self.fixture.upgrade().map(FixtureBackend);
        let target = self.target;
        Box::pin(async move {
            let fixture = fixture.ok_or(HostError::Disconnected)?;
            let ansi = fixture
                .0
                .state
                .lock()
                .expect("fixture state")
                .terminals
                .get(&target)
                .ok_or(HostError::Disconnected)?
                .attachment
                .ansi
                .clone();
            fixture.present_terminal(target, size, &ansi)
        })
    }
}

#[cfg(test)]
impl FixtureBackend {
    pub(super) fn subscribers(
        &self,
        target: ProcInstance,
        session: SessionId,
        workspace: WorkspaceId,
    ) -> [usize; 4] {
        let state = self.0.state.lock().expect("fixture state");
        [
            state
                .entries
                .get(&target)
                .map_or(0, |tape| tape.events.receiver_count()),
            state
                .health
                .get(&session)
                .map_or(0, watch::Sender::receiver_count),
            state
                .config
                .get(&Some(workspace))
                .map_or(0, watch::Sender::receiver_count),
            state
                .terminals
                .get(&DemoIds::PTY_PROC)
                .map_or(0, |terminal| terminal.state.receiver_count()),
        ]
    }
}
