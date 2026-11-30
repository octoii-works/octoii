//! One local session owner per thread for both daemon and embedded callers.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};

use octoii_client::{PeerTunnelConfig, TurnOutcome};
use octoii_core::{
    agent::{AgentError, ApprovalIntent, InboxItem, propose_inbox, submit_inbox},
    catalog::{McpConfig, ThreadSummary},
    permissions::Mode,
};
use siphon_durable::Clock;
use siphon_store::{ChunkId, RefStore, ScopeId, WatchFilter};
use tokio::{
    sync::{OwnedMutexGuard, mpsc, oneshot, watch},
    task::{Id, JoinHandle},
};

use super::{Node, ThreadWork};
use crate::{
    Error, ExecutionScope, Result,
    session::{ThreadSession, expired_local_lease, inspect_work},
};

type Reply<T> = oneshot::Sender<Result<T>>;

enum Operation {
    Turn(InboxItem, Option<String>, Reply<TurnOutcome>),
    ResolveApproval(ApprovalIntent, Option<String>, Reply<TurnOutcome>),
    QueueApproval(ApprovalIntent, Reply<()>),
    Queue(InboxItem, Reply<()>),
    Configure(String, Mode, Reply<()>),
    RevertCheckpoint(u64, Reply<()>),
    Drive(Reply<()>),
    Delete(Reply<()>),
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

struct Identity {
    scope: ScopeId,
    authority: ChunkId,
    workspace: Option<String>,
}

#[derive(Default)]
struct Status {
    identity: RefCell<Option<Identity>>,
    epoch: Cell<Option<u64>>,
    wake_pending: Cell<bool>,
}

struct Session {
    requests: mpsc::Sender<Request>,
    invalidate: watch::Sender<()>,
    status: Rc<Status>,
    task: JoinHandle<()>,
}

impl Session {
    fn stop(self) -> JoinHandle<()> {
        drop(self.requests);
        drop(self.invalidate);
        self.task
    }
}

#[derive(Default)]
pub(super) struct Sessions {
    active: RefCell<BTreeMap<String, Session>>,
    stopped: Cell<bool>,
}

impl Sessions {
    async fn connect(
        &self,
        node: &Rc<Node>,
        summary: &ThreadSummary,
    ) -> Result<mpsc::Sender<Request>> {
        if self.stopped.get() {
            return Err(Error::RuntimeStopped);
        }
        let thread = summary.id.as_str();
        let stale = {
            let mut entries = self.active.borrow_mut();
            if let Some(session) = entries.get(thread)
                && !session.requests.is_closed()
                && session
                    .status
                    .identity
                    .borrow()
                    .as_ref()
                    .is_none_or(|identity| {
                        identity.scope == summary.scope_id
                            && node.profile.roster_stamp(identity.scope).ok()
                                == Some(identity.authority)
                    })
            {
                return Ok(session.requests.clone());
            }
            entries.remove(thread)
        };
        if let Some(stale) = stale {
            join_session(stale.stop()).await;
        }
        if self.stopped.get() {
            return Err(Error::RuntimeStopped);
        }
        let (requests, incoming) = mpsc::channel(1);
        let (invalidate, changes) = watch::channel(());
        let status = Rc::new(Status::default());
        let task = tokio::task::spawn_local(Box::pin(serve(
            Rc::downgrade(node),
            summary.clone(),
            incoming,
            changes,
            status.clone(),
        )));
        self.active.borrow_mut().insert(
            thread.to_owned(),
            Session {
                requests: requests.clone(),
                invalidate,
                status,
                task,
            },
        );
        Ok(requests)
    }

    fn remove(&self, thread: &str, task: Id) {
        let mut entries = self.active.borrow_mut();
        if entries
            .get(thread)
            .is_some_and(|session| session.task.id() == task)
        {
            entries.remove(thread);
        }
    }

    pub(super) fn epoch(&self, scope: ScopeId) -> Option<u64> {
        self.active
            .borrow()
            .get(&hex::encode(scope.0))?
            .status
            .epoch
            .get()
    }

    pub(super) fn invalidate(&self, workspace: Option<&str>) {
        for session in self.active.borrow().values() {
            if workspace.is_none_or(|workspace| {
                session
                    .status
                    .identity
                    .borrow()
                    .as_ref()
                    .is_none_or(|identity| identity.workspace.as_deref() == Some(workspace))
            }) {
                session.invalidate.send_replace(());
            }
        }
    }
}

async fn join_session(task: JoinHandle<()>) {
    if let Err(error) = task.await {
        tracing::warn!(%error, "thread session stopped");
    }
}

impl Node {
    async fn request<T>(
        self: &Rc<Self>,
        thread: &str,
        turn: OwnedMutexGuard<()>,
        operation: impl FnOnce(Reply<T>) -> Operation,
    ) -> Result<T> {
        let summary = self.profile.thread(thread).await?;
        let (reply, answer) = oneshot::channel();
        let mut request = Request {
            turn,
            operation: operation(reply),
        };
        loop {
            let requests = self.sessions.connect(self, &summary).await?;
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
        self.require_hub(hub)?;
        if self.propose_approval(thread, &intent).await? {
            return Ok(TurnOutcome::Queued);
        }
        let turn = self.turn_gate(thread).lock_owned().await;
        self.request(thread, turn, |reply| {
            Operation::ResolveApproval(intent, reviewer, reply)
        })
        .await
    }

    pub async fn queue_approval(
        self: &Rc<Self>,
        thread: &str,
        intent: ApprovalIntent,
    ) -> Result<()> {
        if self.propose_approval(thread, &intent).await? {
            return Ok(());
        }
        let turn = self.turn_gate(thread).lock_owned().await;
        self.request(thread, turn, |reply| {
            Operation::QueueApproval(intent, reply)
        })
        .await?;
        self.wake_after_turn(thread);
        Ok(())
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
            self.wake_after_turn(thread);
        }
        Ok(())
    }

