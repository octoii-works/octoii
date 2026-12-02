use std::collections::BTreeMap;

use bytes::Bytes;
use serde_json::json;
use siphon_durable::{Directive, DurableError, DurableScope, EffectId, EffectOutcome, TurnCx};

use super::state::*;
use super::transition::{Transition, get};
use super::{
    AgentError, GRANT_EFFECT_KIND, MANAGED_RECONCILE_EFFECT_KIND, REVIEW_EFFECT_KIND,
    SignedApprovalResolution, TOOL_EFFECT_PREFIX, ToolApprovalRequirement,
};
use crate::declarations::{ToolCaller, ToolExposure};
use crate::llm::ToolCall;
use crate::permissions::{Bounds, Effect, Grants, Verdict, Writes};
use crate::schema::{ARTIFACT_INDEX, VIEW_INDEX, artifact_key, decode, encode, view_key};
use crate::view::{
    ArtifactIndex, ArtifactManifest, ArtifactSummary, DurableView, ViewIndex, ViewSummary,
};

impl<S: DurableScope> Transition<'_, '_, S> {
    pub(super) async fn schedule_tools(
        &mut self,
        calls: Vec<ToolEffectInput>,
    ) -> Result<(), AgentError> {
        for call in calls {
            if !self.tool_authority_matches(&call) {
                self.record_tool_result(failed_tool(
                    call.call.id,
                    call.call.name,
                    "tool authorization is stale".into(),
                ))
                .await?;
                continue;
            }
            let id = self
                .effect_id("octoii/v1/tool-effect", call.call.id.as_bytes())
                .await?;
            if let Some(event) = self.reserve_tool_receipt(id, &call).await? {
                self.record_tool_result(event).await?;
            } else {
                self.schedule_tool_effect_with_id(id, call)?;
            }
        }
        Ok(())
    }

    fn tool_authority_matches(&self, call: &ToolEffectInput) -> bool {
        call.mode == self.meta.mode
            && call.audience == self.meta.audience
            && call.workspace_id == self.meta.workspace_id
            && call.caller == ToolCaller::from(&self.meta.driver_binding)
    }

    pub(super) async fn schedule_tool_effect(
        &mut self,
        input: ToolEffectInput,
    ) -> Result<(), AgentError> {
        let id = self
            .effect_id("octoii/v1/tool-effect", input.call.id.as_bytes())
            .await?;
        self.schedule_tool_effect_with_id(id, input)
    }

    fn schedule_tool_effect_with_id(
        &mut self,
        id: EffectId,
        mut input: ToolEffectInput,
    ) -> Result<(), AgentError> {
        let kind = Bytes::from(format!("{TOOL_EFFECT_PREFIX}{}", input.call.name));
        let payload = encode(&input)?;
        if input.managed_approval.is_none() {
            if input.call.name != "execute" {
                input.call.arguments = serde_json::Value::Null;
            }
            input.idempotency = None;
        }
        self.state
            .pending_effects
            .insert(id, PendingEffectMeta::Tool { input });
        self.cx
            .directive(Directive::ScheduleEffect { id, kind, payload });
        Ok(())
    }

    pub(super) async fn reconcile_managed_tool(
        &mut self,
        input: ToolEffectInput,
    ) -> Result<(), AgentError> {
        let id = self
            .effect_id("octoii/v1/tool-reconcile-managed", input.call.id.as_bytes())
            .await?;
        let payload = encode(&input)?;
        self.state
            .pending_effects
            .insert(id, PendingEffectMeta::ManagedReconciliation { input });
        self.cx.directive(Directive::ScheduleEffect {
            id,
            kind: Bytes::from_static(MANAGED_RECONCILE_EFFECT_KIND),
            payload,
        });
        self.advance_tools().await
    }

