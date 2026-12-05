//! One local session owner per thread for both daemon and embedded callers.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};

use crate::profile::native_target_profile;
use octoii_client::{PeerTunnelConfig, TurnOutcome};
use octoii_core::{
    agent::{AgentError, ApprovalIntent, InboxItem, propose_inbox, submit_inbox},
    catalog::{McpConfig, ThreadSummary},
    permissions::Mode,
};
use siphon_node::{
    AlarmRecord, LeaseState, NearTimerKind, NearTimerPrecision, NodeHost, NodeScheduler,
    Notification, SchedulerTimingConfig, ScopeSlot, ScopeState, TickBudget,
};
use siphon_store::{AuthVerifier, ChunkId, Lease, Permission, RefStore, ScopeId, WatchFilter};
use tokio::sync::{OwnedMutexGuard, mpsc, oneshot, watch};

use super::{Node, ScheduleChanges, ThreadWork};
use crate::{
    Error, ExecutionScope, Result,
    approval::ApprovalSubmission,
    history::{ArchiveWork, ThreadArchive},
    session::{ThreadSession, expired_local_lease, inspect_work},
};

const ARCHIVE_IDLE_DELAY: Duration = Duration::from_millis(250);

/// Cancellation token for a near deadline scheduled by the resident host.
#[derive(Clone, Copy)]
pub struct NearTimer(siphon::kernel::timing_wheel::TimerId);

type Reply<T> = oneshot::Sender<Result<T>>;

enum Operation {
    Turn(InboxItem, Option<String>, Reply<TurnOutcome>),
    ResolveApproval(ApprovalSubmission, Option<String>, Reply<TurnOutcome>),
    QueueApproval(ApprovalSubmission, Reply<()>),
    Queue(InboxItem, Reply<()>),
    Configure(String, Mode, Reply<()>),
    RevertCheckpoint(u64, Reply<()>),
    Drive(Reply<()>),
    Delete(Reply<()>),
}

enum Completed {
    Turn(Reply<TurnOutcome>, Result<TurnOutcome>),
    Command(Reply<()>, Result<()>),
    Deleted(Reply<()>),
}

impl Completed {
    fn reply(self) {
        match self {
            Self::Turn(done, result) => {
                let _ = done.send(result);
            }
            Self::Command(done, result) => {
                let _ = done.send(result);
            }
            Self::Deleted(done) => {
                let _ = done.send(Ok(()));
            }
        }
    }
}

impl Operation {
    fn reject(self, error: Error) {
        match self {
            Self::Turn(_, _, done) | Self::ResolveApproval(_, _, done) => {
                let _ = done.send(Err(error));
            }
            Self::Queue(_, done)
            | Self::QueueApproval(_, done)
            | Self::Configure(_, _, done)
            | Self::RevertCheckpoint(_, done)
            | Self::Drive(done)
            | Self::Delete(done) => {
                let _ = done.send(Err(error));
            }
        }
    }
}

struct Request {
    // Ownership outlives the request future if the caller disconnects.
    turn: OwnedMutexGuard<()>,
    operation: Operation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Refresh,
    Stop,
}

struct Session {
    requests: mpsc::Sender<Request>,
    control: watch::Sender<Control>,
    closed: watch::Receiver<()>,
    authority: ChunkId,
    workspace: Option<String>,
    owns_lease: bool,
    wake_pending: Rc<Cell<bool>>,
}

struct Host {
    scopes: NodeHost<Session>,
    scheduler: NodeScheduler,
    // NodeHost addresses engines by slot. Only live actors receive control messages.
    active: BTreeSet<ScopeSlot>,
    scheduled: BTreeSet<ScopeId>,
}

impl Host {
    fn new(now_ms: u64) -> Self {
        Self {
            scopes: NodeHost::new(),
            scheduler: NodeScheduler::with_config(
                now_ms,
                native_target_profile().scheduler_config(),
            ),
            active: BTreeSet::new(),
            scheduled: BTreeSet::new(),
        }
    }

    fn register(&mut self, scope: ScopeId, now_ms: u64) -> Result<ScopeSlot> {
        Ok(self
            .scheduler
            .register_scope(&mut self.scopes, scope, now_ms)?)
    }

    fn stop(&mut self, slot: ScopeSlot, now_ms: u64) -> Result<watch::Receiver<()>> {
        let core = self
            .scopes
            .core(slot)
            .ok_or(siphon_node::HostError::UnknownScope)?;
        if core.state() == ScopeState::Active {
            self.scopes.begin_drain(slot, now_ms)?;
        }
        let session = self
            .scopes
            .engine(slot)
            .ok_or(siphon_node::HostError::UnknownScope)?;
        session.control.send_replace(Control::Stop);
        Ok(session.closed.clone())
    }

