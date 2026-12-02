use std::collections::{BTreeMap, BTreeSet};

use ed25519_dalek::SigningKey;
use octoii_e2ee::{ApprovalContext, DeviceId, E2eeError, ScopeId, SignedApproval};
use serde::{Deserialize, Serialize};

use super::{
    ApprovalDecision, ApprovalKind, ApprovalOutcome, ApprovalRequest, ApprovalResolution,
    ManagedToolApproval, ToolEffectInput, ToolGrant,
};
use crate::{
    permissions::{Effect, patterns_of},
    schema::encode,
};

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
    #[error("approval must select one valid decision for each pending tool call")]
    InvalidToolDecisions,
    #[error("approval must include a separate credential for each approved tool call")]
    InvalidToolCredentials,
    #[error("the tool's declared effect changed after approval")]
    EffectChanged,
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
    pub fn request_digest(&self) -> [u8; 32] {
        self.request_digest
    }

    pub fn respond(
        request: &ApprovalRequest,
        decision: ApprovalDecision,
        answer: Option<String>,
    ) -> Result<Self, ApprovalError> {
        Self::new(
            request,
            ApprovalResolution::uniform(request, decision, answer),
        )
    }

    pub fn new(
        request: &ApprovalRequest,
        resolution: ApprovalResolution,
    ) -> Result<Self, ApprovalError> {
        validate_resolution(request, &resolution)?;
        Ok(Self {
            resolution,
            request_digest: request.digest()?,
        })
    }

    pub fn request_id(&self) -> &str {
        &self.resolution.id
    }

    pub fn approves(&self) -> bool {
        match &self.resolution.outcome {
            ApprovalOutcome::Response { decision, .. } => decision.approves(),
            ApprovalOutcome::ToolCalls { decisions, .. } => {
                decisions.values().any(|decision| decision.approves())
            }
        }
    }

    pub fn decision_count(&self, choice: ApprovalDecision) -> usize {
        match &self.resolution.outcome {
            ApprovalOutcome::Response { decision, .. } => usize::from(*decision == choice),
            ApprovalOutcome::ToolCalls { decisions, .. } => decisions
                .values()
                .filter(|decision| **decision == choice)
                .count(),
        }
    }

    pub fn tool_decision(&self, call_id: &str) -> Option<ApprovalDecision> {
        let ApprovalOutcome::ToolCalls { decisions, .. } = &self.resolution.outcome else {
            return None;
        };
        decisions.get(call_id).copied()
    }

    pub fn validate_request(&self, pending: &ApprovalRequest) -> Result<(), ApprovalError> {
        if self.request_digest != pending.digest()? {
            return Err(ApprovalError::RequestChanged);
        }
        validate_resolution(pending, &self.resolution)
    }
}

/// The durable outcome and separate E2EE credentials for each protected dispatch.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SignedApprovalResolution {
    resolution: ApprovalResolution,
    managed_approvals: BTreeMap<String, ManagedToolApproval>,
    tool_credentials: BTreeMap<String, Vec<u8>>,
    credential: Vec<u8>,
}

pub(super) struct VerifiedApprovalResolution {
    pub(super) resolution: ApprovalResolution,
    pub(super) managed_approvals: BTreeMap<String, ManagedToolApproval>,
    pub(super) tool_approvals: BTreeMap<String, ToolApproval>,
    pub(super) signer: DeviceId,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolApprovalRequirement {
    effect_digest: [u8; 32],
    pub(super) grant: ToolGrant,
}

impl ToolApprovalRequirement {
    pub fn new(effect: &Effect, workspace: Option<&str>) -> Result<Self, serde_json::Error> {
        let grant = if !patterns_of(effect).cover(effect) {
            ToolGrant::Unavailable
        } else if workspace.is_some() {
            ToolGrant::Project
        } else {
            ToolGrant::Thread
        };
        Ok(Self {
            effect_digest: effect_digest(effect)?,
            grant,
        })
    }