    pub(super) async fn route_calls(
        &mut self,
        calls: Vec<ToolCall>,
        caller: ToolCaller,
        invocation: Invocation,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        let mut effective_grants = grants.clone();
        effective_grants.add(self.state.thread_grants.clone());
        let mut automatic = Vec::new();
        let mut gated = Vec::new();
        let mut reviews = Vec::new();
        for mut call in calls {
            // A direct native request is a host intent. Scripts cannot enter this lane.
            let invocation = if matches!(invocation, Invocation::Direct)
                && caller == ToolCaller::OctoiiNative
                && call.name == "secret.request"
            {
                Invocation::Host
            } else {
                invocation
            };
            let Some(policy) = policies.get(&call.name).filter(|policy| {
                caller == ToolCaller::from(&self.meta.driver_binding)
                    && policy.permits(caller, invocation, self.meta.audience)
            }) else {
                self.record_tool_result(failed_tool(
                    call.id,
                    call.name,
                    "tool unavailable for this thread".into(),
                ))
                .await?;
                continue;
            };
            if call.name == "thread.wait" && self.state.dormancy_requested {
                self.record_tool_result(failed_tool(
                    call.id,
                    call.name,
                    "end the turn after a wait times out".into(),
                ))
                .await?;
                continue;
            }
            let key = if policy.exposure == ToolExposure::Platform {
                call.arguments
                    .as_object_mut()
                    .and_then(|args| args.remove(super::TOOL_IDEMPOTENCY_KEY))
            } else {
                None
            };
            let key = if let Some(key) = &key {
                let Some(validated) = key.as_str().filter(|key| {
                    (1..=256).contains(&key.len()) && !key.chars().any(char::is_control)
                }) else {
                    self.record_tool_result(invalid_tool_arguments(
                        call,
                        "invalid idempotency key",
                    ))
                    .await?;
                    continue;
                };
                Some(validated)
            } else {
                None
            };
            let Ok(effect) = (policy.effect)(&call.arguments) else {
                self.record_tool_result(invalid_tool_arguments(call, "invalid tool arguments"))
                    .await?;
                continue;
            };
            let idempotency = key
                .filter(|_| effect != Effect::Reads)
                .map(|key| self.tool_idempotency(&call.name, key, &call.arguments))
                .transpose()?;
            let mut input = ToolEffectInput {
                caller,
                invocation,
                call,
                writes: Writes::Workspace,
                mode: self.meta.mode,
                approval_requirement: None,
                managed_approval: None,
                approval: None,
                idempotency,
                selector: policy.selector.clone(),
                audience: self.meta.audience,
                workspace_id: self.meta.workspace_id.clone(),
            };
            let verdict = super::interceptor::admission(
                &effect,
                self.meta.mode,
                self.meta.audience,
                &effective_grants,
                bounds,
                self.interceptor,
            );
            if matches!(verdict, Some(Verdict::Ask | Verdict::Review)) {
                input.approval_requirement = Some(ToolApprovalRequirement::new(
                    &effect,
                    input.workspace_id.as_deref(),
                )?);
            }
            match verdict {
                Some(Verdict::Go(writes)) => {
                    input.writes = writes;
                    automatic.push(input);
                }
                Some(Verdict::Ask) if effect == Effect::RequestSecret => {
                    let args: SecretRequestArgs =
                        serde_json::from_value(input.call.arguments.clone())?;
                    self.request_approval(ApprovalKind::SecretRequest {
                        call: Box::new(input),
                        label: args.label,
                        purpose: args.purpose,
                        consumer: args.consumer,
                        mode: args.mode,
                    })
                    .await?;
                }
                Some(Verdict::Ask) => gated.push(input),
                Some(Verdict::Review) => reviews.push(input),
                None => {
                    self.record_tool_result(failed_tool(
                        input.call.id,
                        input.call.name,
                        "effect denied for this audience".into(),
                    ))
                    .await?;
                }
            }
        }
        if !reviews.is_empty() {
            let id = self
                .effect_id("octoii/v1/review", REVIEW_EFFECT_KIND)
                .await?;
            let payload = encode(&ReviewInput {
                calls: reviews.clone(),
            })?;
            self.state
                .pending_effects
                .insert(id, PendingEffectMeta::Review { calls: reviews });
            self.cx.directive(Directive::ScheduleEffect {
                id,
                kind: Bytes::from_static(REVIEW_EFFECT_KIND),
                payload,
            });
        }
        if !gated.is_empty() {
            self.request_approval(ApprovalKind::ToolCalls(gated))
                .await?;
        }
        self.schedule_tools(automatic).await?;
        self.advance_tools().await
    }