    fn retire(&mut self, slot: ScopeSlot, now_ms: u64) -> Result<()> {
        let core = self
            .scopes
            .core(slot)
            .ok_or(siphon_node::HostError::UnknownScope)?;
        if core.state() == ScopeState::Active {
            self.scopes.begin_drain(slot, now_ms)?;
        }
        self.scopes.finish_drain(slot, now_ms)?;
        self.active.remove(&slot);
        self.remove_unscheduled(slot, now_ms)
    }

    fn remove_unscheduled(&mut self, slot: ScopeSlot, now_ms: u64) -> Result<()> {
        let Some(core) = self.scopes.core(slot) else {
            return Ok(());
        };
        if self.scheduled.contains(&core.scope_id()) {
            return Ok(());
        }
        if core.state() == ScopeState::Warm {
            self.scopes.cancel_warm(slot, now_ms)?;
        }
        if self
            .scopes
            .core(slot)
            .is_some_and(|core| core.state() == ScopeState::Cold)
        {
            self.scheduler.unregister_scope(&mut self.scopes, slot)?;
        }
        Ok(())
    }
}

pub(super) struct Sessions {
    host: RefCell<Host>,
}

impl Sessions {
    pub(super) fn new(now_ms: u64) -> Self {
        Self {
            host: RefCell::new(Host::new(now_ms)),
        }
    }

    async fn connect(
        &self,
        node: &Rc<Node>,
        summary: &ThreadSummary,
    ) -> Result<mpsc::Sender<Request>> {
        let now = || node.profile.clock().now_ms();
        let scope = summary.scope_id;
        loop {
            if !node.supervisor.accepts_new_work() {
                return Err(Error::RuntimeStopped);
            }
            let authority = node.profile.roster_stamp(scope)?;
            let closed = {
                let mut host = self.host.borrow_mut();
                let slot = host.register(scope, now())?;
                let core = host.scopes.core(slot).expect("registered scope");
                if let Some(session) = host.scopes.engine(slot) {
                    if core.state() == ScopeState::Active
                        && !session.requests.is_closed()
                        && session.authority == authority
                    {
                        return Ok(session.requests.clone());
                    }
                    host.stop(slot, now())?
                } else {
                    if core.state() == ScopeState::Cold {
                        host.scopes.warm(slot, now())?;
                    }
                    host.scopes
                        .update_roster(slot, *authority.0.first_chunk().unwrap())?;
                    let (requests, incoming) = mpsc::channel(1);
                    let (control, controls) = watch::channel(Control::Refresh);
                    let (complete, closed) = watch::channel(());
                    host.scopes.activate(
                        slot,
                        Session {
                            requests: requests.clone(),
                            control,
                            closed,
                            authority,
                            workspace: summary.workspace_id.clone(),
                            owns_lease: false,
                            wake_pending: Rc::default(),
                        },
                        now(),
                    )?;
                    host.active.insert(slot);
                    let lifetime = SessionLifetime {
                        node: Rc::downgrade(node),
                        slot,
                        _complete: complete,
                    };
                    tokio::task::spawn_local(Box::pin(serve(
                        lifetime,
                        summary.clone(),
                        incoming,
                        controls,
                    )));
                    return Ok(requests);
                }
            };
            closed_on_exit(closed).await;
        }
    }

    pub(super) fn epoch(&self, scope: ScopeId) -> Option<u64> {
        let host = self.host.borrow();
        let slot = host.scopes.slot(scope)?;
        let core = host.scopes.core(slot)?;
        (core.state() == ScopeState::Active && host.scopes.engine(slot)?.owns_lease)
            .then(|| core.lease().epoch)
    }

    fn publish_lease(&self, slot: ScopeSlot, lease: Option<Lease>, now_ms: u64) -> Result<()> {
        let mut host = self.host.borrow_mut();
        if let Some(lease) = lease {
            host.scopes.update_lease(
                slot,
                LeaseState {
                    epoch: lease.epoch,
                    expires_ms: lease.expires_at.physical_ms,
                },
                now_ms,
            )?;
        } else {
            host.scopes.touch(slot, now_ms)?;
        }
        host.scopes
            .engine_mut(slot)
            .expect("active session")
            .owns_lease = lease.is_some();
        Ok(())
    }

    pub(super) fn invalidate(&self, workspace: Option<&str>) {
        let host = self.host.borrow();
        for slot in &host.active {
            let session = host.scopes.engine(*slot).expect("tracked session");
            if workspace.is_none_or(|workspace| session.workspace.as_deref() == Some(workspace))
                && host.scopes.core(*slot).expect("tracked scope").state() == ScopeState::Active
            {
                session.control.send_replace(Control::Refresh);
            }
        }
    }

