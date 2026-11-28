use std::collections::BTreeMap;

use bytes::Bytes;
use serde_json::json;
use siphon_durable::{Directive, EffectId, EffectOutcome};

use super::state::*;
use super::transition::{Transition, get};
use super::{AgentError, GRANT_EFFECT_KIND, REVIEW_EFFECT_KIND, TOOL_EFFECT_PREFIX};
use crate::llm::ToolCall;
use crate::permissions::{Bounds, Grants, Verdict, Writes, weigh};
use crate::schema::{ARTIFACT_INDEX, VIEW_INDEX, artifact_key, decode, encode, view_key};
use crate::view::{ArtifactIndex, ArtifactSummary, DurableView, ViewIndex, ViewSummary};

impl Transition<'_> {
    pub(super) fn schedule_tools(&mut self, calls: Vec<ToolEffectInput>) -> Result<(), AgentError> {
        for call in calls {
            let kind = Bytes::from(format!("{TOOL_EFFECT_PREFIX}{}", call.call.name));
            let id = self.effect_id("octoii/v2/tool-effect", call.call.id.as_bytes());
            let payload = encode(&call)?;
            let mut input = call;
            input.call.arguments = serde_json::Value::Null;
            self.state
                .pending_effects
                .insert(id, PendingEffectMeta::Tool { input });
            self.directives
                .push(Directive::ScheduleEffect { id, kind, payload });
        }
        Ok(())
    }

    pub(super) fn route_calls(
        &mut self,
        calls: Vec<ToolCall>,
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
            let Some(policy) = policies.get(&call.name) else {
                self.record_tool_result(failed_tool(
                    call.id,
                    call.name,
                    "tool unavailable for this thread".into(),
                ))?;
                continue;
            };
            let mut input = ToolEffectInput {
                invocation,
                call,
                writes: Writes::Workspace,
                selector: policy.selector.clone(),
                audience: self.meta.audience,
                workspace_id: self.meta.workspace_id.clone(),
            };
            let verdict = (policy.effect)(&input.call.arguments)
                .ok()
                .and_then(|effect| {
                    weigh(
                        &effect,
                        self.meta.mode,
                        self.meta.audience,
                        &effective_grants,
                        bounds,
                    )
                    .ok()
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
                    ))?;
                }
            }
        }
        if !reviews.is_empty() {
            let id = self.effect_id("octoii/v2/review", REVIEW_EFFECT_KIND);
            let payload = encode(&ReviewInput {
                calls: reviews.clone(),
            })?;
            self.state
                .pending_effects
                .insert(id, PendingEffectMeta::Review { calls: reviews });
            self.directives.push(Directive::ScheduleEffect {
                id,
                kind: Bytes::from_static(REVIEW_EFFECT_KIND),
                payload,
            });
        }
        if !gated.is_empty() {
            self.request_approval(ApprovalKind::ToolCalls(gated))?;
        }
        self.schedule_tools(automatic)?;
        self.advance_tools()
    }

    pub(super) fn request_approval(&mut self, kind: ApprovalKind) -> Result<(), AgentError> {
        self.request_reviewed_approval(kind, None)
    }

    pub(super) fn request_reviewed_approval(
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
    }

    fn offer_approval(&mut self, request: ApprovalRequest) -> Result<(), AgentError> {
        if self.state.pending_approval.is_some() {
            self.state.queued_approvals.push_back(request);
        } else {
            self.append(ThreadEvent::ApprovalRequested(request.clone()))?;
            self.state.pending_approval = Some(request);
        }
        Ok(())
    }

    pub(super) fn resolve_approval(
        &mut self,
        resolution: ApprovalResolution,
        policies: &BTreeMap<String, AgentToolPolicy>,
    ) -> Result<(), AgentError> {
        let Some(approval) = self
            .state
            .pending_approval
            .as_ref()
            .filter(|request| request.id == resolution.id)
            .cloned()
        else {
            return Ok(());
        };
        let decision = resolution.decision;
        let answer = resolution.answer.clone();
        self.append(ThreadEvent::ApprovalResolved(resolution))?;
        self.state.pending_approval = None;
        match approval.kind {
            ApprovalKind::ToolCalls(calls) if decision == ApprovalDecision::Always => {
                let id = self.effect_id("octoii/v2/grant", GRANT_EFFECT_KIND);
                let payload = encode(&calls)?;
                self.state
                    .pending_effects
                    .insert(id, PendingEffectMeta::Grant { calls });
                self.directives.push(Directive::ScheduleEffect {
                    id,
                    kind: Bytes::from_static(GRANT_EFFECT_KIND),
                    payload,
                });
            }
            ApprovalKind::ToolCalls(calls)
                if matches!(
                    decision,
                    ApprovalDecision::Approve | ApprovalDecision::ForThread
                ) =>
            {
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
                self.schedule_tools(authorize(calls))?;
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
                    })?;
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
                })?;
            }
        }
        if let Some(next) = self.state.queued_approvals.pop_front() {
            self.offer_approval(next)?;
        }
        self.advance_tools()
    }

    pub(super) fn advance_tools(&mut self) -> Result<(), AgentError> {
        self.queue_script_resumes()?;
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
            && !self.state.wake_pending
            && self.state.queued_inputs.is_empty()
        {
            self.state.phase = AgentPhase::Dormant;
            self.mark_turn_completed(super::AutomationRunOutcome::Succeeded);
            self.state.dormancy_requested = false;
            self.start_pending_turn()?;
        } else {
            self.schedule_llm()?;
        }
        Ok(())
    }

    pub(super) fn finish_tool(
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
                        return self.suspend_script(input, yielded, policies, bounds, grants);
                    }
                    self.apply_tool_output(call_id, tool_name, output)?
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
                })?;
                self.interrupt(id, started_epoch, &summary)?;
                None
            }
        };
        self.close_script(&input.call.id);
        if let Some(event) = event {
            self.record_tool_result(event)?;
        }
        self.advance_tools()
    }

    fn apply_tool_output(
        &mut self,
        call_id: String,
        tool_name: String,
        output: ToolEffectOutput,
    ) -> Result<Option<ThreadEvent>, AgentError> {
        if let Some(at) = output.completed_ms {
            self.note_script_completion(&call_id, at);
        }
        let view_id = output
            .views
            .first()
            .map(|mutation| mutation.id().to_owned());
        self.apply_views(output.views)?;
        self.apply_artifacts(output.artifacts)?;
        for directive in output.watches {
            self.apply_watch(directive)?;
        }
        for signal in output.signals {
            self.directives.push(Directive::SendSignal {
                target: signal.target,
                topic: Bytes::from(signal.topic),
                payload: encode(&signal.payload)?,
            });
        }
        match output.wait {
            Some(ToolWait::Dormant) => self.state.dormancy_requested = true,
            Some(ToolWait::Question { prompt }) => {
                self.request_approval(ApprovalKind::Question {
                    call_id,
                    tool_name,
                    prompt,
                })?;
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

    pub(super) fn apply_views(&mut self, mutations: Vec<ViewMutation>) -> Result<(), AgentError> {
        if mutations.is_empty() {
            return Ok(());
        }
        let mut index: ViewIndex = get(self.tx, VIEW_INDEX)?.unwrap_or_default();
        for mutation in mutations {
            let key = view_key(mutation.id());
            let current: Option<DurableView> = get(self.tx, &key)?;
            let revision = current.as_ref().map_or(0, |view| view.revision);
            let mut view = match mutation {
                ViewMutation::Put(view) => view,
                ViewMutation::Close(_) => {
                    let Some(mut view) = current.filter(|view| view.open) else {
                        continue;
                    };
                    view.open = false;
                    view
                }
            };
            view.revision = revision
                .checked_add(1)
                .ok_or(AgentError::Invalid("view revision overflow"))?;
            index
                .views
                .insert(view.id.clone(), ViewSummary::from(&view));
            self.tx.put(key, encode(&view)?);
            self.append(ThreadEvent::ViewUpdated {
                view_id: view.id.clone(),
                kind: view.kind(),
                revision: view.revision,
                title: view.title,
            })?;
        }
        self.tx.put(VIEW_INDEX, encode(&index)?);
        Ok(())
    }

    fn apply_artifacts(&mut self, mutations: Vec<ArtifactMutation>) -> Result<(), AgentError> {
        if mutations.is_empty() {
            return Ok(());
        }
        let mut index: ArtifactIndex = get(self.tx, ARTIFACT_INDEX)?.unwrap_or_default();
        for ArtifactMutation::Put(artifact) in mutations {
            index
                .artifacts
                .insert(artifact.id.clone(), ArtifactSummary::from(&artifact));
            self.tx.put(artifact_key(&artifact.id), encode(&artifact)?);
        }
        self.tx.put(ARTIFACT_INDEX, encode(&index)?);
        Ok(())
    }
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