    pub(super) async fn request_approval(&mut self, kind: ApprovalKind) -> Result<(), AgentError> {
        self.request_reviewed_approval(kind, None).await
    }

    pub(super) async fn request_reviewed_approval(
        &mut self,
        kind: ApprovalKind,
        review_reason: Option<String>,
    ) -> Result<(), AgentError> {
        let seq = self.state.next_approval_seq;
        self.state.next_approval_seq = seq
            .checked_add(1)
            .ok_or(AgentError::Invalid("approval sequence overflow"))?;
        self.offer_approval(ApprovalRequest {
            id: format!("approval-{seq}"),
            kind,
            review_reason,
        })
        .await
    }

    pub(super) async fn offer_approval(
        &mut self,
        request: ApprovalRequest,
    ) -> Result<(), AgentError> {
        if self.state.pending_approval.is_some() {
            self.state.queued_approvals.push_back(request);
        } else {
            self.append(ThreadEvent::ApprovalRequested(request.clone()))
                .await?;
            self.state.pending_approval = Some(request);
        }
        Ok(())
    }

    pub(super) async fn resolve_approval(
        &mut self,
        signed: SignedApprovalResolution,
        policies: &BTreeMap<String, AgentToolPolicy>,
    ) -> Result<(), AgentError> {
        let (Some(epoch), Some(approval)) = (self.approval_epoch, &self.state.pending_approval)
        else {
            return Ok(());
        };
        let Ok(verified) = signed.verify(
            approval,
            self.scope_id,
            epoch,
            (self.now_ms)(),
            self.authorize_approval,
        ) else {
            // Consume a rejected credential without changing the pending decision.
            return Ok(());
        };
        let resolution = verified.resolution;
        if matches!(approval.kind, ApprovalKind::Harness(_))
            && approval.kind.requires_presence()
            && matches!(&resolution.outcome, ApprovalOutcome::Response { decision, .. } if decision.approves())
            && !crate::permissions::ToolAccess::permits_effect(
                self.meta.audience,
                self.meta.mode,
                &crate::permissions::Effect::External,
            )
        {
            return Ok(());
        }
        let approval = approval.clone();
        self.append(ThreadEvent::ApprovalResolved(resolution.clone()))
            .await?;
        self.state.pending_approval = None;
        match (approval.kind, resolution.outcome) {
            (
                ApprovalKind::Harness(interaction),
                ApprovalOutcome::Response { decision, answer },
            ) => {
                let (turn_id, instance) = self
                    .active_harness()
                    .ok_or(AgentError::Invalid("provider approval has no active turn"))?;
                if let Some(next) = self.state.queued_approvals.pop_front() {
                    self.offer_approval(next).await?;
                }
                return self
                    .schedule_harness(
                        turn_id,
                        instance,
                        crate::harness::HarnessAction::Resolve {
                            interaction,
                            resolved_by: verified.signer,
                            decision,
                            answer,
                        },
                    )
                    .await;
            }
            (
                ApprovalKind::ToolCalls(calls),
                ApprovalOutcome::ToolCalls {
                    decisions,
                    requested_instead,
                },
            ) => {
                self.resolve_tool_calls(
                    calls,
                    decisions,
                    requested_instead,
                    verified.managed_approvals,
                    verified.tool_approvals,
                    policies,
                )
                .await?;
            }
            (
                ApprovalKind::SecretRequest { call, .. },
                ApprovalOutcome::ToolCalls {
                    decisions,
                    requested_instead,
                },
            ) => {
                self.resolve_tool_calls(
                    vec![*call],
                    decisions,
                    requested_instead,
                    verified.managed_approvals,
                    verified.tool_approvals,
                    policies,
                )
                .await?;
            }
            (
                ApprovalKind::Question {
                    call_id, tool_name, ..
                },
                ApprovalOutcome::Response { decision, answer },
            ) => {
                let (output, is_error) = match (decision, answer) {
                    (
                        ApprovalDecision::Approve
                        | ApprovalDecision::Always
                        | ApprovalDecision::ForThread,
                        Some(answer),
                    ) => (json!({"answer": answer}), false),
                    (
                        ApprovalDecision::Approve
                        | ApprovalDecision::Always
                        | ApprovalDecision::ForThread,
                        None,
                    ) => (json!({"approved": true}), false),
                    (ApprovalDecision::Deny, _) => {
                        (json!({"error": "user dismissed question"}), true)
                    }
                };
                self.record_tool_result(ThreadEvent::ToolResult {
                    call_id,
                    tool_name,
                    output,
                    is_error,
                    interrupted: false,
                    view_id: None,
                    duration_ms: None,
                    file_diff: None,
                })
                .await?;
            }
            _ => {
                return Err(AgentError::Invalid(
                    "verified approval outcome does not match its request",
                ));
            }
        }
        if let Some(next) = self.state.queued_approvals.pop_front() {
            self.offer_approval(next).await?;
        }
        self.advance_tools().await
    }

