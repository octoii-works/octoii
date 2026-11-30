use std::collections::BTreeMap;

use ed25519_dalek::SigningKey;
use octoii_e2ee::{ApprovalContext, DeviceId, E2eeError, ScopeId, SignedApproval};
use serde::{Deserialize, Serialize};

use super::{
    ApprovalDecision, ApprovalKind, ApprovalRequest, ApprovalResolution, ManagedToolApproval,
};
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
    #[error("managed proof must identify exactly one approved tool call")]
    InvalidManagedApproval,
    #[error(transparent)]
    Codec(#[from] serde_json::Error),
    #[error(transparent)]
    Credential(#[from] E2eeError),
}

/// A local user decision bound to the request presented for approval.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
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

    pub fn decision(&self) -> ApprovalDecision {
        self.resolution.decision
    }

    pub fn validate_request(&self, pending: &ApprovalRequest) -> Result<(), ApprovalError> {
        if self.resolution.id != pending.id || self.request_digest != request_digest(pending)? {
            return Err(ApprovalError::RequestChanged);
        }
        Ok(())
    }
}

/// The durable approval decision and its canonical Octoii E2EE credential.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SignedApprovalResolution {
    resolution: ApprovalResolution,
    managed_approvals: BTreeMap<String, ManagedToolApproval>,
    credential: Vec<u8>,
}

pub(super) struct VerifiedApprovalResolution {
    pub(super) resolution: ApprovalResolution,
    pub(super) managed_approvals: BTreeMap<String, ManagedToolApproval>,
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
        Self::issue_managed(
            intent,
            pending,
            scope_id,
            epoch,
            now_ms,
            signer,
            BTreeMap::new(),
        )
    }

    pub fn issue_managed(
        intent: ApprovalIntent,
        pending: &ApprovalRequest,
        scope_id: ScopeId,
        epoch: u64,
        now_ms: u64,
        signer: &SigningKey,
        managed_approvals: BTreeMap<String, ManagedToolApproval>,
    ) -> Result<Self, ApprovalError> {
        intent.validate_request(pending)?;
        let writer = DeviceId(signer.verifying_key().to_bytes());
        let context = context(
            pending,
            intent.request_digest,
            &intent.resolution,
            &managed_approvals,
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
            managed_approvals,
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
    ) -> Result<VerifiedApprovalResolution, ApprovalError> {
        let approval = SignedApproval::decode(&self.credential)?;
        if !authorize_signer(approval.writer) {
            return Err(ApprovalError::UnauthorizedSigner);
        }
        let expected = context(
            pending,
            request_digest(pending)?,
            &self.resolution,
            &self.managed_approvals,
            scope_id,
            epoch,
            approval.writer,
        )?;
        approval.verify(&expected, now_ms)?;
        Ok(VerifiedApprovalResolution {
            resolution: self.resolution,
            managed_approvals: self.managed_approvals,
        })
    }
}

fn context(
    request: &ApprovalRequest,
    request_digest: [u8; 32],
    resolution: &ApprovalResolution,
    managed_approvals: &BTreeMap<String, ManagedToolApproval>,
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
    validate_managed_approvals(request, resolution, managed_approvals)?;
    let effect_id = blake3::derive_key("Octoii HITL resolution id v1", request.id.as_bytes());
    let action = encode(&(request_digest, resolution, managed_approvals))?;
    Ok(ApprovalContext {
        scope_id,
        epoch,
        effect_id: effect_id[..16].try_into().expect("16-byte prefix"),
        action_digest: blake3::derive_key("Octoii HITL action v2", &action),
        signer,
    })
}

fn validate_managed_approvals(
    request: &ApprovalRequest,
    resolution: &ApprovalResolution,
    managed_approvals: &BTreeMap<String, ManagedToolApproval>,
) -> Result<(), ApprovalError> {
    if managed_approvals.is_empty() {
        return Ok(());
    }
    let ApprovalKind::ToolCalls(calls) = &request.kind else {
        return Err(ApprovalError::InvalidManagedApproval);
    };
    if !resolution.decision.approves()
        || managed_approvals.iter().any(|(id, proof)| {
            proof.frame.is_empty() || calls.iter().filter(|call| call.call.id == *id).count() != 1
        })
    {
        return Err(ApprovalError::InvalidManagedApproval);
    }
    Ok(())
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
    use crate::{
        agent::{Invocation, ToolEffectInput},
        declarations::ToolCaller,
        llm::ToolCall,
        permissions::{Mode, Writes},
        routing::DeviceSelector,
        schema::Audience,
    };

    #[test]
    fn managed_frames_are_signed_per_approved_call() {
        let scope = ScopeId([1; 16]);
        let key = SigningKey::from_bytes(&[2; 32]);
        let authorizes = |writer| writer == DeviceId(key.verifying_key().to_bytes());
        let request = ApprovalRequest {
            id: "approval-1".into(),
            kind: ApprovalKind::ToolCalls(vec![ToolEffectInput {
                call: ToolCall {
                    id: "call".into(),
                    name: "shell.process".into(),
                    arguments: serde_json::json!({"action": "run", "command": "pwd"}),
                },
                selector: DeviceSelector::WorkspaceHost("project".into()),
                caller: ToolCaller::OctoiiNative,
                invocation: Invocation::Script,
                writes: Writes::Workspace,
                mode: Mode::Default,
                managed_approval: None,
                audience: Audience::Root,
                workspace_id: Some("project".into()),
            }]),
            review_reason: None,
        };
        let proof = ManagedToolApproval {
            target: DeviceId([4; 32]),
            frame: vec![5, 6, 7],
        };
        let proofs = BTreeMap::from([("call".into(), proof.clone())]);
        let issue = |decision, approvals| {
            let intent = ApprovalIntent::new(
                &request,
                ApprovalResolution {
                    id: request.id.clone(),
                    decision,
                    answer: None,
                },
            )
            .unwrap();
            SignedApprovalResolution::issue_managed(
                intent, &request, scope, 3, 100, &key, approvals,
            )
        };
        assert!(matches!(
            issue(ApprovalDecision::Deny, proofs.clone()),
            Err(ApprovalError::InvalidManagedApproval)
        ));
        assert!(matches!(
            issue(
                ApprovalDecision::Approve,
                BTreeMap::from([("other".into(), proof)])
            ),
            Err(ApprovalError::InvalidManagedApproval)
        ));
        let signed = issue(ApprovalDecision::Approve, proofs.clone()).unwrap();
        let verified = signed
            .clone()
            .verify(&request, scope, 3, 100, &authorizes)
            .unwrap();
        assert_eq!(verified.managed_approvals, proofs);
        let mut changed = signed;
        changed.managed_approvals.get_mut("call").unwrap().frame[0] ^= 1;
        assert!(
            changed
                .verify(&request, scope, 3, 100, &authorizes)
                .is_err()
        );
    }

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
        assert_eq!(actual.resolution.decision, ApprovalDecision::Approve);
        assert_eq!(actual.resolution.answer.as_deref(), Some("workspace"));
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