    pub(super) fn verify_effect(&self, effect: &Effect) -> Result<(), ApprovalError> {
        if self.effect_digest != effect_digest(effect)? {
            return Err(ApprovalError::EffectChanged);
        }
        Ok(())
    }
}

fn effect_digest(effect: &Effect) -> Result<[u8; 32], serde_json::Error> {
    canonical_digest("Octoii HITL declared effect v1", effect)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolApproval {
    request_id: String,
    request_digest: [u8; 32],
    decision: ApprovalDecision,
    credential: Vec<u8>,
}

impl ToolApproval {
    pub fn request_digest(&self) -> [u8; 32] {
        self.request_digest
    }

    pub fn signer(&self) -> Result<DeviceId, ApprovalError> {
        Ok(SignedApproval::decode(&self.credential)?.writer)
    }

    pub fn verify_for_dispatch(
        &self,
        input: &ToolEffectInput,
        effect: &Effect,
        scope: ScopeId,
        epoch: u64,
        now_ms: u64,
        authorize_signer: impl FnOnce(DeviceId) -> bool,
    ) -> Result<ApprovalDecision, ApprovalError> {
        if input.writes != input.approved_writes() || !self.decision.approves() {
            return Err(ApprovalError::InvalidToolCredentials);
        }
        input
            .approval_requirement
            .as_ref()
            .ok_or(ApprovalError::InvalidToolCredentials)?
            .verify_effect(effect)?;
        let approval = SignedApproval::decode(&self.credential)?;
        if !authorize_signer(approval.writer) {
            return Err(ApprovalError::UnauthorizedSigner);
        }
        let authority = ApprovalAuthority::new(scope, epoch, approval.writer)?;
        let expected = authority.tool_context(
            &self.request_id,
            self.request_digest,
            input,
            self.decision,
            input.managed_approval.as_ref(),
        )?;
        approval.verify(&expected, now_ms)?;
        Ok(self.decision)
    }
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
        validate_managed_approvals(&intent.resolution, &managed_approvals)?;
        let authority =
            ApprovalAuthority::new(scope_id, epoch, DeviceId(signer.verifying_key().to_bytes()))?;
        let expires_at = now_ms
            .checked_add(APPROVAL_LIFETIME_MS)
            .ok_or(ApprovalError::InvalidExpiration)?;
        let mut tool_credentials = BTreeMap::new();
        for (input, decision) in approved_tools(pending, &intent.resolution) {
            let call_id = &input.call.id;
            let context = authority.tool_context(
                &pending.id,
                intent.request_digest,
                input,
                decision,
                managed_approvals.get(call_id),
            )?;
            tool_credentials.insert(call_id.clone(), sign(context, expires_at, signer)?);
        }
        let context = authority.resolution_context(
            intent.request_digest,
            &intent.resolution,
            &managed_approvals,
        )?;
        Ok(Self {
            resolution: intent.resolution,
            managed_approvals,
            tool_credentials,
            credential: sign(context, expires_at, signer)?,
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
        validate_resolution(pending, &self.resolution)?;
        validate_managed_approvals(&self.resolution, &self.managed_approvals)?;
        let approval = SignedApproval::decode(&self.credential)?;
        if !authorize_signer(approval.writer) {
            return Err(ApprovalError::UnauthorizedSigner);
        }
        let authority = ApprovalAuthority::new(scope_id, epoch, approval.writer)?;
        let digest = pending.digest()?;
        let expected =
            authority.resolution_context(digest, &self.resolution, &self.managed_approvals)?;
        approval.verify(&expected, now_ms)?;

        let mut tool_credentials = self.tool_credentials;
        let mut tool_approvals = BTreeMap::new();
        for (input, decision) in approved_tools(pending, &self.resolution) {
            let call_id = &input.call.id;
            let credential = tool_credentials
                .remove(call_id)
                .ok_or(ApprovalError::InvalidToolCredentials)?;
            let expected = authority.tool_context(
                &pending.id,
                digest,
                input,
                decision,
                self.managed_approvals.get(call_id),
            )?;
            SignedApproval::decode(&credential)?.verify(&expected, now_ms)?;
            tool_approvals.insert(
                call_id.clone(),
                ToolApproval {
                    request_id: pending.id.clone(),
                    request_digest: digest,
                    decision,
                    credential,
                },
            );
        }
        if !tool_credentials.is_empty() {
            return Err(ApprovalError::InvalidToolCredentials);
        }
        Ok(VerifiedApprovalResolution {
            resolution: self.resolution,
            managed_approvals: self.managed_approvals,
            tool_approvals,
            signer: approval.writer,
        })
    }
}

struct ApprovalAuthority {
    scope_id: ScopeId,
    epoch: u64,
    signer: DeviceId,
}

impl ApprovalAuthority {
    fn new(scope_id: ScopeId, epoch: u64, signer: DeviceId) -> Result<Self, ApprovalError> {
        if epoch == 0 {
            return Err(ApprovalError::NoActiveEpoch);
        }
        Ok(Self {
            scope_id,
            epoch,
            signer,
        })
    }

    fn resolution_context(
        &self,
        request_digest: [u8; 32],
        resolution: &ApprovalResolution,
        managed_approvals: &BTreeMap<String, ManagedToolApproval>,
    ) -> Result<ApprovalContext, ApprovalError> {
        Ok(self.context(
            blake3::derive_key("Octoii HITL resolution id v1", resolution.id.as_bytes()),
            blake3::derive_key(
                "Octoii HITL action v3",
                &encode(&(request_digest, resolution, managed_approvals))?,
            ),
        ))
    }

    fn tool_context(
        &self,
        request_id: &str,
        request_digest: [u8; 32],
        input: &ToolEffectInput,
        decision: ApprovalDecision,
        managed_approval: Option<&ManagedToolApproval>,
    ) -> Result<ApprovalContext, ApprovalError> {
        let mut action = input.clone();
        action.writes = input.approved_writes();
        action.approval = None;
        action.managed_approval = managed_approval.cloned();
        Ok(self.context(
            blake3::derive_key(
                "Octoii HITL call id v1",
                &encode(&(request_id, &input.call.id))?,
            ),
            canonical_digest(
                "Octoii HITL call action v1",
                &(request_digest, action, decision),
            )?,
        ))
    }

    fn context(&self, effect: [u8; 32], action_digest: [u8; 32]) -> ApprovalContext {
        ApprovalContext {
            scope_id: self.scope_id,
            epoch: self.epoch,
            effect_id: *effect.first_chunk().expect("16-byte prefix"),
            action_digest,
            signer: self.signer,
        }
    }
}

fn sign(
    context: ApprovalContext,
    expires_at: u64,
    signer: &SigningKey,
) -> Result<Vec<u8>, ApprovalError> {
    let mut approval = SignedApproval {
        version: SignedApproval::VERSION,
        scope_id: context.scope_id,
        epoch: context.epoch,
        effect_id: context.effect_id,
        action_digest: context.action_digest,
        expires_at,
        writer: context.signer,
        signature: [0; 64],
    };
    approval.sign(signer)?;
    Ok(approval.encode()?)
}

fn validate_resolution(
    request: &ApprovalRequest,
    resolution: &ApprovalResolution,
) -> Result<(), ApprovalError> {
    if request.id != resolution.id {
        return Err(ApprovalError::RequestChanged);
    }
    match (&request.kind, &resolution.outcome) {
        (
            ApprovalKind::ToolCalls(calls),
            ApprovalOutcome::ToolCalls {
                decisions,
                requested_instead,
            },
        ) => validate_tool_decisions(calls, decisions, requested_instead.as_deref()),
        (
            ApprovalKind::SecretRequest { call, .. },
            ApprovalOutcome::ToolCalls {
                decisions,
                requested_instead,
            },
        ) => validate_tool_decisions(
            std::slice::from_ref(call.as_ref()),
            decisions,
            requested_instead.as_deref(),
        ),
        (
            ApprovalKind::Harness(_) | ApprovalKind::Question { .. },
            ApprovalOutcome::Response { .. },
        ) => Ok(()),
        _ => Err(ApprovalError::InvalidToolDecisions),
    }
}

fn validate_tool_decisions(
    calls: &[ToolEffectInput],
    decisions: &BTreeMap<String, ApprovalDecision>,
    requested_instead: Option<&str>,
) -> Result<(), ApprovalError> {
    if calls.is_empty()
        || calls.len() != decisions.len()
        || (requested_instead.is_some() && decisions.values().any(|decision| decision.approves()))
    {
        return Err(ApprovalError::InvalidToolDecisions);
    }
    let mut seen = BTreeSet::new();
    for input in calls {
        let decision = decisions
            .get(&input.call.id)
            .ok_or(ApprovalError::InvalidToolDecisions)?;
        if !seen.insert(&input.call.id)
            || input.approval_requirement.is_none()
            || input.approval.is_some()
            || input.managed_approval.is_some()
            || !input.grant().permits(*decision)
            || (*decision == ApprovalDecision::Always && input.workspace_id.is_none())
        {
            return Err(ApprovalError::InvalidToolDecisions);
        }
    }
    Ok(())
}

fn approved_tools<'a>(
    request: &'a ApprovalRequest,
    resolution: &'a ApprovalResolution,
) -> impl Iterator<Item = (&'a ToolEffectInput, ApprovalDecision)> {
    let calls = match &request.kind {
        ApprovalKind::ToolCalls(calls) => calls.as_slice(),
        ApprovalKind::SecretRequest { call, .. } => std::slice::from_ref(call.as_ref()),
        _ => &[],
    };
    let decisions = match &resolution.outcome {
        ApprovalOutcome::ToolCalls { decisions, .. } => Some(decisions),
        _ => None,
    };
    calls.iter().filter_map(move |input| {
        let decision = *decisions?.get(&input.call.id)?;
        decision.approves().then_some((input, decision))
    })
}

fn validate_managed_approvals(
    resolution: &ApprovalResolution,
    managed_approvals: &BTreeMap<String, ManagedToolApproval>,
) -> Result<(), ApprovalError> {
    if managed_approvals.is_empty() {
        return Ok(());
    }
    let ApprovalOutcome::ToolCalls { decisions, .. } = &resolution.outcome else {
        return Err(ApprovalError::InvalidManagedApproval);
    };
    if managed_approvals.iter().any(|(id, proof)| {
        proof.frame.is_empty()
            || !decisions
                .get(id)
                .is_some_and(|decision| decision.approves())
    }) {
        return Err(ApprovalError::InvalidManagedApproval);
    }
    Ok(())
}

impl ApprovalRequest {
    pub fn digest(&self) -> Result<[u8; 32], serde_json::Error> {
        canonical_digest("Octoii HITL request v2", self)
    }
}

fn canonical_digest(domain: &str, value: &impl Serialize) -> Result<[u8; 32], serde_json::Error> {
    let mut canonical = serde_json::to_value(value)?;
    canonical.sort_all_objects();
    Ok(blake3::derive_key(domain, &encode(&canonical)?))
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

    fn tool(id: &str) -> ToolEffectInput {
        ToolEffectInput {
            call: ToolCall {
                id: id.into(),
                name: "shell.process".into(),
                arguments: serde_json::json!({"action": "run", "command": "pwd"}),
            },
            selector: DeviceSelector::WorkspaceHost("project".into()),
            caller: ToolCaller::OctoiiNative,
            invocation: Invocation::Script,
            writes: Writes::Workspace,
            mode: Mode::Default,
            approval_requirement: Some(
                ToolApprovalRequirement::new(
                    &Effect::Runs {
                        line: "pwd".into(),
                        cwd: None,
                    },
                    Some("project"),
                )
                .unwrap(),
            ),
            managed_approval: None,
            approval: None,
            idempotency: None,
            audience: Audience::Root,
            workspace_id: Some("project".into()),
        }
    }

    #[test]
    fn mixed_batch_requires_exact_independent_credentials_for_the_approved_rows() {
        let scope = ScopeId([1; 16]);
        let key = SigningKey::from_bytes(&[2; 32]);
        let authorizes = |writer| writer == DeviceId(key.verifying_key().to_bytes());
        let request = ApprovalRequest {
            id: "approval-1".into(),
            kind: ApprovalKind::ToolCalls(vec![tool("once"), tool("always"), tool("denied")]),
            review_reason: None,
        };
        let decisions = BTreeMap::from([
            ("once".into(), ApprovalDecision::Approve),
            ("always".into(), ApprovalDecision::Always),
            ("denied".into(), ApprovalDecision::Deny),
        ]);
        let resolution = |decisions| ApprovalResolution {
            id: request.id.clone(),
            outcome: ApprovalOutcome::ToolCalls {
                decisions,
                requested_instead: None,
            },
        };
        let mut missing = decisions.clone();
        missing.remove("denied");
        assert!(matches!(
            ApprovalIntent::new(&request, resolution(missing)),
            Err(ApprovalError::InvalidToolDecisions)
        ));
        let mut unknown = decisions.clone();
        unknown.remove("denied");
        unknown.insert("unshown".into(), ApprovalDecision::Deny);
        assert!(matches!(
            ApprovalIntent::new(&request, resolution(unknown)),
            Err(ApprovalError::InvalidToolDecisions)
        ));
        let verified_resolution = resolution(decisions);
        let intent = ApprovalIntent::new(&request, verified_resolution.clone()).unwrap();
        let signed =
            SignedApprovalResolution::issue(intent, &request, scope, 3, 100, &key).unwrap();
        let verify = |candidate: SignedApprovalResolution| {
            candidate.verify(&request, scope, 3, 100, &authorizes)
        };
        let mut verified = verify(signed.clone()).unwrap();
        assert_eq!(verified.resolution, verified_resolution);
        assert_eq!(
            signed
                .tool_credentials
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["always", "once"]
        );

        let ApprovalKind::ToolCalls(calls) = &request.kind else {
            unreachable!()
        };
        let mut dispatch = calls[0].clone();
        dispatch.writes = Writes::Anywhere;
        let credential = verified.tool_approvals.remove("once").unwrap();
        let effect = Effect::Runs {
            line: "pwd".into(),
            cwd: None,
        };
        assert_eq!(
            credential
                .verify_for_dispatch(&dispatch, &effect, scope, 3, 100, authorizes)
                .unwrap(),
            ApprovalDecision::Approve,
        );
        assert!(matches!(
            credential.verify_for_dispatch(&dispatch, &Effect::External, scope, 3, 100, authorizes),
            Err(ApprovalError::EffectChanged)
        ));
        assert!(
            credential
                .verify_for_dispatch(&dispatch, &effect, scope, 4, 100, authorizes)
                .is_err()
        );
        dispatch.call.arguments =
            serde_json::from_str(r#"{"command":"pwd","action":"run"}"#).unwrap();
        assert!(
            credential
                .verify_for_dispatch(&dispatch, &effect, scope, 3, 100, authorizes)
                .is_ok()
        );
        dispatch.call.arguments["command"] = "ls".into();
        assert!(
            credential
                .verify_for_dispatch(&dispatch, &effect, scope, 3, 100, authorizes)
                .is_err()
        );

        let mut substituted = signed.clone();
        substituted
            .tool_credentials
            .insert("always".into(), signed.tool_credentials["once"].clone());
        assert!(verify(substituted).is_err());

        let mut missing = signed.clone();
        missing.tool_credentials.remove("once");
        assert!(matches!(
            verify(missing),
            Err(ApprovalError::InvalidToolCredentials)
        ));

        let mut extra = signed.clone();
        extra
            .tool_credentials
            .insert("denied".into(), signed.tool_credentials["once"].clone());
        assert!(matches!(
            verify(extra),
            Err(ApprovalError::InvalidToolCredentials)
        ));

        let mut changed = request.clone();
        let ApprovalKind::ToolCalls(calls) = &mut changed.kind else {
            unreachable!();
        };
        calls[0].call.arguments["command"] = "ls".into();
        assert!(signed.verify(&changed, scope, 3, 100, &authorizes).is_err());
    }

    #[test]
    fn batch_rejects_permanent_grants_without_a_project() {
        let mut call = tool("local");
        call.workspace_id = None;
        let request = ApprovalRequest {
            id: "approval-no-project".into(),
            kind: ApprovalKind::ToolCalls(vec![call]),
            review_reason: None,
        };
        assert!(matches!(
            ApprovalIntent::respond(&request, ApprovalDecision::Always, None),
            Err(ApprovalError::InvalidToolDecisions)
        ));
        assert!(ApprovalIntent::respond(&request, ApprovalDecision::Approve, None).is_ok());
    }

    #[test]
    fn managed_frames_are_signed_per_approved_call() {
        let scope = ScopeId([1; 16]);
        let key = SigningKey::from_bytes(&[2; 32]);
        let authorizes = |writer| writer == DeviceId(key.verifying_key().to_bytes());
        let request = ApprovalRequest {
            id: "approval-1".into(),
            kind: ApprovalKind::ToolCalls(vec![tool("call")]),
            review_reason: None,
        };
        let proof = ManagedToolApproval {
            target: DeviceId([4; 32]),
            frame: vec![5, 6, 7],
        };
        let proofs = BTreeMap::from([("call".into(), proof.clone())]);
        let issue = |decision, approvals| {
            let intent = ApprovalIntent::respond(&request, decision, None).unwrap();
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
                options: Vec::new(),
                multi_select: false,
                allow_custom: true,
            },
            review_reason: None,
        };
        let intent = ApprovalIntent::respond(
            &request,
            ApprovalDecision::Approve,
            Some("workspace".into()),
        )
        .unwrap();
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
        assert_eq!(
            actual.resolution,
            ApprovalResolution::uniform(
                &request,
                ApprovalDecision::Approve,
                Some("workspace".into()),
            )
        );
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
        changed_decision.resolution = ApprovalResolution::uniform(
            &request,
            ApprovalDecision::Always,
            Some("workspace".into()),
        );
        assert!(
            changed_decision
                .verify(&request, scope, 3, 100, &authorizes)
                .is_err()
        );
        let mut changed_answer = signed.clone();
        changed_answer.resolution = ApprovalResolution::uniform(
            &request,
            ApprovalDecision::Approve,
            Some("different folder".into()),
        );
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