    async fn resolve_tool_calls(
        &mut self,
        calls: Vec<ToolEffectInput>,
        decisions: BTreeMap<String, ApprovalDecision>,
        requested_instead: Option<String>,
        mut managed_approvals: BTreeMap<String, ManagedToolApproval>,
        mut tool_approvals: BTreeMap<String, super::ToolApproval>,
        policies: &BTreeMap<String, AgentToolPolicy>,
    ) -> Result<(), AgentError> {
        let mut approved = Vec::new();
        let mut persistent = Vec::new();
        for mut input in calls {
            let decision = decisions.get(&input.call.id).ok_or(AgentError::Invalid(
                "verified approval is missing a call decision",
            ))?;
            input.managed_approval = managed_approvals.remove(&input.call.id);
            if decision.approves() {
                if !self.tool_authority_matches(&input) {
                    self.record_tool_result(failed_tool(
                        input.call.id,
                        input.call.name,
                        "tool authorization is stale".into(),
                    ))
                    .await?;
                    continue;
                }
                input.approval = Some(tool_approvals.remove(&input.call.id).ok_or(
                    AgentError::Invalid("verified approval is missing a call credential"),
                )?);
                input.writes = input.approved_writes();
            }
            match decision {
                ApprovalDecision::Approve => approved.push(input),
                ApprovalDecision::Always => persistent.push(input),
                ApprovalDecision::ForThread => {
                    if let Some(policy) = policies.get(&input.call.name)
                        && let Ok(effect) = (policy.effect)(&input.call.arguments)
                        && let Some(requirement) = &input.approval_requirement
                        && requirement.verify_effect(&effect).is_ok()
                    {
                        self.state
                            .thread_grants
                            .add(crate::permissions::patterns_of(&effect));
                    }
                    approved.push(input);
                }
                ApprovalDecision::Deny => {
                    self.record_tool_result(ThreadEvent::ToolResult {
                        call_id: input.call.id,
                        tool_name: input.call.name,
                        output: json!({
                            "error": "user denied tool approval",
                            "requested_instead": requested_instead,
                        }),
                        is_error: true,
                        interrupted: false,
                        view_id: None,
                        duration_ms: None,
                        file_diff: None,
                    })
                    .await?;
                }
            }
        }
        if !persistent.is_empty() {
            let id = self.effect_id("octoii/v1/grant", GRANT_EFFECT_KIND).await?;
            let payload = encode(&persistent)?;
            self.state
                .pending_effects
                .insert(id, PendingEffectMeta::Grant { calls: persistent });
            self.cx.directive(Directive::ScheduleEffect {
                id,
                kind: Bytes::from_static(GRANT_EFFECT_KIND),
                payload,
            });
        }
        self.schedule_tools(approved).await
    }

