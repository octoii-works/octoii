use std::collections::BTreeMap;

use bytes::Bytes;
use serde_json::json;
use siphon_durable::{Directive, DurableError, DurableScope, EffectId, EffectOutcome, TurnCx};

use super::state::*;
use super::transition::{Transition, get};
use super::{
    AgentError, GRANT_EFFECT_KIND, MANAGED_RECONCILE_EFFECT_KIND, REVIEW_EFFECT_KIND,
    SignedApprovalResolution, TOOL_EFFECT_PREFIX,
};
use crate::declarations::ToolCaller;
use crate::llm::ToolCall;
use crate::permissions::{Bounds, Grants, Verdict, Writes};
use crate::schema::{ARTIFACT_INDEX, VIEW_INDEX, artifact_key, decode, encode, view_key};
use crate::view::{ArtifactIndex, ArtifactSummary, DurableView, ViewIndex, ViewSummary};

impl<S: DurableScope> Transition<'_, '_, S> {
    pub(super) async fn schedule_tools(
        &mut self,
        calls: Vec<ToolEffectInput>,
    ) -> Result<(), AgentError> {
        for call in calls {
            let kind = Bytes::from(format!("{TOOL_EFFECT_PREFIX}{}", call.call.name));
            let id = self
                .effect_id("octoii/v2/tool-effect", call.call.id.as_bytes())
                .await?;
            let payload = encode(&call)?;
            let mut input = call;
            if input.managed_approval.is_none() {
                input.call.arguments = serde_json::Value::Null;
            }
            self.state
                .pending_effects
                .insert(id, PendingEffectMeta::Tool { input });
            self.cx
                .directive(Directive::ScheduleEffect { id, kind, payload });
        }
        Ok(())
    }

    pub(super) async fn reconcile_managed_tool(
        &mut self,
        input: ToolEffectInput,
    ) -> Result<(), AgentError> {
        let id = self
            .effect_id("octoii/v2/tool-reconcile-managed", input.call.id.as_bytes())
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
        for call in calls {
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
            let mut input = ToolEffectInput {
                caller,
                invocation,
                call,
                writes: Writes::Workspace,
                mode: self.meta.mode,
                managed_approval: None,
                selector: policy.selector.clone(),
                audience: self.meta.audience,
                workspace_id: self.meta.workspace_id.clone(),
            };
            let verdict = (policy.effect)(&input.call.arguments)
                .ok()
                .and_then(|effect| {
                    super::interceptor::admission(
                        &effect,
                        self.meta.mode,
                        self.meta.audience,
                        &effective_grants,
                        bounds,
                        self.interceptor,
                    )
                });
            match verdict {
                Some(Verdict::Go(writes)) => {
                    input.writes = writes;
                    automatic.push(input);
                }
                Some(Verdict::Ask) => gated.push(input),
                Some(Verdict::Review) => reviews.push(input),
                None => {
                    self.record_tool_result(failed_tool(
                        input.call.id,
                        input.call.name,
                        "effect denied for this audience or invalid arguments".into(),
                    ))
                    .await?;
                }
            }
        }
        if !reviews.is_empty() {
            let id = self
                .effect_id("octoii/v2/review", REVIEW_EFFECT_KIND)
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

    async fn offer_approval(&mut self, request: ApprovalRequest) -> Result<(), AgentError> {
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
        let mut managed_approvals = verified.managed_approvals;
        let approval = approval.clone();
        let decision = resolution.decision;
        let answer = resolution.answer.clone();
        self.append(ThreadEvent::ApprovalResolved(resolution))
            .await?;
        self.state.pending_approval = None;
        match approval.kind {
            ApprovalKind::ToolCalls(mut calls) if decision == ApprovalDecision::Always => {
                let id = self.effect_id("octoii/v2/grant", GRANT_EFFECT_KIND).await?;
                let payload = encode(&calls)?;
                attach_managed_approvals(&mut calls, &mut managed_approvals);
                self.state
                    .pending_effects
                    .insert(id, PendingEffectMeta::Grant { calls });
                self.cx.directive(Directive::ScheduleEffect {
                    id,
                    kind: Bytes::from_static(GRANT_EFFECT_KIND),
                    payload,
                });
            }
            ApprovalKind::ToolCalls(mut calls)
                if matches!(
                    decision,
                    ApprovalDecision::Approve | ApprovalDecision::ForThread
                ) =>
            {
                attach_managed_approvals(&mut calls, &mut managed_approvals);
                if decision == ApprovalDecision::ForThread {
                    for call in &calls {
                        if let Some(policy) = policies.get(&call.call.name)
                            && let Ok(effect) = (policy.effect)(&call.call.arguments)
                        {
                            self.state
                                .thread_grants
                                .add(crate::permissions::patterns_of(&effect));
                        }
                    }
                }
                self.schedule_tools(authorize(calls)).await?;
            }
            ApprovalKind::ToolCalls(calls) => {
                for call in calls {
                    self.record_tool_result(ThreadEvent::ToolResult {
                        call_id: call.call.id,
                        tool_name: call.call.name,
                        output: json!({"error": "user denied tool approval", "requested_instead": answer}),
                        is_error: true,
                        interrupted: false,
                        view_id: None,
                    }).await?;
                }
            }
            ApprovalKind::Question {
                call_id, tool_name, ..
            } => {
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
                })
                .await?;
            }
        }
        if let Some(next) = self.state.queued_approvals.pop_front() {
            self.offer_approval(next).await?;
        }
        self.advance_tools().await
    }

