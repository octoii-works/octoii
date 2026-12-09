//! Session-scoped commands, process trees, and pending operator actions.

use std::{collections::BTreeMap, sync::Arc};

use futures_util::StreamExt;
use octoii_core::{
    BlockReason, ProcHost, ProcId, ProcInstance, ProcKind, ProcRecord, ProcRef, ProcState,
    SessionId, SessionRecord, WorkspaceId, WorktreeDelivery,
};
use octoii_protocol::{
    approval::ApprovalRequest,
    config_rpc::{ConfigSnapshot, WorkspaceConfigReview},
    interaction::InteractionReply,
    orchestration::ProcReadReply,
    rpc::SessionHealthView,
};
use tokio::sync::watch;

use crate::{HostError, HostRuntime, Result, runtime::AbortOnDrop};

use super::{
    AppBackend, OverviewStore, Retry, SettingsStore,
    diff::{PatchDocument, parse_unified_patch},
    overview::{OverviewState, running},
    timeline::TimelineSnapshot,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionSnapshot {
    pub session: Option<SessionRecord>,
    pub procs: Vec<ProcRecord>,
    pub health: Option<SessionHealthView>,
    pub workspace_review: Option<WorkspaceConfigReview>,
    reviews: BTreeMap<String, (ProcInstance, [u8; 32])>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcTreeView {
    pub roots: Vec<ProcId>,
    pub nodes: BTreeMap<ProcId, ProcTreeNode>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcTreeNode {
    pub record: ProcRecord,
    pub children: Vec<ProcId>,
    pub depth: u8,
    pub is_autonomous_child: bool,
}

fn autonomous(record: &ProcRecord) -> bool {
    record.kind == ProcKind::Agent && record.spawned_by.is_some()
}

impl SessionSnapshot {
    pub fn proc_tree(&self) -> ProcTreeView {
        let mut children = BTreeMap::<_, Vec<_>>::new();
        let mut roots = Vec::new();
        let records: BTreeMap<_, _> = self.procs.iter().map(|row| (row.id, row)).collect();
        for record in records.values() {
            let parent = record.spawned_by.and_then(|id| records.get(&id));
            if let Some(parent) = parent.filter(|parent| parent.depth < record.depth) {
                children.entry(parent.id).or_default().push(record.id);
            } else {
                roots.push(record.id);
            }
        }
        let nodes = records
            .into_iter()
            .map(|(id, record)| {
                (
                    id,
                    ProcTreeNode {
                        record: record.clone(),
                        depth: record.depth,
                        is_autonomous_child: autonomous(record),
                        children: children.remove(&id).unwrap_or_default(),
                    },
                )
            })
            .collect();
        ProcTreeView { roots, nodes }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActionDockSnapshot {
    pub sticky_plan: Option<PlanSummary>,
    pub child_approvals: Vec<ChildApprovalItem>,
    pub prompts: Vec<DockPrompt>,
    pub read_only_subproc: Option<SubProcBarInfo>,
}

impl ActionDockSnapshot {
    pub fn page(&self, index: usize) -> Option<&DockPrompt> {
        self.prompts.get(index)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlanSummary {
    pub current: Option<String>,
    pub completed: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChildApprovalItem {
    pub target: ProcInstance,
    pub reason: BlockReason,
    pub summary: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubProcBarInfo {
    pub target: ProcInstance,
    pub parent: ProcId,
    pub state: ProcState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DockPrompt {
    pub kind: DockPromptKind,
    pub summary: String,
    pub review_digest: Option<[u8; 32]>,
    pub requires_biometrics: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DockPromptKind {
    Approval { ticket: String },
    WorkspaceConfigReview { workspace: WorkspaceId },
    Question { request_id: String },
    SecretRequest { request_id: String },
}

pub fn project_action_dock(
    session: &SessionSnapshot,
    focus: Option<ProcInstance>,
    timeline: Option<&TimelineSnapshot>,
    requires_biometrics: bool,
) -> ActionDockSnapshot {
    use octoii_core::ExecState;
    let focused = session
        .procs
        .iter()
        .find(|row| Some(row.instance()) == focus);
    let timeline =
        timeline.filter(|timeline| focused.is_some_and(|row| row.instance() == timeline.target));
    let mut dock = ActionDockSnapshot {
        sticky_plan: timeline
            .and_then(|timeline| timeline.latest_plan.as_ref())
            .map(|steps| PlanSummary {
                current: steps
                    .iter()
                    .find(|step| step.state == ExecState::Running)
                    .or_else(|| steps.iter().find(|step| step.state == ExecState::Pending))
                    .map(|step| step.label.clone()),
                completed: steps
                    .iter()
                    .filter(|step| step.state == ExecState::Completed)
                    .count(),
                total: steps.len(),
            }),
        ..ActionDockSnapshot::default()
    };
    for record in &session.procs {
        let ProcState::Blocked { reason, summary } = &record.state else {
            continue;
        };
        let target = record.instance();
        if Some(target) != focus {
            if record.spawned_by.is_some() {
                dock.child_approvals.push(ChildApprovalItem {
                    target,
                    reason: reason.clone(),
                    summary: summary.clone(),
                });
            }
            continue;
        }
        let (kind, request_id, review_digest) = match reason {
            BlockReason::Approval { approval_id } => (
                DockPromptKind::Approval {
                    ticket: approval_id.clone(),
                },
                approval_id,
                session
                    .reviews
                    .get(approval_id)
                    .filter(|(reviewed, _)| *reviewed == target)
                    .map(|(_, digest)| *digest),
            ),
            BlockReason::Question { request_id } => (
                DockPromptKind::Question {
                    request_id: request_id.clone(),
                },
                request_id,
                None,
            ),
            BlockReason::Secret { request_id } => (
                DockPromptKind::SecretRequest {
                    request_id: request_id.clone(),
                },
                request_id,
                None,
            ),
            _ => continue,
        };
        let summary = timeline
            .and_then(|timeline| {
                timeline
                    .interactions
                    .iter()
                    .find(|prompt| &prompt.request_id == request_id)
            })
            .map_or_else(|| summary.clone(), |prompt| prompt.summary.clone());
        dock.prompts.push(DockPrompt {
            kind,
            summary,
            review_digest,
            requires_biometrics,
        });
    }
    if let Some(review) = session.workspace_review.as_ref().filter(|review| {
        session
            .session
            .as_ref()
            .is_some_and(|row| row.workspace == review.workspace)
    }) {
        dock.prompts.push(DockPrompt {
            kind: DockPromptKind::WorkspaceConfigReview {
                workspace: review.workspace,
            },
            summary: "Review workspace configuration".into(),
            review_digest: Some(review.digest),
            requires_biometrics,
        });
    }
    if let Some(record) = focused
        && let Some(parent) = record.spawned_by
        && autonomous(record)
        && running(&record.state)
    {
        dock.read_only_subproc = Some(SubProcBarInfo {
            target: record.instance(),
            parent,
            state: record.state.clone(),
        });
    }
    dock
}

pub struct SessionHandle {
    id: SessionId,
    backend: Arc<dyn AppBackend>,
    overview: Arc<OverviewStore>,
    settings: Arc<SettingsStore>,
    state: watch::Sender<SessionSnapshot>,
    _task: AbortOnDrop,
    _runtime: Arc<HostRuntime>,
}

impl SessionHandle {
    pub(super) fn start(
        id: SessionId,
        runtime: Arc<HostRuntime>,
        backend: Arc<dyn AppBackend>,
        overview: Arc<OverviewStore>,
        settings: Arc<SettingsStore>,
    ) -> Self {
        let source = overview.subscribe();
        let state = watch::channel(view(id, &source.borrow())).0;
        let task = {
            let health = backend.clone();
            let preferences = settings.clone();
            let state = state.clone();
            let scope = source.clone();
            runtime.handle().spawn(async move {
                let _ = tokio::join!(
                    follow_overview(id, source, &state),
                    follow_health(id, health, &state),
                    follow_config(id, &preferences, scope, &state),
                    preferences.preferences(),
                );
            })
        };
        Self {
            id,
            backend,
            overview,
            settings,
            state,
            _task: AbortOnDrop(task.abort_handle()),
            _runtime: runtime,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<SessionSnapshot> {
        self.state.subscribe()
    }

    pub fn action_dock(
        &self,
        focus: Option<ProcInstance>,
        timeline: Option<&TimelineSnapshot>,
    ) -> ActionDockSnapshot {
        project_action_dock(
            &self.state.borrow(),
            focus,
            timeline,
            self.settings.requires_biometrics(),
        )
    }

    pub async fn recover_writer(&self) -> Result<SessionHealthView> {
        let health = self.backend.recover_session_writer(self.id).await?;
        self.state.send_modify(|state| state.health = Some(health));
        Ok(health)
    }

    pub async fn read_mailbox(
        &self,
        target: ProcInstance,
        include_mailbox: bool,
    ) -> Result<ProcReadReply> {
        if !self
            .state
            .borrow()
            .procs
            .iter()
            .any(|proc| proc.instance() == target)
        {
            return Err(HostError::InvalidReply);
        }
        let reply = self.backend.read_mailbox(target, include_mailbox).await?;
        if reply.session != self.id || reply.process.instance != target {
            return Err(HostError::InvalidReply);
        }
        if let Some(delivery) = &reply.worktree {
            self.record_delivery(delivery);
        }
        if let Some(mailbox) = &reply.mailbox {
            for envelope in &mailbox.envelopes {
                use octoii_core::{EnvelopeKind, SystemEvent};
                if let EnvelopeKind::System {
                    event:
                        SystemEvent::ChildExited {
                            delivery: Some(delivery),
                            ..
                        },
                } = &envelope.kind
                {
                    self.record_delivery(delivery);
                }
            }
        }
        Ok(reply)
    }

    fn record_delivery(&self, delivery: &WorktreeDelivery) {
        if let Some(link) = delivery
            .patch_artifact
            .as_ref()
            .filter(|link| link.is_valid_for(self.id))
        {
            self.overview.record_worktree(self.id, link.content.digest);
        }
    }

    pub async fn read_worktree_diff(&self, target: ProcRef) -> Result<PatchDocument> {
        let reference = {
            let overview = self.overview.subscribe();
            let overview = overview.borrow();
            let host = match &target.host {
                Some(ProcHost::Id(id)) => Some(*id),
                Some(ProcHost::Name(name)) => Some(
                    overview
                        .hosts
                        .values()
                        .find(|host| host.name.eq_ignore_ascii_case(name))
                        .ok_or(HostError::InvalidReply)?
                        .host_id,
                ),
                None => overview.local_host,
            };
            let record = overview
                .procs
                .values()
                .find(|row| {
                    row.session_id == self.id
                        && host.is_none_or(|host| host == row.host)
                        && (row.id.to_string() == target.handle
                            || row.display_ref == target.handle
                            || row.name.as_deref() == Some(&target.handle))
                })
                .ok_or(HostError::InvalidReply)?;
            ProcRef {
                host: Some(ProcHost::Id(record.host)),
                handle: record.id.to_string(),
            }
        };
        let patch = self.backend.read_worktree_diff(reference).await?;
        let document = parse_unified_patch(patch.base, None, &patch.patch)?;
        if !document.files.is_empty() {
            self.overview
                .record_worktree(self.id, *blake3::hash(patch.patch.as_bytes()).as_bytes());
        }
        Ok(document)
    }

    pub async fn read_delivery_patch(&self, delivery: &WorktreeDelivery) -> Result<PatchDocument> {
        let artifact = delivery
            .patch_artifact
            .as_ref()
            .filter(|link| link.is_valid_for(self.id))
            .ok_or(HostError::InvalidReply)?;
        let bytes = self
            .backend
            .read_artifact(self.id, artifact.content)
            .await?;
        if !artifact.content.matches_bytes(&bytes) {
            return Err(HostError::InvalidReply);
        }
        let patch = std::str::from_utf8(&bytes).map_err(|_| HostError::InvalidPatch)?;
        let document = parse_unified_patch(
            delivery.base_commit.clone(),
            Some(delivery.branch.clone()),
            patch,
        )?;
        self.record_delivery(delivery);
        Ok(document)
    }

    pub async fn review_approval(&self, ticket: String) -> Result<ApprovalRequest> {
        let request = self.backend.review_approval(ticket.clone()).await?;
        let target = request.ticket.target;
        if request.ticket.session != self.id
            || !request.matches_ticket()
            || !self
                .state
                .borrow()
                .procs
                .iter()
                .any(|row| row.instance() == target)
        {
            return Err(HostError::InvalidReply);
        }
        self.state.send_modify(|state| {
            state
                .reviews
                .insert(ticket, (target, request.ticket.review_digest()));
        });
        Ok(request)
    }

    pub async fn decide_approval(
        &self,
        ticket: String,
        approved: bool,
        digest: [u8; 32],
    ) -> Result<()> {
        if self
            .state
            .borrow()
            .reviews
            .get(&ticket)
            .is_none_or(|(_, reviewed)| *reviewed != digest)
        {
            return Err(HostError::InvalidReply);
        }
        self.backend
            .decide_approval(ticket.clone(), approved, digest)
            .await?;
        self.state.send_modify(|state| {
            state.reviews.remove(&ticket);
        });
        Ok(())
    }

    pub async fn respond_interaction(
        &self,
        request_id: String,
        response: InteractionReply,
    ) -> Result<()> {
        let matches_scope = self.state.borrow().procs.iter().any(|proc| {
            matches!(&proc.state, ProcState::Blocked { reason: BlockReason::Question { request_id: id } | BlockReason::Secret { request_id: id }, .. } if id == &request_id)
        });
        if !matches_scope {
            return Err(HostError::InvalidReply);
        }
        self.backend.respond_interaction(request_id, response).await
    }

    pub async fn approve_workspace_config(&self, digest: [u8; 32]) -> Result<ConfigSnapshot> {
        let workspace = self
            .state
            .borrow()
            .workspace_review
            .as_ref()
            .filter(|review| review.digest == digest)
            .map(|review| review.workspace)
            .ok_or(HostError::InvalidReply)?;
        self.backend
            .approve_workspace_config(workspace, digest)
            .await
    }
}

fn view(id: SessionId, state: &OverviewState) -> SessionSnapshot {
    SessionSnapshot {
        session: state.sessions.get(&id).cloned(),
        procs: state
            .procs
            .values()
            .filter(|row| row.session_id == id)
            .cloned()
            .collect(),
        ..SessionSnapshot::default()
    }
}

async fn follow_overview(
    id: SessionId,
    mut source: watch::Receiver<OverviewState>,
    state: &watch::Sender<SessionSnapshot>,
) {
    loop {
        let next = view(id, &source.borrow_and_update());
        state.send_if_modified(|state| {
            if next.session == state.session && next.procs == state.procs {
                return false;
            }
            if state.workspace_review.as_ref().is_some_and(|review| {
                Some(review.workspace) != next.session.as_ref().map(|row| row.workspace)
            }) {
                state.workspace_review = None;
            }
            state.session = next.session;
            state.procs = next.procs;
            state.reviews.retain(|id, (target, _)| {
                state
                    .procs
                    .iter()
                    .any(|row| row.instance() == *target && row.state.blocked_ticket() == Some(id))
            });
            true
        });
        if source.changed().await.is_err() {
            break;
        }
    }
}

async fn follow_health(
    id: SessionId,
    backend: Arc<dyn AppBackend>,
    state: &watch::Sender<SessionSnapshot>,
) {
    let mut retry = Retry::default();
    loop {
        if let Ok(mut feed) = backend.observe_session_health(id).await {
            while let Some(Ok(health)) = feed.next().await {
                retry.reset();
                state.send_modify(|state| state.health = Some(health));
            }
        }
        state.send_modify(|state| state.health = None);
        retry.wait().await;
    }
}

async fn follow_config(
    id: SessionId,
    settings: &SettingsStore,
    mut source: watch::Receiver<OverviewState>,
    state: &watch::Sender<SessionSnapshot>,
) {
    loop {
        let workspace = source
            .borrow_and_update()
            .sessions
            .get(&id)
            .map(|row| row.workspace);
        let Some(workspace) = workspace else {
            if source.changed().await.is_err() {
                return;
            }
            continue;
        };
        let owner = settings.workspace_review(workspace);
        let mut reviews = owner.state.clone();
        loop {
            let review = reviews.borrow_and_update().clone();
            state.send_if_modified(|state| {
                if state
                    .session
                    .as_ref()
                    .is_some_and(|row| row.workspace != workspace)
                    || state.workspace_review == review
                {
                    return false;
                }
                state.workspace_review = review;
                true
            });
            tokio::select! {
                result = reviews.changed() => {
                    if result.is_err() { return; }
                }
                result = source.changed() => {
                    if result.is_err() { return; }
                    if source.borrow_and_update().sessions.get(&id).is_none_or(|row| row.workspace != workspace) { break; }
                }
            }
        }
    }
}