    pub(super) async fn advance_tools(&mut self) -> Result<(), AgentError> {
        self.queue_script_resumes();
        let script_ready = self.state.active_scripts.values().any(ScriptSlot::ready);
        if self.state.pending_approval.is_some() && !script_ready {
            self.state.phase = AgentPhase::WaitingApproval;
        } else if script_ready || !self.state.pending_effects.is_empty() {
            self.state.phase = AgentPhase::RunningTools;
        } else if let Some(change) = self.state.thread_change.take() {
            self.commit_thread_change(change).await?;
            self.state.standalone_code_mode = None;
            self.state.phase = AgentPhase::Idle;
            self.mark_turn_completed(super::AutomationRunOutcome::Succeeded)
                .await?;
        } else if self.state.standalone_code_mode.take().is_some() {
            self.state.phase = AgentPhase::Idle;
            self.defer_pending_turn();
        } else if self.meta.driver_binding.kind() != crate::driver::DriverKind::OctoiiNative {
            self.finish_turn(super::AutomationRunOutcome::Succeeded)
                .await?;
        } else if self.state.dormancy_requested
            && self.state.pending_wake.is_none()
            && self.state.queued_inputs.is_empty()
        {
            self.state.phase = AgentPhase::Dormant;
            self.mark_turn_completed(super::AutomationRunOutcome::Succeeded)
                .await?;
            self.state.dormancy_requested = false;
            self.defer_pending_turn();
        } else {
            self.schedule_llm().await?;
        }
        Ok(())
    }

    async fn commit_thread_change(&mut self, change: ThreadChange) -> Result<(), AgentError> {
        use crate::driver::{DriverBinding, ExternalBindingState, HandoffReason};
        use crate::handoff::{Handoff, ThreadCursor};
        use crate::schema::{HANDOFF, META};

        let event = match change {
            ThreadChange::Driver { binding, handoff } => {
                let from = std::mem::replace(&mut self.meta.driver_binding, binding);
                self.cx.put(HANDOFF, encode(&handoff)?)?;
                ThreadEvent::DriverHandoffCommitted {
                    from,
                    to: self.meta.driver_binding.clone(),
                }
            }
            ThreadChange::Workspace { workspace_id } => {
                let from = self.meta.workspace_id.replace(workspace_id.clone());
                if let DriverBinding::External { state, .. } = &mut self.meta.driver_binding {
                    *state = ExternalBindingState::NeedsHandoff {
                        reason: HandoffReason::WorkspaceRelocated,
                    };
                    let seq = std::num::NonZeroU64::new(self.cx.event_cursor().await?);
                    self.cx.put(
                        HANDOFF,
                        encode(&Handoff {
                            narrative: "Continue the current task in the newly selected workspace."
                                .into(),
                            source_thread: seq.map(|seq| ThreadCursor {
                                scope_id: self.scope_id,
                                seq,
                            }),
                            anchors: Vec::new(),
                            output_schema: None,
                        })?,
                    )?;
                }
                ThreadEvent::WorkspaceMoved {
                    from,
                    to: workspace_id,
                }
            }
        };
        self.cx.put(META, encode(&self.meta)?)?;
        self.append(event).await?;
        Ok(())
    }