    fn wake_pending(&self, scope: ScopeId) -> Option<Rc<Cell<bool>>> {
        let host = self.host.borrow();
        let slot = host.scopes.slot(scope)?;
        Some(host.scopes.engine(slot)?.wake_pending.clone())
    }
}

struct SessionLifetime {
    node: Weak<Node>,
    slot: ScopeSlot,
    _complete: watch::Sender<()>,
}

impl Drop for SessionLifetime {
    fn drop(&mut self) {
        if let Some(node) = self.node.upgrade()
            && let Err(error) = node
                .sessions
                .host
                .borrow_mut()
                .retire(self.slot, node.profile.clock().now_ms())
        {
            tracing::error!(%error, "could not retire scope session");
        }
    }
}

async fn closed_on_exit(mut closed: watch::Receiver<()>) {
    let _ = closed.changed().await;
}

impl Node {
    async fn request<T>(
        self: &Rc<Self>,
        thread: &str,
        turn: OwnedMutexGuard<()>,
        operation: impl FnOnce(Reply<T>) -> Operation,
    ) -> Result<T> {
        let summary = self.profile.thread(thread).await?;
        self.request_in(&summary, turn, operation).await
    }

    async fn request_in<T>(
        self: &Rc<Self>,
        summary: &ThreadSummary,
        turn: OwnedMutexGuard<()>,
        operation: impl FnOnce(Reply<T>) -> Operation,
    ) -> Result<T> {
        let (reply, answer) = oneshot::channel();
        let mut request = Request {
            turn,
            operation: operation(reply),
        };
        loop {
            let requests = self.sessions.connect(self, summary).await?;
            match requests.send(request).await {
                Ok(()) => break,
                Err(returned) => request = returned.0,
            }
        }
        answer.await.map_err(|_| Error::RuntimeStopped)?
    }

    pub async fn submit(self: &Rc<Self>, thread: &str, item: InboxItem) -> Result<TurnOutcome> {
        self.submit_with_options(thread, item, None, None).await
    }

    pub async fn submit_with_options(
        self: &Rc<Self>,
        thread: &str,
        item: InboxItem,
        hub: Option<&str>,
        reviewer: Option<String>,
    ) -> Result<TurnOutcome> {
        self.require_hub(hub)?;
        let Ok(turn) = self.turn_gate(thread).try_lock_owned() else {
            self.queue(thread, &item).await?;
            return Ok(TurnOutcome::Queued);
        };
        self.request(thread, turn, |reply| Operation::Turn(item, reviewer, reply))
            .await
    }

    fn require_hub(&self, hub: Option<&str>) -> Result<()> {
        if let Some(endpoint) = hub {
            let requested = crate::sync_client(endpoint)?;
            if !self
                .hub
                .as_ref()
                .is_some_and(|hub| hub.same_endpoint(&requested))
            {
                return Err(Error::InvalidService(
                    "chat --hub must match the resident daemon's --sync coordinator",
                ));
            }
        }
        Ok(())
    }

    pub async fn resolve_approval(
        self: &Rc<Self>,
        thread: &str,
        intent: ApprovalIntent,
        hub: Option<&str>,
        reviewer: Option<String>,
    ) -> Result<TurnOutcome> {
        self.resolve_approval_submission(thread, intent.into(), hub, reviewer)
            .await
    }

    pub(crate) async fn resolve_approval_submission(
        self: &Rc<Self>,
        thread: &str,
        approval: ApprovalSubmission,
        hub: Option<&str>,
        reviewer: Option<String>,
    ) -> Result<TurnOutcome> {
        self.require_hub(hub)?;
        if self.propose_approval(thread, &approval).await? {
            return Ok(TurnOutcome::Queued);
        }
        let gate = self.turn_gate(thread);
        let turn = match gate.clone().try_lock_owned() {
            Ok(turn) => turn,
            Err(_) => {
                if self
                    .try_submit_concurrent_approval(thread, &approval)
                    .await?
                {
                    return Ok(TurnOutcome::Queued);
                }
                gate.lock_owned().await
            }
        };
        self.request(thread, turn, |reply| {
            Operation::ResolveApproval(approval, reviewer, reply)
        })
        .await
    }

    pub async fn queue_approval(
        self: &Rc<Self>,
        thread: &str,
        intent: ApprovalIntent,
    ) -> Result<()> {
        self.queue_approval_submission(thread, intent.into()).await
    }

    pub(crate) async fn queue_approval_submission(
        self: &Rc<Self>,
        thread: &str,
        approval: ApprovalSubmission,
    ) -> Result<()> {
        if self.propose_approval(thread, &approval).await? {
            return Ok(());
        }
        let gate = self.turn_gate(thread);
        let turn = match gate.clone().try_lock_owned() {
            Ok(turn) => turn,
            Err(_) => {
                if self
                    .try_submit_concurrent_approval(thread, &approval)
                    .await?
                {
                    return Ok(());
                }
                gate.lock_owned().await
            }
        };
        let summary = self.profile.thread(thread).await?;
        self.request_in(&summary, turn, |reply| {
            Operation::QueueApproval(approval, reply)
        })
        .await?;
        self.wake_after_turn(&summary);
        Ok(())
    }

