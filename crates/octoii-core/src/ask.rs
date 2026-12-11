//! RFC-0002 §2.2: Universal human-in-the-loop `ask.request` / `ask.reply` primitives.
//!
//! Enforces `allowed_approvers`, constant-time anti-TOCTOU `digest` verification,
//! and strict secret redaction (`AskKind::Secret` answers are never persisted in plaintext).

use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::{ActorId, AskId, KernelError, ProcInstance, SessionId};

/// Kind of human input requested by a background task or policy gate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskKind {
    Confirm,
    Text,
    Secret,
}

/// Lifecycle state of an `AskRecord`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskStatus {
    Pending,
    Replied,
    Cancelled,
}

/// Immutable request metadata broadcast in `KernelEventKind::AskOpened`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AskRequest {
    pub id: AskId,
    pub session_id: SessionId,
    pub proc: Option<ProcInstance>,
    pub kind: AskKind,
    pub summary: String,
    pub choices: Vec<String>,
    /// 32-byte digest binding the exact action being approved (prevents TOCTOU swaps).
    pub digest: [u8; 32],
    /// Empty means any actor holding `Caps::APPROVE` for `session_id` may reply.
    pub allowed_approvers: Vec<ActorId>,
    pub created_ms: u64,
}

/// Persisted resolution record. For `AskKind::Secret`, `answer` is ALWAYS `None`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AskResolution {
    pub approver: ActorId,
    pub answer: Option<String>,
    pub replied_ms: u64,
}

/// Durable record tracked by the microkernel for a single `ask` lifecycle.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AskRecord {
    pub request: AskRequest,
    pub status: AskStatus,
    pub resolution: Option<AskResolution>,
}

impl AskRecord {
    pub fn open(request: AskRequest) -> Result<Self, KernelError> {
        if request.summary.trim().is_empty() {
            return Err(KernelError::eperm("ask summary cannot be empty"));
        }
        Ok(Self {
            request,
            status: AskStatus::Pending,
            resolution: None,
        })
    }

    /// Returns `true` if `actor` is allowed to approve this request (given caller also holds `Caps::APPROVE`).
    pub fn is_allowed_approver(&self, actor: ActorId) -> bool {
        self.request.allowed_approvers.is_empty()
            || self.request.allowed_approvers.contains(&actor)
    }

    /// Resolves a pending `AskRecord`, enforcing `allowed_approvers` and constant-time `digest` match.
    ///
    /// For `AskKind::Secret`, the secret value is NOT stored inside `self.resolution.answer`
    /// (it stays `None` to prevent plaintext logging or event leakage).
    pub fn apply_reply(
        &mut self,
        approver: ActorId,
        expected_digest: [u8; 32],
        answer: String,
        now_ms: u64,
    ) -> Result<(), KernelError> {
        if self.status != AskStatus::Pending {
            return Err(KernelError::ebusy("ask request is no longer pending"));
        }
        if !self.is_allowed_approver(approver) {
            return Err(KernelError::eperm(
                "actor is not listed in ask allowed_approvers",
            ));
        }
        if !bool::from(self.request.digest.ct_eq(&expected_digest)) {
            return Err(KernelError::erev_conflict(
                "ask reply digest does not match request digest",
            ));
        }
        if self.request.kind == AskKind::Confirm
            && !self.request.choices.is_empty()
            && !self.request.choices.iter().any(|c| c == &answer)
        {
            return Err(KernelError::eperm(
                "confirm reply must match one of the declared choices",
            ));
        }
        let persisted_answer = match self.request.kind {
            AskKind::Secret => None,
            AskKind::Confirm | AskKind::Text => Some(answer),
        };
        self.status = AskStatus::Replied;
        self.resolution = Some(AskResolution {
            approver,
            answer: persisted_answer,
            replied_ms: now_ms,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KernelErrorCode;

    fn sample_ask(kind: AskKind, approvers: Vec<ActorId>) -> AskRecord {
        AskRecord::open(AskRequest {
            id: AskId([0xaa; 16]),
            session_id: SessionId([0x11; 16]),
            proc: None,
            kind,
            summary: "Approve database migration?".into(),
            choices: if kind == AskKind::Confirm {
                vec!["allow".into(), "deny".into()]
            } else {
                vec![]
            },
            digest: [0x42; 32],
            allowed_approvers: approvers,
            created_ms: 100,
        })
        .unwrap()
    }

    #[test]
    fn ask_enforces_digest_approvers_and_redacts_secret_answers() {
        let alice = ActorId([1; 32]);
        let bob = ActorId([2; 32]);

        let mut confirm = sample_ask(AskKind::Confirm, vec![alice]);
        // Wrong approver -> EPERM
        assert_eq!(
            confirm
                .apply_reply(bob, [0x42; 32], "allow".into(), 200)
                .unwrap_err()
                .code,
            KernelErrorCode::Eperm
        );
        // Wrong digest (TOCTOU) -> EREV_CONFLICT
        assert_eq!(
            confirm
                .apply_reply(alice, [0x99; 32], "allow".into(), 200)
                .unwrap_err()
                .code,
            KernelErrorCode::ErevConflict
        );
        // Invalid choice -> EPERM
        assert_eq!(
            confirm
                .apply_reply(alice, [0x42; 32], "maybe".into(), 200)
                .unwrap_err()
                .code,
            KernelErrorCode::Eperm
        );
        // Valid confirm succeeds and second reply returns EBUSY
        confirm
            .apply_reply(alice, [0x42; 32], "allow".into(), 200)
            .unwrap();
        assert_eq!(confirm.status, AskStatus::Replied);
        assert_eq!(
            confirm.resolution.as_ref().unwrap().answer.as_deref(),
            Some("allow")
        );
        assert_eq!(
            confirm
                .apply_reply(alice, [0x42; 32], "allow".into(), 201)
                .unwrap_err()
                .code,
            KernelErrorCode::Ebusy
        );

        // Secret answer MUST never be stored in plaintext in AskRecord
        let mut secret = sample_ask(AskKind::Secret, vec![]);
        secret
            .apply_reply(bob, [0x42; 32], "sk-super-secret".into(), 300)
            .unwrap();
        assert_eq!(secret.status, AskStatus::Replied);
        assert_eq!(secret.resolution.as_ref().unwrap().answer, None);
    }
}