    pub(super) async fn finish_tool(
        &mut self,
        id: EffectId,
        input: ToolEffectInput,
        outcome: EffectOutcome,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        let call_id = input.call.id.clone();
        let tool_name = input.call.name.clone();
        let event = match outcome {
            EffectOutcome::Completed(data) => match decode::<ToolEffectOutput>(&data) {
                Ok(output) => {
                    if output.script.is_some() && output.status == ToolEffectStatus::Confirmed {
                        return self
                            .suspend_script(input, output, policies, bounds, grants)
                            .await;
                    }
                    self.apply_tool_output(&input, output).await?
                }
                Err(error) => Some(failed_tool(
                    call_id,
                    tool_name,
                    format!("invalid tool output: {error}"),
                )),
            },
            EffectOutcome::Failed(error) => Some(failed_tool(
                call_id,
                tool_name,
                String::from_utf8_lossy(&error).into_owned(),
            )),
            EffectOutcome::Interrupted { started_epoch } => {
                if tool_name == "execute"
                    && (self.state.active_scripts.contains_key(&call_id)
                        || !input.call.arguments.is_null())
                {
                    self.append(ThreadEvent::ScriptReplayRestarted {
                        outer_call_id: call_id,
                        started_epoch,
                    })
                    .await?;
                    self.schedule_tool_effect(input).await?;
                    return self.advance_tools().await;
                }
                let summary =
                    format!("{tool_name} was interrupted with an unknown external outcome");
                self.record_tool_result(ThreadEvent::ToolResult {
                    call_id,
                    tool_name,
                    output: json!({"error": summary, "status": "unknown"}),
                    is_error: true,
                    interrupted: true,
                    view_id: None,
                    duration_ms: None,
                    file_diff: None,
                })
                .await?;
                self.interrupt(id, started_epoch, &summary).await?;
                None
            }
        };
        self.close_script(&input.call.id).await?;
        if let Some(event) = event {
            self.record_tool_result(event).await?;
        }
        self.advance_tools().await
    }

