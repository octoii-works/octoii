use ed25519_dalek::SigningKey;
use octoii_e2ee::{ApprovalContext, DeviceId, E2eeError, ScopeId, SignedApproval};
use serde::{Deserialize, Serialize};

use super::{ApprovalRequest, ApprovalResolution};
use crate::schema::encode;

const APPROVAL_LIFETIME_MS: u64 = 5 * 60 * 1000;

#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error("the pending approval changed")]
    RequestChanged,
    #[error("approval requires an active execution epoch")]
    NoActiveEpoch,
    #[error("the approval signer is not authorized")]
    UnauthorizedSigner,
    #[error("approval expiration exceeds the supported clock range")]
    InvalidExpiration,
    #[error(transparent)]
    Codec(#[from] serde_json::Error),
    #[error(transparent)]
    Credential(#[from] E2eeError),
}

/// A local user decision bound to the request presented for approval.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ApprovalIntent {
    resolution: ApprovalResolution,
    request_digest: [u8; 32],
}

impl ApprovalIntent {
    pub fn new(
        request: &ApprovalRequest,
        resolution: ApprovalResolution,
    ) -> Result<Self, ApprovalError> {
        if request.id != resolution.id {
            return Err(ApprovalError::RequestChanged);
        }
        Ok(Self {
            resolution,
            request_digest: request_digest(request)?,
        })
    }

    pub fn request_id(&self) -> &str {
        &self.resolution.id
    }
}

/// The durable approval decision and its canonical Octoii E2EE credential.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SignedApprovalResolution {
    resolution: ApprovalResolution,
    credential: Vec<u8>,
}

impl SignedApprovalResolution {
    pub fn issue(
        intent: ApprovalIntent,
        pending: &ApprovalRequest,
        scope_id: ScopeId,
        epoch: u64,
        now_ms: u64,
        signer: &SigningKey,
    ) -> Result<Self, ApprovalError> {
        let pending_digest = request_digest(pending)?;
        if intent.request_digest != pending_digest {
            return Err(ApprovalError::RequestChanged);
        }
        let writer = DeviceId(signer.verifying_key().to_bytes());
        let context = context(
            pending,
            pending_digest,
            &intent.resolution,
            scope_id,
            epoch,
            writer,
        )?;
        let mut approval = SignedApproval {
            version: SignedApproval::VERSION,
            scope_id,
            epoch,
            effect_id: context.effect_id,
            action_digest: context.action_digest,
            expires_at: now_ms
                .checked_add(APPROVAL_LIFETIME_MS)
                .ok_or(ApprovalError::InvalidExpiration)?,
            writer,
            signature: [0; 64],
        };
        approval.sign(signer)?;
        Ok(Self {
            resolution: intent.resolution,
            credential: approval.encode()?,
        })
    }

    pub(super) fn verify(
        self,
        pending: &ApprovalRequest,
        scope_id: ScopeId,
        epoch: u64,
        now_ms: u64,
        authorize_signer: &dyn Fn(DeviceId) -> bool,
    ) -> Result<ApprovalResolution, ApprovalError> {
        let approval = SignedApproval::decode(&self.credential)?;
        if !authorize_signer(approval.writer) {
            return Err(ApprovalError::UnauthorizedSigner);
        }
        let expected = context(
            pending,
            request_digest(pending)?,
            &self.resolution,
            scope_id,
            epoch,
            approval.writer,
        )?;
        approval.verify(&expected, now_ms)?;
        Ok(self.resolution)
    }
}

fn context(
    request: &ApprovalRequest,
    request_digest: [u8; 32],
    resolution: &ApprovalResolution,
    scope_id: ScopeId,
    epoch: u64,
    signer: DeviceId,
) -> Result<ApprovalContext, ApprovalError> {
    if epoch == 0 {
        return Err(ApprovalError::NoActiveEpoch);
    }
    if request.id != resolution.id {
        return Err(ApprovalError::RequestChanged);
    }
    let effect_id = blake3::derive_key("Octoii HITL resolution id v1", request.id.as_bytes());
    let action = encode(&(request_digest, resolution))?;
    Ok(ApprovalContext {
        scope_id,
        epoch,
        effect_id: effect_id[..16].try_into().expect("16-byte prefix"),
        action_digest: blake3::derive_key("Octoii HITL action v1", &action),
        signer,
    })
}

fn request_digest(request: &ApprovalRequest) -> Result<[u8; 32], serde_json::Error> {
    Ok(blake3::derive_key(
        "Octoii HITL request v1",
        &encode(request)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{ApprovalDecision, ApprovalKind};

    #[test]
    fn checks_current_request_decision_scope_epoch_signer_and_expiration() {
        let scope = ScopeId([1; 16]);
        let key = SigningKey::from_bytes(&[2; 32]);
        let authorizes = |writer| writer == DeviceId(key.verifying_key().to_bytes());
        let request = ApprovalRequest {
            id: "approval-42".into(),
            kind: ApprovalKind::Question {
                call_id: "call".into(),
                tool_name: "ask".into(),
                prompt: "Choose a folder".into(),
            },
            review_reason: None,
        };
        let resolution = ApprovalResolution {
            id: request.id.clone(),
            decision: ApprovalDecision::Approve,
            answer: Some("workspace".into()),
        };
        let intent = ApprovalIntent::new(&request, resolution).unwrap();
        let changed = ApprovalRequest {
            kind: ApprovalKind::ToolCalls(Vec::new()),
            ..request.clone()
        };
        assert!(matches!(
            SignedApprovalResolution::issue(intent.clone(), &changed, scope, 3, 100, &key),
            Err(ApprovalError::RequestChanged)
        ));

        let signed =
            SignedApprovalResolution::issue(intent, &request, scope, 3, 100, &key).unwrap();
        let expires_at = 100 + APPROVAL_LIFETIME_MS;
        let actual = signed
            .clone()
            .verify(&request, scope, 3, expires_at - 1, &authorizes)
            .unwrap();
        assert_eq!(actual.decision, ApprovalDecision::Approve);
        assert_eq!(actual.answer.as_deref(), Some("workspace"));
        assert!(
            signed
                .clone()
                .verify(&changed, scope, 3, 100, &authorizes)
                .is_err()
        );
        assert!(
            signed
                .clone()
                .verify(&request, ScopeId([2; 16]), 3, 100, &authorizes)
                .is_err()
        );
        assert!(
            signed
                .clone()
                .verify(&request, scope, 4, 100, &authorizes)
                .is_err()
        );
        assert!(
            signed
                .clone()
                .verify(&request, scope, 3, expires_at, &authorizes)
                .is_err()
        );
        assert!(
            signed
                .clone()
                .verify(&request, scope, 3, 100, &|_| false)
                .is_err()
        );

        let mut changed_decision = signed.clone();
        changed_decision.resolution.decision = ApprovalDecision::Always;
        assert!(
            changed_decision
                .verify(&request, scope, 3, 100, &authorizes)
                .is_err()
        );
        let mut changed_answer = signed.clone();
        changed_answer.resolution.answer = Some("different folder".into());
        assert!(
            changed_answer
                .verify(&request, scope, 3, 100, &authorizes)
                .is_err()
        );
        let mut changed_credential = signed;
        *changed_credential.credential.last_mut().unwrap() ^= 1;
        assert!(
            changed_credential
                .verify(&request, scope, 3, 100, &authorizes)
                .is_err()
        );
    }
}
