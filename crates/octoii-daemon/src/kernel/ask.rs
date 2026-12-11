//! Human-in-the-loop approval channel (`ask.request / reply / list`).

use std::collections::BTreeSet;

use octoii_core::{
    ActorId, AskId, AskRecord, AskRequest, AskStatus, KernelError, KernelEventKind, SessionId,
    SessionStatus,
};
use octoii_protocol::OpenAskRequest;

use super::{Microkernel, record_idem};

impl Microkernel {
    pub(super) fn ask_session(&self, id: AskId) -> Result<SessionId, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        guard
            .asks
            .get(&id)
            .map(|a| a.request.session_id)
            .ok_or_else(|| KernelError::enoent(format!("ask {id} not found")))
    }

    pub(super) fn open_ask(
        &self,
        req: OpenAskRequest,
        actor: ActorId,
    ) -> Result<AskRecord, KernelError> {
        let now = self.clock.now_ms();
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        if let Some(key) = req.idempotency_key.as_deref()
            && let Some(existing_id) = guard.ask_open_idem.get(key)
            && let Some(existing) = guard.asks.get(existing_id)
        {
            return Ok(existing.clone());
        }
        let session = guard
            .sessions
            .get(&req.session_id)
            .ok_or_else(|| KernelError::enoent(format!("session {} not found", req.session_id)))?;
        if session.status == SessionStatus::Deleted {
            return Err(KernelError::eperm("cannot open ask inside deleted session"));
        }
        let id = AskId(rand::random());
        let record = AskRecord::open(AskRequest {
            id,
            session_id: req.session_id,
            proc: req.proc,
            kind: req.kind,
            summary: req.summary,
            choices: req.choices,
            digest: req.digest,
            allowed_approvers: req.allowed_approvers,
            created_ms: now,
        })?;
        self.persistence
            .save_ask(&record)
            .map_err(|e| KernelError::einternal(format!("persist ask failed: {e}")))?;
        if let Some(key) = req.idempotency_key {
            record_idem(&mut guard.ask_open_idem, key, id);
        }
        guard.asks.insert(id, record.clone());
        drop(guard);

        self.runtime.events().publish(
            now,
            actor,
            Some(record.request.session_id),
            KernelEventKind::AskOpened {
                ask: record.request.clone(),
            },
        );
        Ok(record)
    }

    pub(super) fn reply_ask(
        &self,
        id: AskId,
        approver: ActorId,
        digest: [u8; 32],
        answer: String,
        idempotency_key: Option<String>,
    ) -> Result<AskRecord, KernelError> {
        let now = self.clock.now_ms();
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        if let Some(key) = idempotency_key.as_deref()
            && let Some(cached) = guard.ask_reply_idem.get(key)
        {
            return Ok(cached.clone());
        }
        let record = guard
            .asks
            .get_mut(&id)
            .ok_or_else(|| KernelError::enoent(format!("ask {id} not found")))?;
        record.apply_reply(approver, digest, answer, now)?;
        let updated = record.clone();
        self.persistence
            .save_ask(&updated)
            .map_err(|e| KernelError::einternal(format!("persist ask reply failed: {e}")))?;
        if let Some(key) = idempotency_key {
            record_idem(&mut guard.ask_reply_idem, key, updated.clone());
        }
        drop(guard);

        self.runtime.events().publish(
            now,
            approver,
            Some(updated.request.session_id),
            KernelEventKind::AskReplied {
                id,
                session_id: updated.request.session_id,
                status: updated.status,
                approver,
            },
        );
        Ok(updated)
    }

    pub(super) fn list_asks(
        &self,
        session_id: Option<SessionId>,
        pending_only: bool,
        allowed_sessions: Option<&BTreeSet<SessionId>>,
    ) -> Result<Vec<AskRecord>, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        Ok(guard
            .asks
            .values()
            .filter(|a| {
                session_id.is_none_or(|sid| a.request.session_id == sid)
                    && allowed_sessions
                        .is_none_or(|allowed| allowed.contains(&a.request.session_id))
                    && (!pending_only || a.status == AskStatus::Pending)
            })
            .cloned()
            .collect())
    }
}