    pub(super) async fn apply_tool_output(
        &mut self,
        input: &ToolEffectInput,
        output: ToolEffectOutput,
    ) -> Result<Option<ThreadEvent>, AgentError> {
        let call_id = input.call.id.clone();
        let tool_name = input.call.name.clone();
        if output.status == ToolEffectStatus::Unknown {
            return Ok(Some(ThreadEvent::ToolResult {
                call_id,
                tool_name,
                output: output.result,
                is_error: true,
                interrupted: true,
                view_id: None,
                duration_ms: None,
                file_diff: None,
            }));
        }
        if let Some(at) = output.completed_ms {
            self.note_script_completion(&call_id, at);
        }
        for mutation in &output.artifacts {
            if let ArtifactMutation::Update {
                manifest,
                expected_rev,
            } = mutation
            {
                let current: Option<ArtifactManifest> =
                    get(self.cx, &artifact_key(&manifest.id)).await?;
                let current_rev = current.map(|artifact| artifact.revision);
                if current_rev != Some(*expected_rev)
                    || expected_rev.checked_add(1) != Some(manifest.revision)
                {
                    return Ok(Some(ThreadEvent::ToolResult {
                        call_id,
                        tool_name,
                        output: json!({
                            "error": "artifact revision has changed",
                            "code": "revision_conflict",
                            "current_rev": current_rev,
                        }),
                        is_error: true,
                        interrupted: false,
                        view_id: None,
                        duration_ms: None,
                        file_diff: None,
                    }));
                }
            }
        }
        if let Some(dispatch) = output.dispatch {
            if output.is_error
                || !matches!(
                    tool_name.as_str(),
                    "thread.send" | "thread.spawn" | "thread.cancel"
                )
                || input.mode != self.meta.mode
                || self.meta.mode == crate::permissions::Mode::Plan
                || self.meta.audience == crate::schema::Audience::Explorer
            {
                return Ok(Some(failed_tool(
                    call_id,
                    tool_name,
                    "thread dispatch denied".into(),
                )));
            }
            let peer_id = hex::encode(dispatch.target.0);
            let settlement_request =
                if dispatch.notify_on_settle && dispatch.target != self.scope_id {
                    let cursor = self.cx.event_cursor().await?;
                    self.state
                        .pending_dispatches
                        .insert((peer_id.clone(), cursor));
                    Some(cursor)
                } else {
                    None
                };
            let outbound_direction = match dispatch.kind {
                ThreadDispatchKind::Message if dispatch.action == ThreadDispatchAction::Message => {
                    Some(PeerExchangeDirection::Sent)
                }
                ThreadDispatchKind::Fork => Some(PeerExchangeDirection::Forked),
                ThreadDispatchKind::MergeBack => Some(PeerExchangeDirection::Sent),
                _ => None,
            };
            if let Some(direction) = outbound_direction {
                let raw_excerpt = if !dispatch.text.trim().is_empty() {
                    dispatch.text.as_str()
                } else {
                    dispatch
                        .handoff
                        .as_ref()
                        .map_or("", |handoff| handoff.narrative.as_str())
                };
                let excerpt =
                    crate::catalog::bounded_excerpt(raw_excerpt, PEER_EXCHANGE_EXCERPT_MAX_CHARS)
                        .unwrap_or_default();
                self.append(ThreadEvent::PeerExchange {
                    direction,
                    peer_thread: peer_id,
                    excerpt,
                    message: (direction == PeerExchangeDirection::Sent).then(|| PeerMessage {
                        sender: self.scope_id,
                        merge_source: dispatch.merge_source,
                        text: dispatch.text.clone(),
                    }),
                    artifact_ids: dispatch.artifacts.clone(),
                    diff_stat: None,
                })
                .await?;
            }
            self.cx.directive(Directive::SendSignal {
                target: dispatch.target,
                topic: Bytes::from_static(super::THREAD_SIGNAL_TOPIC),
                payload: encode(&ThreadSignal {
                    sender: self.scope_id,
                    caller_mode: self.meta.mode,
                    text: dispatch.text,
                    handoff: dispatch.handoff,
                    artifacts: dispatch.artifacts,
                    action: dispatch.action,
                    kind: dispatch.kind,
                    merge_source: dispatch.merge_source,
                    settlement_request,
                })?,
            });
        }
        if let Some(change) = output.thread_change {
            let valid = match &change {
                ThreadChange::Driver { handoff, .. } => {
                    tool_name == "thread.rebind" && handoff.validate().is_ok()
                }
                ThreadChange::Workspace { workspace_id } => {
                    tool_name == "thread.rebind" && !workspace_id.is_empty()
                }
            };
            if !valid
                || output.is_error
                || input.mode != self.meta.mode
                || self.meta.mode == crate::permissions::Mode::Plan
                || self.meta.audience == crate::schema::Audience::Explorer
                || self.state.thread_change.is_some()
            {
                return Ok(Some(failed_tool(
                    call_id,
                    tool_name,
                    "thread binding change denied".into(),
                )));
            }
            self.state.thread_change = Some(change);
        }
        if let Some(thread_output) = output.thread_output {
            if output.is_error
                || tool_name != "thread.submit_output"
                || input.mode != self.meta.mode
            {
                return Ok(Some(failed_tool(
                    call_id,
                    tool_name,
                    "thread output denied".into(),
                )));
            }
            self.cx
                .put(crate::schema::THREAD_OUTPUT, encode(&thread_output.value)?)?;
            self.append(ThreadEvent::StructuredOutput {
                output: thread_output.value,
            })
            .await?;
        }
        let view_id = output
            .views
            .first()
            .map(|mutation| mutation.id().to_owned());
        self.apply_views(output.views).await?;
        self.apply_artifacts(output.artifacts).await?;
        for directive in output.watches {
            self.apply_watch(directive).await?;
        }
        match output.wait {
            Some(ToolWait::Dormant) => self.state.dormancy_requested = true,
            Some(ToolWait::Question {
                prompt,
                options,
                multi_select,
                allow_custom,
            }) => {
                self.request_approval(ApprovalKind::Question {
                    call_id,
                    tool_name,
                    prompt,
                    options,
                    multi_select,
                    allow_custom,
                })
                .await?;
                return Ok(None);
            }
            None => {}
        }
        Ok(Some(ThreadEvent::ToolResult {
            call_id,
            tool_name,
            output: output.result,
            is_error: output.is_error,
            interrupted: false,
            view_id,
            duration_ms: output.duration_ms,
            file_diff: output.file_diff,
        }))
    }

