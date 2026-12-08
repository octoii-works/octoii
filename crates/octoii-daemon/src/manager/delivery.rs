use std::collections::BTreeMap;

use bytes::Bytes;
use octoii_storage::{
    Alarm, OutboxMessage,
    keys::{ALARM_PREFIX, OUTBOX_PREFIX, READY_DELIVERY_PREFIX, StoreKey},
};
use {
    octoii_core::{
        CallerPrincipal, DispatchId, GateError, Operation, ProcInstance, ProcRef, ProcState,
        SessionId,
    },
    octoii_protocol::syscall::SyscallReply,
};

use super::{LockedState, Result, State, StructuredProc, drivers, host_error};
use crate::state::{QueuedInput, decode};

const WAKE_INPUT: &str =
    "The scheduled wake for this process fired. Continue the work associated with the wake.";

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Queue {
    Alarms,
    Outbox,
    Ready,
}

impl Queue {
    fn prefix(self) -> &'static [u8] {
        match self {
            Self::Alarms => ALARM_PREFIX,
            Self::Outbox => OUTBOX_PREFIX,
            Self::Ready => READY_DELIVERY_PREFIX,
        }
    }

    fn id(self, key: &[u8]) -> Option<[u8; 16]> {
        match (self, StoreKey::decode(key)) {
            (Self::Alarms, Some(StoreKey::Alarm(id)))
            | (Self::Outbox, Some(StoreKey::Outbox(id)))
            | (Self::Ready, Some(StoreKey::ReadyDelivery(id))) => Some(id),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct DeliveryPoll {
    session: Option<SessionId>,
    after: BTreeMap<(SessionId, Queue), Bytes>,
}

impl State {
    pub(super) async fn enqueue_input(
        &self,
        principal: &CallerPrincipal,
        source: SessionId,
        target: &ProcRef,
        id: DispatchId,
        text: String,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_writer()?;
        self.kernel
            .authorize(principal, Operation::ReadSession(source), now_ms)?;
        self.kernel
            .session(source)
            .ok_or(GateError::UnknownSession)?;
        let target = self.resolve(principal, target, Operation::SendProc, now_ms)?;
        let destination = self.delivery_target(target)?;
        self.ensure_session_writer(source)?;
        self.ensure_session_writer(destination)?;
        if source == destination {
            return Err(
                GateError::InvalidRequest("queued input requires two Sessions".into()).into(),
            );
        }
        if text.is_empty() || text.len() > drivers::MAX_PROMPT_BYTES {
            return Err(GateError::InvalidRequest(
                "queued input is empty or exceeds its budget".into(),
            )
            .into());
        }
        let message = message(
            id,
            source,
            destination,
            QueuedInput {
                target,
                text: Some(text),
            },
        )?;
        self.store.enqueue_input(&message).await?;
        Ok(SyscallReply::Ack)
    }

    pub(super) fn delivery_target(&self, instance: ProcInstance) -> Result<SessionId> {
        let proc = self.kernel.proc(instance)?;
        if proc.host != self.kernel.host() || !drivers::supports(&proc.driver) {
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
            .map(octoii_core::ProcRecord::instance)
            .filter(|instance| self.delivery_target(*instance).is_ok())
            .collect()
    }

    pub(super) fn checkout_generation(&self, session: SessionId) -> Result<u64> {
        let session = self
            .kernel
            .session(session)
            .ok_or(GateError::UnknownSession)?;
        let workspace = self
            .kernel
            .workspace(session.workspace)
            .ok_or(GateError::UnknownWorkspace)?;
        if super::pty::workspace_identity(&workspace.root).map_err(host_error)?
            != workspace.identity
        {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(workspace.generation)
    }
}

impl LockedState<'_> {
    pub(super) async fn poll_deliveries(&mut self, now_ms: u64) {
        let next = self
            .delivery
            .session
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
        self.delivery.session = Some(session);
        if self.ensure_session_writer(session).is_err() {
            return;
        }
        let mut exits = Vec::new();
        let checkout_generation = self.checkout_generation(session).ok();
        let eligible = self.delivery_eligible(session);
        let state = self.state;
        let result = match self.store.prepare_session_store(session) {
            Ok(store) => {
                self.unlocked(store.consume_session_inbox(
                    checkout_generation,
                    &eligible,
                    async || {
                        let state = state.lock().await;
                        state.ensure_session_writer(session).is_ok()
                            && state.checkout_generation(session).ok() == checkout_generation
                            && state.delivery_eligible(session) == eligible
                    },
                    &mut exits,
                ))
                .await
            }
            Err(error) => Err(error),
        };
        for exit in exits {
            match self
                .kernel
                .transition(exit.instance, exit.status, exit.exited_ms)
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
        if let Err(error) = self.poll_schedules(session, now_ms).await {
            tracing::debug!(%error, "Session schedules could not advance");
        }
        for queue in [Queue::Alarms, Queue::Outbox, Queue::Ready] {
            if let Err(error) = self.poll_queue(session, queue, now_ms).await {
                self.session_health.failed(session, &error, now_ms);
                tracing::debug!(%error, "Proc delivery queue could not advance");
                if self.ensure_session_writer(session).is_err() {
                    break;
                }
            }
        }
    }
    async fn poll_queue(&mut self, session: SessionId, queue: Queue, now_ms: u64) -> Result<()> {
        let coordinate = (session, queue);
        let after = self.delivery.after.get(&coordinate).cloned();
        let store = self.store.prepare_session_store(session)?;
        let page = self
            .unlocked(store.scan_delivery_queue(queue.prefix(), after.as_deref()))
            .await?;
        self.ensure_session_writer(session)?;
        if let Some(next) = page.next_cursor {
            self.delivery.after.insert(coordinate, next);
        } else {
            self.delivery.after.remove(&coordinate);
        }
        for (key, value) in page.entries {
            let Some(id) = queue.id(&key) else {
                continue;
            };
            let outcome = self
                .handle_queued_entry(session, queue, id, &value, now_ms)
                .await;
            if let Err(error) = outcome {
                tracing::debug!(%error, "Proc delivery remains pending");
            }
        }
        Ok(())
    }
}

impl State {
    async fn handle_queued_entry(
        &mut self,
        session: SessionId,
        queue: Queue,
        id: [u8; 16],
        value: &[u8],
        now_ms: u64,
    ) -> Result<()> {
        match queue {
            Queue::Alarms => {
                let alarm: Alarm = decode(value)?;
                if alarm.message.source == session.0
                    && alarm.message.dispatch_id == id
                    && alarm.due.physical_ms <= now_ms
                {
                    self.store.fire_alarm(&alarm).await?;
                }
            }
            Queue::Outbox => {
                let message: OutboxMessage = decode(value)?;
                let target = SessionId(message.target);
                if message.source == session.0
                    && message.dispatch_id == id
                    && self.ensure_session_writer(target).is_ok()
                    && let Err(error) = self.store.relay_input(&message).await
                {
                    // Relay acquires both leases. Its error does not identify
                    // which of the two volumes failed.
                    tracing::debug!(%session, %target, %error, "queued input relay deferred");
                }
            }
            Queue::Ready => {
                let message: OutboxMessage = decode(value)?;
                let input: QueuedInput = decode(&message.payload)?;
                if message.target != session.0
                    || message.dispatch_id != id
                    || input.target.proc_id.0 != message.recipient
                {
                    return Ok(());
                }
                if self
                    .store
                    .expire_ready_approval(&message, self.checkout_generation(session).ok(), now_ms)
                    .await?
                {
                    return Ok(());
                }
                if matches!(
                    self.structured.get(&input.target),
                    Some(StructuredProc::Idle(_))
                ) && self
                    .delivery_target(input.target)
                    .is_ok_and(|target| target == session)
                    && self.kernel.proc(input.target)?.state == ProcState::Idle
                {
                    let Some(fresh) = self
                        .scheduled_input_fresh(session, DispatchId(id), &input, now_ms)
                        .await?
                    else {
                        return Ok(());
                    };
                    let text = input.text.as_deref().unwrap_or(WAKE_INPUT);
                    self.start_queued_run(input.target, text, now_ms, Some(&message), fresh)
                        .await?;
                }
            }
        }
        Ok(())
    }
}

fn message(
    id: DispatchId,
    source: SessionId,
    target: SessionId,
    input: QueuedInput,
) -> Result<OutboxMessage> {
    Ok(OutboxMessage {
        dispatch_id: id.0,
        source: source.0,
        target: target.0,
        recipient: input.target.proc_id.0,
        payload: octoii_storage::codec::encode_record(&input)?.into(),
    })
}
