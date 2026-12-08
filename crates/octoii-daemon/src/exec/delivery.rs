//! Authenticated Session inbox relay. Local turns are delivered by the mailbox.

use octoii_core::{
    CallerPrincipal, DispatchId, GateError, Operation, ProcInstance, ProcRef, SessionId,
};
use octoii_protocol::syscall::SyscallReply;

use super::{ExecContext, Result, drivers, host_error};

#[derive(Clone, Default)]
pub(super) struct DeliveryPoll {
    session: std::rc::Rc<std::cell::Cell<Option<SessionId>>>,
}

impl ExecContext {
    pub(crate) async fn enqueue_input(
        &self,
        principal: &CallerPrincipal,
        source: SessionId,
        target: &ProcRef,
        id: DispatchId,
        text: String,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.kernel
            .authorize(principal, Operation::ReadSession(source), now_ms)?;
        self.kernel
            .session(source)
            .ok_or(GateError::UnknownSession)?;
        let target = self.resolve_mailbox_target(
            principal,
            &octoii_core::ProcTarget::Ref(target.clone()),
            now_ms,
        )?;
        let effect = postcard::to_stdvec(&(source, id)).map_err(host_error)?;
        self.post_mailbox(
            principal,
            octoii_protocol::orchestration::ProcSendRequest {
                target: octoii_core::ProcTarget::Exact(target),
                body: text,
                artifacts: Vec::new(),
                steer: false,
            },
            Some(format!("dispatch/{id}")),
            Some(blake3::derive_key("octoii/v1/queued-message", &effect)),
            now_ms,
        )
        .await?;
        Ok(SyscallReply::Ack)
    }

    pub(crate) fn delivery_target(&self, instance: ProcInstance) -> Result<SessionId> {
        let proc = self.kernel.proc(instance)?;
        if proc.host != self.kernel.host()
            || !drivers::supports(&proc.driver)
            || !self
                .kernel
                .policy(instance)?
                .verified_caps
                .is_some_and(|caps| caps.structured_events)
        {
            return Err(GateError::Unsupported(
                "durable input requires a local structured Proc".into(),
            )
            .into());
        }
        if proc.state.is_terminal() || self.kernel.is_stopping(instance) {
            return Err(GateError::InvalidTransition.into());
        }
        Ok(proc.session_id)
    }

    fn delivery_eligible(&self, session: SessionId) -> std::collections::BTreeSet<ProcInstance> {
        self.kernel
            .processes()
            .filter(|proc| proc.session_id == session)
            .map(|proc| proc.instance())
            .filter(|instance| self.delivery_target(*instance).is_ok())
            .collect()
    }

    pub(crate) fn checkout_generation(&self, session: SessionId) -> Result<u64> {
        let session = self
            .kernel
            .session(session)
            .ok_or(GateError::UnknownSession)?;
        let workspace = self
            .kernel
            .workspace(session.workspace)
            .ok_or(GateError::UnknownWorkspace)?;
        if crate::platform::workspace::workspace_identity(&workspace.root).map_err(host_error)?
            != workspace.identity
        {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(workspace.generation)
    }
}

impl ExecContext {
    pub(super) async fn poll_deliveries(&mut self, now_ms: u64) {
        let next = self
            .delivery
            .session
            .get()
            .and_then(|last| {
                self.kernel
                    .sessions()
                    .map(|session| session.id)
                    .find(|id| *id > last)
            })
            .or_else(|| self.kernel.sessions().next().map(|session| session.id));
        let Some(session) = next else {
            return;
        };
        self.delivery.session.set(Some(session));
        if self.ensure_session_writer(session).is_err() {
            return;
        }
        let mut exits = Vec::new();
        let checkout_generation = self.checkout_generation(session).ok();
        let eligible = self.delivery_eligible(session);
        let kernel = self.kernel.clone();
        let health = self.session_health.observe(session);
        let workspace_fence = self.workspace_pending.clone();
        let expected = eligible.clone();
        let store = self.store.session(session);
        let current = move || {
            use octoii_protocol::rpc::SessionHealthView;
            if !matches!(*health.borrow(), SessionHealthView::Healthy { .. }) {
                return false;
            }
            let (workspace, eligible) = kernel.inspect(|core| {
                let workspace = core
                    .session(session)
                    .and_then(|row| core.workspace(row.workspace))
                    .cloned();
                let eligible = core
                    .processes()
                    .filter(|record| {
                        record.session_id == session
                            && record.host == core.host()
                            && drivers::supports(&record.driver)
                            && core.policy(record.instance()).is_ok_and(|policy| {
                                policy
                                    .verified_caps
                                    .is_some_and(|caps| caps.structured_events)
                            })
                            && !record.state.is_terminal()
                            && !core.is_stopping(record.instance())
                    })
                    .map(|record| record.instance())
                    .collect::<std::collections::BTreeSet<_>>();
                (workspace, eligible)
            });
            if eligible != expected {
                return false;
            }
            if workspace.as_ref().is_some_and(|workspace| {
                workspace_fence.current() == Some(workspace.id)
                    || workspace_fence.is_editing(workspace.id)
            }) {
                return false;
            }
            let generation = workspace.and_then(|workspace| {
                (crate::platform::workspace::workspace_identity(&workspace.root).ok()
                    == Some(workspace.identity))
                .then_some(workspace.generation)
            });
            generation == checkout_generation
        };
        let result = store
            .consume_session_inbox(checkout_generation, &eligible, current, &mut exits)
            .await;
        for exit in exits {
            match self
                .kernel
                .mutate(|tx| tx.transition(exit.instance, exit.status, exit.exited_ms))
            {
                Ok(()) => {
                    if self.changes.receiver_count() != 0
                        && let Ok(record) = self.kernel.proc(exit.instance)
                    {
                        let _ = self.changes.send(record.clone());
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, proc = %exit.instance.proc_id, "remote exit projection could not advance");
                }
            }
        }
        if let Err(error) = result {
            if !matches!(
                error,
                crate::error::DaemonError::Store(octoii_storage::StoreError::HeadConflict { .. })
            ) {
                self.session_health.failed(session, &error, now_ms);
            }
            tracing::debug!(%error, "Session Inbox could not advance");
            if self.ensure_session_writer(session).is_err() {
                return;
            }
        }
        self.poll_session_mailboxes(session, now_ms).await;
    }
}