    pub(super) async fn advance_tools(&mut self) -> Result<(), AgentError> {
        self.queue_script_resumes();
        let script_ready = self
            .state
            .active_scripts
            .values()
            .any(|slot| slot.pending.is_empty() && !slot.pending_batch.is_empty());
        if self.state.pending_approval.is_some() && !script_ready {
            self.state.phase = AgentPhase::WaitingApproval;
        } else if script_ready || !self.state.pending_effects.is_empty() {
            self.state.phase = AgentPhase::RunningTools;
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
                Ok(mut output) => {
                    if let Some(yielded) = output.script.take() {
                        return self
                            .suspend_script(input, yielded, policies, bounds, grants)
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
                let summary =
                    format!("{tool_name} was interrupted with an unknown external outcome");
                self.record_tool_result(ThreadEvent::ToolResult {
                    call_id,
                    tool_name,
                    output: json!({"error": summary}),
                    is_error: true,
                    interrupted: true,
                    view_id: None,
                })
                .await?;
                self.interrupt(id, started_epoch, &summary).await?;
                None
            }
        };
        self.close_script(&input.call.id)?;
        if let Some(event) = event {
            self.record_tool_result(event).await?;
        }
        self.advance_tools().await
    }

    async fn apply_tool_output(
        &mut self,
        input: &ToolEffectInput,
        output: ToolEffectOutput,
    ) -> Result<Option<ThreadEvent>, AgentError> {
        let call_id = input.call.id.clone();
        let tool_name = input.call.name.clone();
        if let Some(dispatch) = output.dispatch {
            if output.is_error
                || !matches!(tool_name.as_str(), "thread.send" | "thread.delegate")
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
            self.cx.directive(Directive::SendSignal {
                target: dispatch.target,
                topic: Bytes::from_static(super::THREAD_SIGNAL_TOPIC),
                payload: encode(&ThreadSignal {
                    sender: self.scope_id,
                    caller_mode: self.meta.mode,
                    text: dispatch.text,
                })?,
            });
        }
        if let Some(at) = output.completed_ms {
            self.note_script_completion(&call_id, at);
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
            Some(ToolWait::Question { prompt }) => {
                self.request_approval(ApprovalKind::Question {
                    call_id,
                    tool_name,
                    prompt,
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
        for ArtifactMutation::Put(artifact) in mutations {
            index
                .artifacts
                .insert(artifact.id.clone(), ArtifactSummary::from(&artifact));
            self.cx
                .put(artifact_key(&artifact.id), encode(&artifact)?)?;
        }
        self.cx.put(ARTIFACT_INDEX, encode(&index)?)?;
        Ok(())
    }
}

fn attach_managed_approvals(
    calls: &mut [ToolEffectInput],
    approvals: &mut BTreeMap<String, ManagedToolApproval>,
) {
    for call in calls {
        call.managed_approval = approvals.remove(&call.call.id);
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
            call.writes = Writes::Anywhere;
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
    }
}