    async fn try_submit_concurrent_approval(
        self: &Rc<Self>,
        thread: &str,
        approval: &ApprovalSubmission,
    ) -> Result<bool> {
        let summary = self.profile.thread(thread).await?;
        let scope = self
            .profile
            .execution_scope(summary.scope_id, self.hub.as_ref())?;
        let reader = scope.reader();
        let snapshot = reader.snapshot().await?;
        let Some(lease) = snapshot
            .head()
            .and_then(|head| head.lease)
            .filter(|lease| lease.expires_at.physical_ms > self.profile.clock().now_ms())
        else {
            return Ok(false);
        };
        let item = crate::approval::sign_approval(
            &self.profile,
            &scope,
            &snapshot,
            lease.epoch,
            approval,
            self.hub_client(),
        )
        .await?;
        approval.require_current(scope.id())?;
        submit_inbox(&scope, self.profile.timestamp(), &item).await?;
        self.wake_after_turn(&summary);
        Ok(true)
    }

    pub async fn queue(self: &Rc<Self>, thread: &str, item: &InboxItem) -> Result<()> {
        let busy = self.turn_gate(thread).try_lock().is_err();
        let summary = self.profile.thread(thread).await?;
        let mirror = self.profile.scope(summary.scope_id)?;
        if propose_inbox(&mirror, self.profile.timestamp(), item)
            .await?
            .is_some()
        {
            return Ok(());
        }
        if let Some(hub) = &self.hub {
            let scope = self.profile.execution_scope(summary.scope_id, Some(hub))?;
            self.publish_input(thread, &scope, item).await?;
        } else {
            self.publish_input(thread, &mirror, item).await?;
        }
        if busy || matches!(item, InboxItem::QueuedMessage(_)) {
            self.wake_after_turn(&summary);
        }
        Ok(())
    }

    fn wake_after_turn(self: &Rc<Self>, summary: &ThreadSummary) {
        let pending = self.sessions.wake_pending(summary.scope_id);
        if pending
            .as_ref()
            .is_some_and(|pending| pending.replace(true))
        {
            return;
        }
        let gate = self.turn_gate(&summary.id);
        let thread = summary.id.clone();
        let node = Rc::downgrade(self);
        tokio::task::spawn_local(async move {
            let turn = gate.lock_owned().await;
            if let Some(pending) = pending {
                pending.set(false);
            }
            if let Some(node) = node.upgrade()
                && let Err(error) = node.request(&thread, turn, Operation::Drive).await
                && !matches!(error, Error::RuntimeStopped | Error::UnknownThread(_))
            {
                tracing::warn!(%thread, %error, "could not resume committed inbox work");
            }
        });
    }

    async fn publish_input<R: RefStore>(
        self: &Rc<Self>,
        thread: &str,
        scope: &ExecutionScope<R>,
        item: &InboxItem,
    ) -> Result<()> {
        let mut refs = scope
            .reader()
            .refs()
            .watch_refs(WatchFilter::Scope(scope.id()));
        loop {
            match submit_inbox(scope, self.profile.timestamp(), item).await {
                Ok(_) => return Ok(()),
                Err(error) if expired_local_lease(scope, self.profile.clock(), &error).await? => {}
                Err(error) => return Err(error.into()),
            }
            // A same-owner expired epoch can't admit a canonical inbox commit.
            // Retry as soon as the active owner claims an epoch, without waiting for its effects.
            tokio::select! {
                turn = self.turn_gate(thread).lock_owned() => {
                    return self.request(thread, turn, |reply| Operation::Queue(item.clone(), reply)).await;
                }
                changed = refs.recv() => {
                    changed.ok_or(Error::RuntimeStopped)?;
                }
            }
        }
    }

    pub async fn deliver_signal(
        self: &Rc<Self>,
        signal: siphon_durable::RoutedSignal,
    ) -> Result<()> {
        match self
            .profile
            .route_signal(signal.clone(), self.hub.as_ref())
            .await
        {
            Err(Error::Agent(error)) => {
                let scope = self.profile.scope(signal.target)?;
                if !expired_local_lease(&scope, self.profile.clock(), &error).await? {
                    return Err(error.into());
                }
                let thread = hex::encode(signal.target.0);
                // An outbox flush may already own a source turn. Never wait on a second gate.
                let turn = self
                    .turn_gate(&thread)
                    .try_lock_owned()
                    .map_err(|_| Error::from(error))?;
                let item =
                    InboxItem::Signal(octoii_core::agent::InboxSignal::from_routed(&signal)?);
                self.request(&thread, turn, |reply| Operation::Queue(item, reply))
                    .await
            }
            result => result,
        }
    }