    pub(super) async fn apply_views(
        &mut self,
        mutations: Vec<ViewMutation>,
    ) -> Result<(), AgentError> {
        if mutations.is_empty() {
            return Ok(());
        }
        let mut index: ViewIndex = get(self.cx, VIEW_INDEX).await?.unwrap_or_default();
        for mutation in mutations {
            let key = view_key(mutation.id());
            let view = match mutation {
                ViewMutation::Put(view) => view,
                ViewMutation::Close(_) => {
                    let current: Option<DurableView> = get(self.cx, &key).await?;
                    let Some(mut view) = current.filter(|view| view.open) else {
                        continue;
                    };
                    view.open = false;
                    view
                }
            };
            write_view(self.cx, &mut index, view).await?;
        }
        self.cx.put(VIEW_INDEX, encode(&index)?)?;
        Ok(())
    }

    async fn apply_artifacts(
        &mut self,
        mutations: Vec<ArtifactMutation>,
    ) -> Result<(), AgentError> {
        if mutations.is_empty() {
            return Ok(());
        }
        let mut index: ArtifactIndex = get(self.cx, ARTIFACT_INDEX).await?.unwrap_or_default();
        for mutation in mutations {
            let artifact = match mutation {
                ArtifactMutation::Put(artifact) => artifact,
                ArtifactMutation::Update { manifest, .. } => manifest,
            };
            index
                .artifacts
                .insert(artifact.id.clone(), ArtifactSummary::from(&artifact));
            self.cx
                .put(artifact_key(&artifact.id), encode(&artifact)?)?;
            self.append(ThreadEvent::ArtifactUpdated {
                artifact_id: artifact.id,
                title: artifact.title,
                revision: artifact.revision,
            })
            .await?;
        }
        self.cx.put(ARTIFACT_INDEX, encode(&index)?)?;
        Ok(())
    }
}

fn invalid_tool_arguments(call: ToolCall, error: &'static str) -> ThreadEvent {
    ThreadEvent::ToolResult {
        call_id: call.id,
        tool_name: call.name,
        output: json!({"error": error, "code": "invalid_arguments"}),
        is_error: true,
        interrupted: false,
        view_id: None,
        duration_ms: None,
        file_diff: None,
    }
}

pub(super) async fn write_view(
    cx: &mut TurnCx<'_, impl DurableScope>,
    index: &mut ViewIndex,
    mut view: DurableView,
) -> Result<(), AgentError> {
    // A checkpoint can delete and later recreate a view. The durable cursor
    // gives each incarnation a fresh revision for the same view ID.
    view.revision = cx
        .event_cursor()
        .await?
        .checked_add(1)
        .ok_or(DurableError::Overflow)?;
    cx.put(view_key(&view.id), encode(&view)?)?;
    index
        .views
        .insert(view.id.clone(), ViewSummary::from(&view));
    cx.emit(encode(&ThreadEvent::ViewUpdated {
        view_id: view.id.clone(),
        kind: view.kind(),
        revision: view.revision,
        title: view.title,
    })?)
    .await?;
    Ok(())
}

pub(super) fn authorize(calls: Vec<ToolEffectInput>) -> Vec<ToolEffectInput> {
    calls
        .into_iter()
        .map(|mut call| {
            call.writes = call.approved_writes();
            call
        })
        .collect()
}

pub(super) fn failed_tool(call_id: String, tool_name: String, summary: String) -> ThreadEvent {
    ThreadEvent::ToolResult {
        call_id,
        tool_name,
        output: json!({"error": summary}),
        is_error: true,
        interrupted: false,
        view_id: None,
        duration_ms: None,
        file_diff: None,
    }
}
