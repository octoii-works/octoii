use ed25519_dalek::SigningKey;
use octoii_e2ee::{ApprovalContext, DeviceId, E2eeError, ScopeId, SignedApproval};
use serde::{Deserialize, Serialize};

use super::{DispatchId, HostId, ProcInstance, SessionId};

const INTENT_TAG: &[u8] = b"octoii/proc/approve-input/v1\0";

/// A resident-authorized request for one exact input to one Proc instance.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MobileApprovalTicket {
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
pub struct MobileApprovalRequest {
    pub ticket: MobileApprovalTicket,
    pub text: String,
}

impl MobileApprovalRequest {
    pub fn matches_ticket(&self) -> bool {
        self.ticket.input_digest == *blake3::hash(self.text.as_bytes()).as_bytes()
    }
}

impl MobileApprovalTicket {
    fn context(&self) -> ApprovalContext {
        let mut digest = blake3::Hasher::new_derive_key("octoii/v1/approve-proc-input");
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
            signer: DeviceId(self.approver.0),
        }
    }

    pub fn sign(&self, key: &SigningKey, now_ms: u64) -> Result<Vec<u8>, E2eeError> {
        let context = self.context();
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
        let mut wire = INTENT_TAG.to_vec();
        wire.extend_from_slice(&approval.encode()?);
        Ok(wire)
    }

    pub fn verify(&self, wire: &[u8], now_ms: u64) -> Result<(), E2eeError> {
        if now_ms >= self.expires_ms {
            return Err(E2eeError::ApprovalExpired);
        }
        self.verify_intent(wire)
    }

    pub fn verify_intent(&self, wire: &[u8]) -> Result<(), E2eeError> {
        let wire = wire
            .strip_prefix(INTENT_TAG)
            .ok_or(E2eeError::Unauthorized)?;
        let approval = SignedApproval::decode(wire)?;
        let expected = self.context();
        if approval.expires_at != self.expires_ms
            || approval.writer != expected.signer
            || approval.scope_id != expected.scope_id
            || approval.epoch != expected.epoch
            || approval.effect_id != expected.effect_id
            || approval.action_digest != expected.action_digest
        {
            return Err(E2eeError::Unauthorized);
        }
        approval.verify_signature()
    }
}

pub fn is_mobile_approval(wire: &[u8]) -> bool {
    wire.starts_with(INTENT_TAG) && wire.len() <= 512
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MobileApprovalStatus {
    Accepted,
    Expired,
    Rejected,
    Executed,
    Failed,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MobileApprovalReceipt {
    pub sender: HostId,
    pub id: DispatchId,
    pub status: MobileApprovalStatus,
    pub signed: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_signature_survives_expiry_and_remains_bound_to_the_fence() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let ticket = MobileApprovalTicket {
            id: DispatchId([1; 16]),
            session: SessionId([2; 16]),
            volume: [3; 16],
            target: ProcInstance {
                proc_id: super::super::ProcId([4; 16]),
                instance_gen: 5,
            },
            approver: HostId(key.verifying_key().to_bytes()),
            writer: HostId([6; 32]),
            lease_epoch: 8,
            checkout_generation: 9,
            expires_ms: 11,
            input_digest: *blake3::hash(b"requested text").as_bytes(),
        };
        let wire = ticket.sign(&key, 10).unwrap();
        assert!(ticket.verify(&wire, 10).is_ok());
        assert!(matches!(
            ticket.verify(&wire, 11),
            Err(E2eeError::ApprovalExpired)
        ));
        assert!(ticket.verify_intent(&wire).is_ok());
        for changed in [
            MobileApprovalTicket {
                lease_epoch: 9,
                ..ticket.clone()
            },
            MobileApprovalTicket {
                checkout_generation: 10,
                ..ticket.clone()
            },
            MobileApprovalTicket {
                input_digest: [0; 32],
                ..ticket.clone()
            },
        ] {
            assert!(changed.verify(&wire, 10).is_err());
        }
    }
}