    pub async fn configure_thread(
        self: &Rc<Self>,
        thread: &str,
        model: String,
        mode: Mode,
    ) -> Result<()> {
        let turn = self.turn_gate(thread).try_lock_owned().map_err(|_| {
            Error::InvalidService("finish the running turn before changing its setup")
        })?;
        self.request(thread, turn, |reply| {
            Operation::Configure(model, mode, reply)
        })
        .await
    }

    pub async fn delete_thread(self: &Rc<Self>, thread: &str) -> Result<()> {
        let gate = self.turn_gate(thread);
        let turn = match Arc::clone(&gate).try_lock_owned() {
            Ok(turn) => turn,
            Err(_) => {
                self.queue(thread, &InboxItem::DiscardThread).await?;
                gate.lock_owned().await
            }
        };
        self.request(thread, turn, Operation::Delete).await?;
        self.forget_live(thread);
        Ok(())
    }

    pub async fn revert_thread_checkpoint(
        self: &Rc<Self>,
        thread: &str,
        turn_id: u64,
    ) -> Result<()> {
        let turn = self
            .turn_gate(thread)
            .try_lock_owned()
            .map_err(|_| AgentError::RevertRequiresIdle)?;
        self.request(thread, turn, |reply| {
            Operation::RevertCheckpoint(turn_id, reply)
        })
        .await
    }

    pub async fn fork_thread(
        self: &Rc<Self>,
        source_thread: &str,
        at_seq: Option<u64>,
    ) -> Result<String> {
        let source = self.profile.thread(source_thread).await?;
        let scope = self.profile.scope(source.scope_id)?;
        let snapshot = scope.reader().snapshot().await?;
        let head = siphon_durable::ReadScopeCx::at(scope.reader(), &snapshot)
            .event_cursor()
            .await?;
        let source_seq = at_seq.unwrap_or(head).min(head);
        let mut child_meta = self.profile.thread_metadata(source.scope_id).await?;
        child_meta.title = format!(
            "Fork of {}",
            child_meta.title.chars().take(120).collect::<String>()
        );
        child_meta.lineage = octoii_core::schema::ThreadLineage::Fork {
            source: source.id,
            source_seq,
        };
        child_meta.audience = octoii_core::schema::Audience::Root;
        child_meta.driver_binding = octoii_core::driver::DriverBinding::OctoiiNative;
        let handoff = octoii_core::handoff::Handoff {
            narrative: "Forked from source thread for parallel exploration.".into(),
            source_thread: std::num::NonZeroU64::new(source_seq).map(|seq| {
                octoii_core::handoff::ThreadCursor {
                    scope_id: source.scope_id,
                    seq,
                }
            }),
            anchors: Vec::new(),
            output_schema: None,
        };
        let summary = self
            .profile
            .publish_thread(child_meta, Some(&handoff))
            .await?;
        Ok(summary.id)
    }

