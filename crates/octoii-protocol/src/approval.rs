//! Portable approval transcripts, signature verification, and receipt data.

use ed25519_dalek::SigningKey;
use octoii_e2ee::{ApprovalContext, DeviceId, E2eeError, ScopeId, SignedApproval};
use serde::{Deserialize, Serialize};

use octoii_core::{DispatchId, HostId, ProcInstance, SessionId};

const APPROVE_TAG: &[u8] = b"octoii/proc/approve-input/v1\0";
const DENY_TAG: &[u8] = b"octoii/proc/deny-input/v1\0";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovalChoice {
    Approve,
    Deny,
}

impl ApprovalChoice {
    fn tag(self) -> &'static [u8] {
        match self {
            Self::Approve => APPROVE_TAG,
            Self::Deny => DENY_TAG,
        }
    }

    fn split_intent(wire: &[u8]) -> Option<(Self, &[u8])> {
        if wire.len() > 512 {
            return None;
        }
        [Self::Approve, Self::Deny]
            .into_iter()
            .find_map(|choice| wire.strip_prefix(choice.tag()).map(|body| (choice, body)))
    }
}

/// A resident-authorized request for one exact input to one Proc instance.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ApprovalTicket {
    pub id: DispatchId,
    pub session: SessionId,
    pub volume: [u8; 16],
    pub target: ProcInstance,
    pub approver: HostId,
    pub writer: HostId,
    pub lease_epoch: u64,
    pub checkout_generation: u64,
    pub expires_ms: u64,
    pub input_digest: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub ticket: ApprovalTicket,
    pub text: String,
}

impl ApprovalRequest {
    pub fn digest(text: &str) -> [u8; 32] {
        *blake3::hash(text.as_bytes()).as_bytes()
    }

    pub fn matches_ticket(&self) -> bool {
        self.ticket.input_digest == Self::digest(&self.text)
    }
}

impl ApprovalTicket {
    /// Bind a confirmation to the complete ticket displayed during review.
    pub fn review_digest(&self) -> [u8; 32] {
        let context = self.context(ApprovalChoice::Approve);
        let mut digest = blake3::Hasher::new_derive_key("octoii/v1/review-proc-approval");
        digest.update(&context.scope_id.0);
        digest.update(&context.epoch.to_le_bytes());
        digest.update(&context.effect_id);
        digest.update(&context.action_digest);
        digest.update(&self.approver.0);
        *digest.finalize().as_bytes()
    }

    fn context(&self, choice: ApprovalChoice) -> ApprovalContext {
        let domain = match choice {
            ApprovalChoice::Approve => "octoii/v1/approve-proc-input",
            ApprovalChoice::Deny => "octoii/v1/deny-proc-input",
        };
        let mut digest = blake3::Hasher::new_derive_key(domain);
        digest.update(&self.session.0);
        digest.update(&self.target.proc_id.0);
        digest.update(&self.target.instance_gen.to_le_bytes());
        digest.update(&self.checkout_generation.to_le_bytes());
        digest.update(&self.writer.0);
        digest.update(&self.expires_ms.to_le_bytes());
        digest.update(&self.input_digest);
        ApprovalContext {
            scope_id: ScopeId(self.volume),
            epoch: self.lease_epoch,
            effect_id: self.id.0,
            action_digest: *digest.finalize().as_bytes(),
            signer: DeviceId::from_ed25519_bytes(self.approver.0),
        }
    }

    pub fn sign(
        &self,
        key: &SigningKey,
        choice: ApprovalChoice,
        now_ms: u64,
    ) -> Result<Vec<u8>, E2eeError> {
        let context = self.context(choice);
        let mut approval = SignedApproval {
            version: SignedApproval::VERSION,
            scope_id: context.scope_id,
            epoch: context.epoch,
            effect_id: context.effect_id,
            action_digest: context.action_digest,
            expires_at: self.expires_ms,
            writer: context.signer,
            signature: [0; 64],
        };
        approval.sign(key)?;
        approval.verify(&context, now_ms)?;
        let mut wire = choice.tag().to_vec();
        wire.extend_from_slice(&approval.encode()?);
        Ok(wire)
    }

    pub fn verify(&self, wire: &[u8], now_ms: u64) -> Result<ApprovalChoice, E2eeError> {
        if now_ms >= self.expires_ms {
            return Err(E2eeError::ApprovalExpired);
        }
        self.verify_intent(wire)
    }

    pub fn verify_intent(&self, wire: &[u8]) -> Result<ApprovalChoice, E2eeError> {
        let (choice, wire) = ApprovalChoice::split_intent(wire).ok_or(E2eeError::Unauthorized)?;
        let approval = SignedApproval::decode(wire)?;
        let expected = self.context(choice);
        if approval.expires_at != self.expires_ms
            || approval.writer != expected.signer
            || approval.scope_id != expected.scope_id
            || approval.epoch != expected.epoch
            || approval.effect_id != expected.effect_id
            || approval.action_digest != expected.action_digest
        {
            return Err(E2eeError::Unauthorized);
        }
        approval.verify_signature()?;
        Ok(choice)
    }
}

pub fn is_approval_intent(wire: &[u8]) -> bool {
    ApprovalChoice::split_intent(wire).is_some()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ApprovalStatus {
    Accepted,
    Expired,
    Rejected,
    Executed,
    Failed,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ApprovalReceipt {
    pub sender: HostId,
    pub id: DispatchId,
    pub status: ApprovalStatus,
    pub signed: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_signature_survives_expiry_and_remains_bound_to_the_fence() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let ticket = ApprovalTicket {
            id: DispatchId([1; 16]),
            session: SessionId([2; 16]),
            volume: [3; 16],
            target: ProcInstance {
                proc_id: octoii_core::ProcId([4; 16]),
                instance_gen: 5,
            },
            approver: HostId::from_verifying_key(&key.verifying_key()),
            writer: HostId([6; 32]),
            lease_epoch: 8,
            checkout_generation: 9,
            expires_ms: 11,
            input_digest: *blake3::hash(b"requested text").as_bytes(),
        };
        let wire = ticket.sign(&key, ApprovalChoice::Approve, 10).unwrap();
        assert_eq!(ticket.verify(&wire, 10).unwrap(), ApprovalChoice::Approve);
        assert!(matches!(
            ticket.verify(&wire, 11),
            Err(E2eeError::ApprovalExpired)
        ));
        assert_eq!(
            ticket.verify_intent(&wire).unwrap(),
            ApprovalChoice::Approve
        );
        let denied = ticket.sign(&key, ApprovalChoice::Deny, 10).unwrap();
        assert_eq!(ticket.verify(&denied, 10).unwrap(), ApprovalChoice::Deny);
        let mut swapped = APPROVE_TAG.to_vec();
        swapped.extend_from_slice(denied.strip_prefix(DENY_TAG).unwrap());
        assert!(ticket.verify(&swapped, 10).is_err());
        assert!(matches!(
            ticket.verify(&denied, 11),
            Err(E2eeError::ApprovalExpired)
        ));
        assert!(
            ticket
                .sign(&SigningKey::from_bytes(&[8; 32]), ApprovalChoice::Deny, 10)
                .is_err()
        );
        for changed in [
            ApprovalTicket {
                lease_epoch: 9,
                ..ticket.clone()
            },
            ApprovalTicket {
                checkout_generation: 10,
                ..ticket.clone()
            },
            ApprovalTicket {
                input_digest: [0; 32],
                ..ticket.clone()
            },
        ] {
            assert!(changed.verify(&wire, 10).is_err());
            assert_ne!(changed.review_digest(), ticket.review_digest());
        }
    }
}
