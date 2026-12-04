use std::collections::BTreeMap;

use bytes::Bytes;
use octoii_core::proc_kernel::{
    CallerPrincipal, DispatchId, GateError, Operation, ProcInstance, ProcRef, ProcState, SessionId,
    SyscallReply,
};
use octoii_storage::{Alarm, HlcTimestamp, OutboxMessage, SessionKey};
use serde::{Deserialize, Serialize};

use super::{Result, State, StructuredProc, host_error, structured};
use crate::proc_os::store::decode;

const WAKE_INPUT: &str =
    "The scheduled wake for this process fired. Continue the work associated with the wake.";

#[derive(Deserialize, Serialize)]
struct Input {
    target: ProcInstance,
    text: Option<String>,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Queue {
    Alarms,
    Outbox,
    Ready,
}

impl Queue {
    fn prefix(self) -> &'static [u8] {
        match self {
            Self::Alarms => b"alarms/",
            Self::Outbox => b"outbox/",
            Self::Ready => b"ready-deliveries/",
        }
    }

    fn id(self, key: &[u8]) -> Option<[u8; 16]> {
        match (self, SessionKey::decode(key)) {
            (Self::Alarms, Some(SessionKey::Alarm(id)))
            | (Self::Outbox, Some(SessionKey::Outbox(id)))
            | (Self::Ready, Some(SessionKey::ReadyDelivery(id))) => Some(id),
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
        if source == destination {
            return Err(
                GateError::InvalidRequest("queued input requires two Sessions".into()).into(),
            );
        }
        if text.is_empty() || text.len() > structured::MAX_PROMPT_BYTES {
            return Err(GateError::InvalidRequest(
                "queued input is empty or exceeds its budget".into(),
            )
            .into());
        }
        let message = message(
            id,
            source,
            destination,
            Input {
                target,
                text: Some(text),
            },
        )?;
        self.store.enqueue_input(&message).await?;
        Ok(SyscallReply::Ack)
    }

    pub(super) async fn schedule_wake(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        at_ms: u64,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_writer()?;
        self.kernel
            .authorize(principal, Operation::Wake(target), now_ms)?;
        let session = self.delivery_target(target)?;
        let wire = postcard::to_stdvec(&(session, target, at_ms)).map_err(host_error)?;
        let digest = blake3::derive_key("octoii/v1/proc-scheduled-wake", &wire);
        let id = DispatchId(*digest.first_chunk().expect("digest contains an ID"));
        self.store
            .schedule_wake(&Alarm {
                due: HlcTimestamp {
                    physical_ms: at_ms,
                    logical: 0,
                    node_id: 0,
                },
                message: message(id, session, session, Input { target, text: None })?,
            })
            .await?;
        Ok(SyscallReply::Ack)
    }

    fn delivery_target(&self, instance: ProcInstance) -> Result<SessionId> {
        let proc = self.kernel.proc(instance)?;
        if proc.host != self.kernel.host() || !structured::supports(&proc.driver) {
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

    pub(super) async fn poll_deliveries(&mut self, now_ms: u64) {
        if self.read_only {
            return;
        }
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
        for queue in [Queue::Alarms, Queue::Outbox, Queue::Ready] {
            if let Err(error) = self.poll_queue(session, queue, now_ms).await {
                tracing::debug!(%error, "Proc delivery queue could not advance");
            }
        }
    }

    async fn poll_queue(&mut self, session: SessionId, queue: Queue, now_ms: u64) -> Result<()> {
        let coordinate = (session, queue);
        let page = self
            .store
            .scan_delivery_queue(
                session,
                queue.prefix(),
                self.delivery.after.get(&coordinate).map(Bytes::as_ref),
            )
            .await?;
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
                if message.source == session.0 && message.dispatch_id == id {
                    self.store.relay_input(&message).await?;
                }
            }
            Queue::Ready => {
                let message: OutboxMessage = decode(value)?;
                let input: Input = decode(&message.payload)?;
                if message.target == session.0
                    && message.dispatch_id == id
                    && input.target.proc_id.0 == message.recipient
                    && matches!(
                        self.structured.get(&input.target),
                        Some(StructuredProc::Idle(_))
                    )
                    && self
                        .delivery_target(input.target)
                        .is_ok_and(|target| target == session)
                    && self.kernel.proc(input.target)?.state == ProcState::Idle
                {
                    let text = input.text.as_deref().unwrap_or(WAKE_INPUT);
                    self.start_queued_run(input.target, text, now_ms, Some(&message))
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
    input: Input,
) -> Result<OutboxMessage> {
    Ok(OutboxMessage {
        dispatch_id: id.0,
        source: source.0,
        target: target.0,
        recipient: input.target.proc_id.0,
        payload: postcard::to_stdvec(&input).map_err(host_error)?.into(),
    })
}