    fn wake_after_turn(self: &Rc<Self>, thread: &str) {
        let status = self
            .sessions
            .active
            .borrow()
            .get(thread)
            .map(|entry| entry.status.clone());
        if status
            .as_ref()
            .is_some_and(|status| status.wake_pending.replace(true))
        {
            return;
        }
        let gate = self.turn_gate(thread);
        let thread = thread.to_owned();
        let node = Rc::downgrade(self);
        tokio::task::spawn_local(async move {
            let turn = gate.lock_owned().await;
            if let Some(status) = status {
                status.wake_pending.set(false);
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
                    .map_err(|_| siphon_durable::DurableError::LeaseUnavailable)?;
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
        if octoii_ai::catalogue::split_reference(&model).is_none() {
            return Err(Error::UnknownModel(model));
        }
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

    pub async fn set_secret(&self, name: &str, value: String) -> Result<()> {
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

    pub async fn close_sessions(&self) {
        self.sessions.stopped.set(true);
        let tasks: Vec<_> = self
            .sessions
            .active
            .take()
            .into_values()
            .map(Session::stop)
            .collect();
        for task in tasks {
            join_session(task).await;
        }
    }
}

async fn serve(
    node: Weak<Node>,
    summary: ThreadSummary,
    mut incoming: mpsc::Receiver<Request>,
    mut changes: watch::Receiver<()>,
    status: Rc<Status>,
) {
    let thread = summary.id.clone();
    if let Some(request) = incoming.recv().await {
        serve_open(
            &node,
            summary,
            request,
            &mut incoming,
            &mut changes,
            &status,
        )
        .await;
    }
    if let Some(node) = node.upgrade() {
        node.sessions.remove(&thread, tokio::task::id());
    }
}

async fn serve_open(
    node: &Weak<Node>,
    summary: ThreadSummary,
    mut request: Request,
    incoming: &mut mpsc::Receiver<Request>,
    changes: &mut watch::Receiver<()>,
    status: &Status,
) {
    let Some(owner) = node.upgrade() else {
        return request.operation.reject(Error::RuntimeStopped);
    };
    let open = match owner.open_summary(summary).await {
        Ok(open) => open,
        Err(error) => return request.operation.reject(error),
    };
    status.identity.replace(Some(Identity {
        scope: open.scope.id(),
        authority: open.authority,
        workspace: open.summary.workspace_id.clone(),
    }));
    let lease = owner.config.lease;
    let clock = owner.profile.clock();
    let thread = &open.summary.id;
    drop(owner);
    let mut session = ThreadSession::new(&open, clock, lease);
    loop {
        let Some(node) = node.upgrade() else {
            request.operation.reject(Error::RuntimeStopped);
            break;
        };
        let Request { turn, operation } = request;
        let deleted = Box::pin(execute(&node, &mut session, operation)).await;
        status.epoch.set(session.epoch());
        drop(node);
        drop(turn);
        if deleted {
            break;
        }
        let idle = tokio::time::sleep(Duration::from_millis(lease.get()));
        tokio::pin!(idle);
        let next = loop {
            tokio::select! {
                biased;
                changed = changes.changed() => {
                    if changed.is_err() { break None }
                    session.close().await;
                    continue;
                }
                request = incoming.recv() => break request,
                () = &mut idle => {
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
            }
        };
        let Some(next) = next else { break };
        request = next;
    }
    session.close().await;
}

async fn execute(node: &Rc<Node>, session: &mut ThreadSession<'_>, operation: Operation) -> bool {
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
            let _ = done.send(result);
        }
        Operation::Queue(item, done) => {
            let result = async {
                session.prepare(node, default()).await?;
                session.queue(node, &item).await
            }
            .await;
            let _ = done.send(result);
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
            let _ = done.send(result);
        }
        Operation::QueueApproval(intent, done) => {
            let result = async {
                session.prepare(node, default()).await?;
                session.stage_approval(node, intent).await.map(|_| ())
            }
            .await;
            let _ = done.send(result);
        }
        Operation::Configure(model, mode, done) => {
            let _ = done.send(session.configure(node, model, mode).await);
        }
        Operation::RevertCheckpoint(turn_id, done) => {
            let result = async {
                session.prepare(node, default()).await?;
                session.revert_checkpoint(turn_id).await
            }
            .await;
            let _ = done.send(result);
        }
        Operation::Drive(done) => {
            let result = async {
                let scope = session.scope();
                let id = scope.id();
                let work = inspect_work(scope, node.profile.clock().now_ms()).await?;
                if node.worker_demand(id, &work, session.epoch()) == ThreadWork::Ready {
                    session.prepare(node, default()).await?;
                    session.drive(node).await?;
                    node.pending_proposals.borrow_mut().remove(&id);
                }
                Ok(())
            }
            .await;
            let _ = done.send(result);
        }
        Operation::Delete(done) => {
            let result = async {
                session.prepare(node, default()).await?;
                session.delete(node).await
            }
            .await;
            let deleted = result.is_ok();
            if deleted {
                session.close().await;
            }
            let _ = done.send(result);
            return deleted;
        }
    }
    false
}