    pub async fn retry_turn(self: &Rc<Self>, thread: &str, turn_id: u64) -> Result<()> {
        let summary = self.profile.thread(thread).await?;
        let scope = self.profile.scope(summary.scope_id)?;
        let snapshot = scope.reader().snapshot().await?;
        let (_, raw) = siphon_durable::ReadScopeCx::at(scope.reader(), &snapshot)
            .read_events_range(turn_id..=turn_id)
            .await?
            .pop()
            .ok_or(Error::InvalidService("turn event not found"))?;
        let event: octoii_core::agent::ThreadEvent = octoii_core::schema::decode(raw.as_ref())?;
        let octoii_core::agent::ThreadEvent::UserMessage {
            parts,
            active_view,
            sender_device,
        } = event
        else {
            return Err(Error::InvalidService(
                "retry target must be a user message turn",
            ));
        };
        self.revert_thread_checkpoint(thread, turn_id).await?;
        self.submit_with_options(
            thread,
            octoii_core::agent::InboxItem::SubmitMessage(octoii_core::agent::UserMessage {
                parts,
                active_view,
                sender_device,
            }),
            None,
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn run_pending_thread(self: &Rc<Self>, thread: &str) -> Result<()> {
        let scope = self.profile.thread(thread).await?.scope_id;
        let gate = self.turn_gate(thread);
        loop {
            // Wait for an active turn to publish its epoch without holding the gate during inspection.
            drop(gate.lock().await);
            let work = self.inspect_thread_work(scope).await?;
            if self.worker_demand(scope, &work, self.sessions.epoch(scope)) != ThreadWork::Ready {
                return Ok(());
            }
            if let Ok(turn) = Arc::clone(&gate).try_lock_owned() {
                return self.request(thread, turn, Operation::Drive).await;
            }
        }
    }

    pub async fn set_secret(
        &self,
        name: &str,
        value: octoii_core::secrets::Redacted<String>,
    ) -> Result<()> {
        self.profile.set_secret(name, value).await?;
        self.sessions.invalidate(None);
        Ok(())
    }

    pub async fn set_mcp(&self, name: &str, config: &McpConfig) -> Result<()> {
        self.profile.set_mcp(name, config).await?;
        self.sessions.invalidate(None);
        Ok(())
    }

    pub async fn remove_mcp(&self, name: &str) -> Result<()> {
        self.profile.remove_mcp(name).await?;
        self.sessions.invalidate(None);
        Ok(())
    }

    pub async fn set_remote_workspace(
        &self,
        workspace: &str,
        config: PeerTunnelConfig,
    ) -> Result<()> {
        self.profile.set_remote_workspace(workspace, config).await?;
        self.sessions.invalidate(Some(workspace));
        Ok(())
    }

    pub fn refresh_scheduled_scopes(&self, current: BTreeSet<ScopeId>) -> Result<ScheduleChanges> {
        let now = self.profile.clock().now_ms();
        let mut host = self.sessions.host.borrow_mut();
        let added: Vec<_> = current.difference(&host.scheduled).copied().collect();
        let removed: Vec<_> = host
            .scheduled
            .difference(&current)
            .filter_map(|scope| host.scopes.slot(*scope))
            .collect();
        for scope in &added {
            host.register(*scope, now)?;
        }
        host.scheduled = current;
        for slot in &removed {
            host.remove_unscheduled(*slot, now)?;
        }
        Ok(ScheduleChanges { added, removed })
    }

    pub fn scheduled_slot(&self, scope: ScopeId) -> Option<ScopeSlot> {
        let host = self.sessions.host.borrow();
        host.scheduled
            .contains(&scope)
            .then(|| host.scopes.slot(scope))
            .flatten()
    }

    pub fn index_scheduled_alarm(&self, record: AlarmRecord) -> Result<()> {
        let Host {
            scheduler, scopes, ..
        } = &mut *self.sessions.host.borrow_mut();
        let Some(slot) = scopes.slot(record.scope) else {
            return Ok(());
        };
        if record.next_at_ms.is_some()
            || scopes
                .core(slot)
                .and_then(|core| core.next_alarm_ms())
                .is_some()
        {
            scheduler.set_alarm(scopes, record)?;
        }
        Ok(())
    }

    pub fn notify_scheduled_scope(&self, scope: ScopeId, notification: Notification) -> Result<()> {
        if let Some(slot) = self.scheduled_slot(scope) {
            let Host {
                scheduler, scopes, ..
            } = &mut *self.sessions.host.borrow_mut();
            scheduler.notify(scopes, slot, notification)?;
        }
        Ok(())
    }

    pub fn schedule_near(
        &self,
        slot: ScopeSlot,
        kind: NearTimerKind,
        at_ms: u64,
        precision: NearTimerPrecision,
    ) -> Result<NearTimer> {
        let Host {
            scheduler, scopes, ..
        } = &mut *self.sessions.host.borrow_mut();
        Ok(NearTimer(
            scheduler.schedule_near(scopes, slot, kind, at_ms, precision)?,
        ))
    }

    pub fn cancel_near(&self, timer: NearTimer) {
        self.sessions
            .host
            .borrow_mut()
            .scheduler
            .cancel_near(timer.0);
    }

    pub fn next_scheduled_alarm(&self) -> Option<u64> {
        self.sessions.host.borrow_mut().scheduler.next_alarm_ms()
    }

    pub fn has_scheduled_work(&self) -> bool {
        self.sessions.host.borrow().scheduler.is_ready()
    }

    pub fn scheduler_timing(&self) -> SchedulerTimingConfig {
        self.sessions.host.borrow().scheduler.timing_config()
    }

    pub fn take_scheduled_work(&self, now_ms: u64) -> Result<Vec<ScopeId>> {
        let mut host = self.sessions.host.borrow_mut();
        const DISPATCHES: usize = 32;
        let budget = TickBudget {
            dispatches: DISPATCHES,
            ..TickBudget::default()
        };
        let mut scheduled = Vec::with_capacity(DISPATCHES);
        let mut retire = Vec::new();
        {
            let Host {
                scheduler,
                scopes,
                scheduled: enrolled,
                ..
            } = &mut *host;
            let mut tick = scheduler.begin_tick(scopes, now_ms, budget)?;
            let mut batch = tick.dispatch::<_, DISPATCHES>(scopes)?;
            for dispatch in batch.jobs_mut() {
                let slot = dispatch.work().slot;
                let scope = scopes
                    .core(slot)
                    .expect("scheduler returned live slot")
                    .scope_id();
                if enrolled.contains(&scope) {
                    scheduled.push(scope);
                } else {
                    retire.push(slot);
                }
                dispatch.complete();
            }
        }
        for slot in retire {
            host.remove_unscheduled(slot, now_ms)?;
        }
        Ok(scheduled)
    }

    pub fn settle_scheduled_scope(&self, slot: ScopeSlot) -> Result<()> {
        let mut host = self.sessions.host.borrow_mut();
        if host
            .scopes
            .core(slot)
            .is_some_and(|core| core.state() == ScopeState::Warm)
        {
            host.scopes
                .cancel_warm(slot, self.profile.clock().now_ms())?;
        }
        Ok(())
    }

    pub async fn close_sessions(&self) {
        self.supervisor.begin_drain();
        let closed = {
            let mut host = self.sessions.host.borrow_mut();
            let active = host.active.iter().copied().collect::<Vec<_>>();
            active
                .into_iter()
                .filter_map(
                    |slot| match host.stop(slot, self.profile.clock().now_ms()) {
                        Ok(closed) => Some(closed),
                        Err(error) => {
                            tracing::error!(%error, "could not stop scope session");
                            None
                        }
                    },
                )
                .collect::<Vec<_>>()
        };
        for session in closed {
            closed_on_exit(session).await;
        }
    }
}

async fn serve(
    lifetime: SessionLifetime,
    summary: ThreadSummary,
    mut incoming: mpsc::Receiver<Request>,
    mut controls: watch::Receiver<Control>,
) {
    let Some(mut request) = incoming.recv().await else {
        return;
    };
    let Some(owner) = lifetime.node.upgrade() else {
        return request.operation.reject(Error::RuntimeStopped);
    };
    let open = match owner.open_summary(summary).await {
        Ok(open) => open,
        Err(error) => return request.operation.reject(error),
    };
    let lease = owner.config.lease;
    let clock = owner.profile.clock();
    let thread = &open.summary.id;
    drop(owner);
    let mut session = ThreadSession::new(&open, clock, lease);
    let mut history = ThreadArchive::default();
    loop {
        let Some(node) = lifetime.node.upgrade() else {
            request.operation.reject(Error::RuntimeStopped);
            break;
        };
        let Request { turn, operation } = request;
        let completed = Box::pin(execute(&node, &mut session, operation)).await;
        if matches!(completed, Completed::Deleted(_)) {
            completed.reply();
            break;
        }
        let lease_state = match owned_lease(&node, open.scope.id(), session.epoch()).await {
            Ok(lease) => lease,
            Err(error) => {
                tracing::warn!(%thread, %error, "could not verify scope lease");
                None
            }
        };
        if let Err(error) = node
            .sessions
            .publish_lease(lifetime.slot, lease_state, clock.now_ms())
        {
            tracing::error!(%thread, %error, "could not publish scope lease");
        }
        drop(node);
        drop(turn);
        completed.reply();
        let lease_check = Duration::from_millis((lease.get() / 3).max(1));
        let idle = tokio::time::sleep(lease_check);
        tokio::pin!(idle);
        let archive = tokio::time::sleep(ARCHIVE_IDLE_DELAY);
        tokio::pin!(archive);
        let mut archive_epoch = lease_state.map(|lease| lease.epoch);
        let next = loop {
            tokio::select! {
                biased;
                changed = controls.changed() => {
                    if changed.is_err() || *controls.borrow_and_update() == Control::Stop { break None }
                    session.close().await;
                    continue;
                }
                request = incoming.recv() => break request,
                () = &mut idle => {
                    match session.renew_provider_interaction().await {
                        Ok(true) => {
                            idle.as_mut().reset(tokio::time::Instant::now() + lease_check);
                            continue;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(%thread, %error, "provider interaction lost its execution lease");
                            session.close().await;
                        }
                    }
                    match session.lease_expires_at().await {
                        Ok(Some(expires)) if expires > clock.now_ms() => {
                            let wait = Duration::from_millis(expires.saturating_sub(clock.now_ms()));
                            idle.as_mut().reset(tokio::time::Instant::now() + wait);
                            continue;
                        }
                        Ok(_) => {},
                        Err(error) => {
                            tracing::warn!(%thread, %error, "could not verify idle lease");
                        }
                    }
                    // A request may arrive while the lease snapshot is being inspected.
                    if let Ok(request) = incoming.try_recv() {
                        break Some(request);
                    }
                    incoming.close();
                    break incoming.recv().await;
                }
                () = &mut archive, if archive_epoch.is_some() => {
                    // The idle session owns the existing lease and yields to foreground
                    // requests between segments. Direct inbox writers can race the CAS.
                    let result = async {
                        let reader = open.scope.reader();
                        let mirrored = reader.chunks().get_ref(open.scope.id()).await?;
                        let snapshot = reader.snapshot_at(mirrored).await?;
                        history.step(
                            &*open.scope,
                            &snapshot,
                            archive_epoch.expect("enabled archive timer"),
                            &clock,
                        ).await
                    };
                    match Box::pin(result).await {
                        Ok(ArchiveWork::Pending) => {}
                        Ok(ArchiveWork::Idle) => archive_epoch = None,
                        Err(error) => {
                            tracing::warn!(%thread, %error, "could not archive thread events");
                            archive_epoch = None;
                        }
                    }
                    archive.as_mut().reset(tokio::time::Instant::now() + ARCHIVE_IDLE_DELAY);
                }
            }
        };
        let Some(next) = next else { break };
        request = next;
    }
    session.close().await;
}

async fn owned_lease(node: &Node, scope: ScopeId, epoch: Option<u64>) -> Result<Option<Lease>> {
    let Some(epoch) = epoch else { return Ok(None) };
    let catalog = node.profile.catalog();
    let Some(head) = catalog.reader().refs().get_ref(scope).await? else {
        return Ok(None);
    };
    let lease = head
        .lease
        .filter(|lease| lease.epoch == epoch && lease.owner == node.profile.device_id());
    if lease.is_some() {
        node.profile.scope_authority(scope)?.verifier.verify_head(
            scope,
            &head,
            Permission::Write,
        )?;
    }
    Ok(lease)
}

async fn execute(
    node: &Rc<Node>,
    session: &mut ThreadSession<'_>,
    operation: Operation,
) -> Completed {
    let default = || node.config.reviewer_model.clone();
    match operation {
        Operation::Turn(item, reviewer, done) => {
            let result = async {
                session.prepare(node, reviewer.or_else(default)).await?;
                session.submit(node, item).await
            }
            .await;
            if matches!(result, Ok(TurnOutcome::Complete(_))) {
                node.pending_proposals
                    .borrow_mut()
                    .remove(&session.scope().id());
            }
            Completed::Turn(done, result)
        }
        Operation::Queue(item, done) => {
            let result = async {
                session.prepare(node, default()).await?;
                session.queue(node, &item).await
            }
            .await;
            Completed::Command(done, result)
        }
        Operation::ResolveApproval(intent, reviewer, done) => {
            let result = async {
                session.prepare(node, reviewer.or_else(default)).await?;
                match session.stage_approval(node, intent).await? {
                    Some(cursor) => session.finish_turn(node, cursor).await,
                    None => Ok(TurnOutcome::Queued),
                }
            }
            .await;
            Completed::Turn(done, result)
        }
        Operation::QueueApproval(intent, done) => {
            let result = async {
                session.prepare(node, default()).await?;
                session.stage_approval(node, intent).await.map(|_| ())
            }
            .await;
            Completed::Command(done, result)
        }
        Operation::Configure(model, mode, done) => {
            Completed::Command(done, session.configure(node, model, mode).await)
        }
        Operation::RevertCheckpoint(turn_id, done) => {
            let result = async {
                session.prepare(node, default()).await?;
                session.revert_checkpoint(turn_id).await
            }
            .await;
            Completed::Command(done, result)
        }
        Operation::Drive(done) => {
            let result = async {
                let scope = session.scope();
                let id = scope.id();
                let work = inspect_work(
                    scope,
                    node.profile.clock().now_ms(),
                    &siphon::kernel::NoopMetrics,
                )
                .await?;
                if node.worker_demand(id, &work, session.epoch()) == ThreadWork::Ready {
                    session.prepare(node, default()).await?;
                    session.drive(node).await?;
                    node.pending_proposals.borrow_mut().remove(&id);
                }
                Ok(())
            }
            .await;
            Completed::Command(done, result)
        }
        Operation::Delete(done) => {
            let result = async {
                session.prepare(node, default()).await?;
                session.delete(node).await
            }
            .await;
            if result.is_ok() {
                session.close().await;
                Completed::Deleted(done)
            } else {
                Completed::Command(done, result)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_a_scope_clears_its_timers_and_mailbox() {
        let mut host = Host::new(0);
        let scope = ScopeId([1; 16]);
        let slot = host.register(scope, 0).unwrap();
        host.scheduler
            .notify(&host.scopes, slot, Notification::Interactive)
            .unwrap();
        host.scheduler
            .schedule_near(
                &host.scopes,
                slot,
                NearTimerKind::Retry,
                10,
                NearTimerPrecision::Exact,
            )
            .unwrap();

        host.remove_unscheduled(slot, 0).unwrap();
        host.register(ScopeId([2; 16]), 1).unwrap();
        assert!(host.scopes.slot(scope).is_none());
        assert!(!host.scheduler.is_ready());
        siphon_node::verify_node_invariants(&host.scopes, &host.scheduler).unwrap();
    }
}
