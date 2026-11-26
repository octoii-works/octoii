mod io;
mod types;

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use siphon_db::{DbError, ScopeTx};
use siphon_durable::{
    AlarmId, Directive, DurableError, DurableEvent, DurableHandler, EffectId, EffectOutcome,
    HandlerError,
};
use siphon_store::StoreError;
use thiserror::Error;

pub use io::{drain_inbox, forward_inbox, inbox_signal, read_timeline, submit_inbox};
pub use types::*;

use crate::compaction::{COMPACT_EFFECT_KIND, CONTEXT_OVERFLOW, Compaction};
use crate::llm::LlmResponse;
use crate::permissions::{Bounds, Grants, Verdict, weigh};
use crate::schema::{
    ARTIFACT_INDEX, INBOX, META, STATE, ThreadMeta, VIEW_INDEX, artifact_key, decode, encode,
    event_key, view_key,
};
use crate::view::{ArtifactIndex, ArtifactSummary, DurableView, ViewIndex, ViewSummary};

pub const INBOX_TOPIC: &[u8] = b"octoii.inbox";
pub const USER_MESSAGE_TOPIC: &[u8] = b"octoii.user.message";
pub const USER_STEER_TOPIC: &[u8] = b"octoii.user.steer";
pub const USER_CANCEL_TOPIC: &[u8] = b"octoii.user.cancel";
pub const APPROVAL_TOPIC: &[u8] = b"octoii.approval.resolve";
pub const WATCH_TOPIC: &[u8] = b"octoii.watch.trigger";
pub const THREAD_SIGNAL_TOPIC: &[u8] = b"octoii.thread.signal";
pub const REVIEW_EFFECT_KIND: &[u8] = b"llm.review";
pub const GRANT_EFFECT_KIND: &[u8] = b"catalog.grant";
pub const LLM_EFFECT_KIND: &[u8] = b"llm.turn";
pub const TOOL_EFFECT_PREFIX: &str = "tool.";

const CONTROL_KEYS: [&[u8]; 4] = [META, STATE, VIEW_INDEX, ARTIFACT_INDEX];

#[derive(Debug, Error)]
pub enum AgentError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Durable(#[from] DurableError),
    #[error(transparent)]
    Codec(#[from] serde_json::Error),
    #[error("invalid agent transition: {0}")]
    Invalid(&'static str),
}

/// Pure thread transitions. External work is expressed as Siphon directives.
#[derive(Default)]
pub struct AgentMachine {
    policies: BTreeMap<String, AgentToolPolicy>,
    bounds: Bounds,
    grants: Grants,
}

impl AgentMachine {
    pub fn new(policies: BTreeMap<String, AgentToolPolicy>) -> Self {
        Self {
            policies,
            bounds: Bounds::default(),
            grants: Grants::default(),
        }
    }

    pub fn with_permissions(mut self, bounds: Bounds, grants: Grants) -> Self {
        self.bounds = bounds;
        self.grants = grants;
        self
    }

    fn transition(
        &mut self,
        tx: &mut ScopeTx,
        event: DurableEvent,
    ) -> Result<Vec<Directive>, AgentError> {
        // Siphon retains pending jobs and delivers interruptions during takeover.
        if matches!(
            event,
            DurableEvent::LeaseAcquired { .. } | DurableEvent::LeaseLost
        ) {
            return Ok(Vec::new());
        }
        let mut transition = Transition::new(tx)?;
        match event {
            DurableEvent::Signal { topic, payload, .. } => {
                transition.signal(&topic, payload)?;
            }
            DurableEvent::Alarm { id, scheduled_at } => transition.alarm(id, scheduled_at)?,
            DurableEvent::EffectFinished { id, outcome } => {
                transition.finish_effect(
                    id,
                    outcome,
                    &self.policies,
                    &self.bounds,
                    &mut self.grants,
                )?;
            }
            DurableEvent::LeaseAcquired { .. } | DurableEvent::LeaseLost => unreachable!(),
        }
        transition.commit()
    }
}

impl DurableHandler for AgentMachine {
    fn read_keys(&self, event: &DurableEvent) -> Vec<Bytes> {
        let mut keys: Vec<_> = CONTROL_KEYS.into_iter().map(Bytes::from_static).collect();
        match event {
            DurableEvent::Signal { topic, payload, .. }
                if topic.as_ref() == INBOX_TOPIC && payload.starts_with(INBOX) =>
            {
                keys.push(payload.clone());
            }
            DurableEvent::EffectFinished {
                outcome: EffectOutcome::Completed(bytes),
                ..
            } => {
                if let Ok(result) = decode::<ToolEffectOutput>(bytes) {
                    let targets = result
                        .views
                        .iter()
                        .map(|mutation| view_key(mutation.id()))
                        .collect::<BTreeSet<_>>();
                    keys.extend(targets);
                }
            }
            _ => {}
        }
        keys
    }

    fn handle(
        &mut self,
        tx: &mut ScopeTx,
        event: DurableEvent,
    ) -> Result<Vec<Directive>, HandlerError> {
        self.transition(tx, event)
            .map_err(|error| HandlerError::new(error.to_string()))
    }
}

struct Transition<'a> {
    tx: &'a mut ScopeTx,
    meta: ThreadMeta,
    state: AgentState,
    directives: Vec<Directive>,
}

impl<'a> Transition<'a> {
    fn new(tx: &'a mut ScopeTx) -> Result<Self, AgentError> {
        let meta = get(tx, META)?.ok_or(AgentError::Invalid("thread metadata missing"))?;
        let state = get(tx, STATE)?.unwrap_or_default();
        Ok(Self {
            tx,
            meta,
            state,
            directives: Vec::new(),
        })
    }

    fn commit(self) -> Result<Vec<Directive>, AgentError> {
        self.tx.put(STATE, encode(&self.state)?);
        Ok(self.directives)
    }

    fn append(&mut self, event: ThreadEvent) -> Result<u64, AgentError> {
        let seq = self.state.next_seq;
        self.state.next_seq = seq
            .checked_add(1)
            .ok_or(AgentError::Invalid("timeline overflow"))?;
        self.tx.put(event_key(seq), encode(&event)?);
        Ok(seq)
    }

    fn signal(&mut self, topic: &[u8], payload: Bytes) -> Result<(), AgentError> {
        match topic {
            INBOX_TOPIC if payload.starts_with(INBOX) => {
                if let Some(item) = get::<InboxItem>(self.tx, &payload)? {
                    self.input(item)?;
                    self.tx.delete(payload);
                }
            }
            USER_MESSAGE_TOPIC | USER_STEER_TOPIC => self.message(decode(&payload)?)?,
            USER_CANCEL_TOPIC => self.cancel()?,
            APPROVAL_TOPIC => self.resolve_approval(decode(&payload)?)?,
            WATCH_TOPIC => self.trigger_external(decode(&payload)?)?,
            THREAD_SIGNAL_TOPIC => {
                self.append(ThreadEvent::ThreadSignal(decode(&payload)?))?;
                self.wake()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn input(&mut self, item: InboxItem) -> Result<(), AgentError> {
        match item {
            InboxItem::SubmitMessage(message) | InboxItem::Steer(message) => self.message(message),
            InboxItem::Cancel => self.cancel(),
            InboxItem::ResolveApproval(resolution) => self.resolve_approval(resolution),
            InboxItem::Signal(_) => Err(AgentError::Invalid(
                "relay envelopes must be forwarded as native signals",
            )),
        }
    }

    fn message(&mut self, message: UserMessage) -> Result<(), AgentError> {
        self.state.queued_inputs.push_back(message);
        match self.state.phase {
            AgentPhase::Idle | AgentPhase::Dormant => self.schedule_llm(),
            _ => Ok(()),
        }
    }

    fn wake(&mut self) -> Result<(), AgentError> {
        self.state.wake_pending = true;
        match self.state.phase {
            AgentPhase::Idle | AgentPhase::Dormant => self.schedule_llm(),
            _ => Ok(()),
        }
    }

    fn cancel(&mut self) -> Result<(), AgentError> {
        let effects = std::mem::take(&mut self.state.pending_effects);
        let mut cancelled = BTreeSet::new();
        for (id, effect) in effects {
            self.directives.push(Directive::CancelEffect { id });
            match effect {
                PendingEffectMeta::Tool { call_id, tool_name } => {
                    cancelled.insert(call_id.clone());
                    self.cancelled_tool(call_id, tool_name)?;
                }
                PendingEffectMeta::Review { calls } | PendingEffectMeta::Grant { calls } => {
                    for call in calls {
                        cancelled.insert(call.call.id.clone());
                        self.cancelled_tool(call.call.id, call.call.name)?;
                    }
                }
                _ => {}
            }
        }
        let approvals = self
            .state
            .pending_approval
            .take()
            .into_iter()
            .chain(std::mem::take(&mut self.state.queued_questions));
        for approval in approvals {
            match approval.kind {
                ApprovalKind::ToolCalls(calls) => {
                    for entry in calls {
                        self.cancelled_tool(entry.call.id, entry.call.name)?;
                    }
                }
                ApprovalKind::Question {
                    call_id, tool_name, ..
                } => {
                    self.cancelled_tool(call_id, tool_name)?;
                }
            }
        }
        if let Some(script) = self.state.active_script_state.take()
            && !cancelled.contains(&script.outer.call.id)
        {
            self.cancelled_tool(script.outer.call.id, script.outer.call.name)?;
        }
        self.state.queued_inputs.clear();
        self.state.wake_pending = false;
        self.state.dormancy_requested = false;
        self.state.phase = AgentPhase::Idle;
        self.state.active_turn_id = None;
        self.append(ThreadEvent::TurnCancelled)?;
        Ok(())
    }

    fn cancelled_tool(&mut self, call_id: String, tool_name: String) -> Result<(), AgentError> {
        self.record_tool_result(ThreadEvent::ToolResult {
            call_id,
            tool_name,
            output: json!({"error": "turn cancelled"}),
            is_error: true,
            interrupted: true,
            view_id: None,
        })?;
        Ok(())
    }

    fn schedule_llm(&mut self) -> Result<(), AgentError> {
        let first_input = self.state.next_seq;
        for message in std::mem::take(&mut self.state.queued_inputs) {
            self.append(message.into())?;
        }
        let through_seq = self
            .state
            .next_seq
            .checked_sub(1)
            .ok_or(AgentError::Invalid("LLM turn requires a timeline event"))?;
        let turn_id = *self
            .state
            .active_turn_id
            .get_or_insert(first_input.min(through_seq));
        let input = LlmTurnInput {
            turn_id,
            through_seq,
            active_window_start: self.state.active_window_start,
            model: self.meta.model.clone(),
            workspace_id: self.meta.workspace_id.clone(),
            audience: self.meta.audience,
        };
        let id = self.effect_id("octoii/v2/llm-effect", LLM_EFFECT_KIND);
        self.state
            .pending_effects
            .insert(id, PendingEffectMeta::Llm);
        self.state.phase = AgentPhase::RunningLlm;
        self.state.wake_pending = false;
        self.state.dormancy_requested = false;
        self.directives.push(Directive::ScheduleEffect {
            id,
            kind: Bytes::from_static(LLM_EFFECT_KIND),
            payload: encode(&input)?,
        });
        Ok(())
    }

    fn effect_id(&self, domain: &'static str, seed: &[u8]) -> EffectId {
        let thread = blake3::hash(self.meta.thread_id.as_bytes());
        let mut material = blake3::Hasher::new_derive_key(domain);
        material.update(thread.as_bytes());
        material.update(&self.state.next_seq.to_be_bytes());
        material.update(seed);
        EffectId(
            *material
                .finalize()
                .as_bytes()
                .first_chunk()
                .expect("effect ID fits in a BLAKE3 hash"),
        )
    }

    fn schedule_tools(&mut self, calls: Vec<ToolEffectInput>) -> Result<(), AgentError> {
        for call in calls {
            let kind = Bytes::from(format!("{TOOL_EFFECT_PREFIX}{}", call.call.name));
            let id = self.effect_id("octoii/v2/tool-effect", call.call.id.as_bytes());
            let metadata = PendingEffectMeta::Tool {
                call_id: call.call.id.clone(),
                tool_name: call.call.name.clone(),
            };
            self.state.pending_effects.insert(id, metadata);
            self.directives.push(Directive::ScheduleEffect {
                id,
                kind,
                payload: encode(&call)?,
            });
        }
        Ok(())
    }

    fn finish_effect(
        &mut self,
        id: EffectId,
        outcome: EffectOutcome,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &mut Grants,
    ) -> Result<(), AgentError> {
        let Some(effect) = self.state.pending_effects.remove(&id) else {
            return Ok(());
        };
        match effect {
            PendingEffectMeta::Llm => self.finish_llm(id, outcome, policies, bounds, grants),
            PendingEffectMeta::Compact => match outcome {
                EffectOutcome::Completed(bytes) => {
                    let recap: Compaction = decode(&bytes)?;
                    if recap.cut.from <= self.state.active_window_start
                        || recap.cut.from >= self.state.next_seq
                    {
                        return self.llm_failed("compaction did not advance the window".into());
                    }
                    self.state.active_window_start = recap.cut.from;
                    self.append(ThreadEvent::CompactionRecap {
                        cut: recap.cut,
                        summary: recap.summary,
                    })?;
                    self.schedule_llm()
                }
                EffectOutcome::Interrupted { started_epoch } => {
                    self.interrupt(id, started_epoch, "Compaction interrupted")?;
                    self.finish_turn()
                }
                EffectOutcome::Failed(bytes) => {
                    self.llm_failed(String::from_utf8_lossy(&bytes).into_owned())
                }
            },
            PendingEffectMeta::Review { calls } => {
                if let EffectOutcome::Completed(bytes) = outcome {
                    let decision: ReviewDecision = decode(&bytes)?;
                    if decision.approved {
                        self.schedule_tools(authorize(calls))?;
                        return self.advance_tools();
                    }
                }
                self.request_approval(ApprovalRequest {
                    id: format!("review-{}", self.state.next_seq),
                    kind: ApprovalKind::ToolCalls(calls),
                })?;
                self.advance_tools()
            }
            PendingEffectMeta::Grant { calls } => {
                match outcome {
                    EffectOutcome::Completed(bytes) => {
                        grants.add(decode(&bytes)?);
                        self.schedule_tools(authorize(calls))?;
                    }
                    _ => {
                        for call in calls {
                            self.record_tool_result(ThreadEvent::ToolResult {
                                call_id: call.call.id,
                                tool_name: call.call.name,
                                output: json!({"error":"could not persist project grants"}),
                                is_error: true,
                                interrupted: false,
                                view_id: None,
                            })?;
                        }
                    }
                }
                self.advance_tools()
            }
            PendingEffectMeta::Tool { call_id, tool_name } => {
                self.finish_tool(id, (call_id, tool_name), outcome, policies, bounds, grants)
            }
        }
    }

    fn finish_llm(
        &mut self,
        id: EffectId,
        outcome: EffectOutcome,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        let response: LlmResponse = match outcome {
            EffectOutcome::Completed(data) => match decode(&data) {
                Ok(response) => response,
                Err(error) => return self.llm_failed(format!("invalid LLM response: {error}")),
            },
            EffectOutcome::Failed(error) if error.as_ref() == CONTEXT_OVERFLOW => {
                let input = LlmTurnInput {
                    turn_id: self.state.active_turn_id.unwrap_or(0),
                    through_seq: self.state.next_seq.saturating_sub(1),
                    active_window_start: self.state.active_window_start,
                    model: self.meta.model.clone(),
                    workspace_id: self.meta.workspace_id.clone(),
                    audience: self.meta.audience,
                };
                let id = self.effect_id("octoii/v2/compact", COMPACT_EFFECT_KIND);
                self.state
                    .pending_effects
                    .insert(id, PendingEffectMeta::Compact);
                self.directives.push(Directive::ScheduleEffect {
                    id,
                    kind: Bytes::from_static(COMPACT_EFFECT_KIND),
                    payload: encode(&input)?,
                });
                return Ok(());
            }
            EffectOutcome::Failed(error) => {
                return self.llm_failed(String::from_utf8_lossy(&error).into_owned());
            }
            EffectOutcome::Interrupted { started_epoch } => {
                self.interrupt(id, started_epoch, "LLM generation interrupted")?;
                return self.finish_turn();
            }
        };
        let mut ids = BTreeSet::new();
        if response.tool_calls.len() > 32
            || response.tool_calls.iter().any(|call| {
                call.id.is_empty()
                    || call.id.len() > 128
                    || call.name.len() > 128
                    || !ids.insert(&call.id)
            })
        {
            return self.llm_failed("LLM response included empty or repeated tool call IDs".into());
        }

        self.state.live_watermark = self
            .state
            .live_watermark
            .max(response.live_watermark.unwrap_or(0));
        let calls = response.tool_calls.clone();
        self.append(ThreadEvent::AssistantTurn(response))?;
        if calls.is_empty() {
            return self.finish_turn();
        }

        for call in &calls {
            self.append(ThreadEvent::ToolCall(call.clone()))?;
        }
        self.route_calls(calls, policies, bounds, grants)
    }

    fn route_calls(
        &mut self,
        calls: Vec<crate::llm::ToolCall>,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        let mut automatic = Vec::new();
        let mut gated = Vec::new();
        let mut reviews = Vec::new();
        for call in calls {
            let Some(policy) = policies.get(&call.name) else {
                self.record_tool_result(ThreadEvent::ToolResult {
                    call_id: call.id,
                    tool_name: call.name,
                    output: json!({"error": "tool unavailable for this thread"}),
                    is_error: true,
                    interrupted: false,
                    view_id: None,
                })?;
                continue;
            };
            let mut input = ToolEffectInput {
                invocation: if self
                    .state
                    .active_script_state
                    .as_ref()
                    .is_some_and(|s| s.pending.contains_key(&call.id))
                {
                    Invocation::Script
                } else {
                    Invocation::Direct
                },
                call,
                writes: crate::permissions::Writes::Workspace,
                selector: policy.selector.clone(),
                audience: self.meta.audience,
                workspace_id: self.meta.workspace_id.clone(),
            };
            let verdict = (policy.effect)(&input.call.arguments)
                .ok()
                .and_then(|effect| {
                    weigh(&effect, self.meta.mode, self.meta.audience, grants, bounds).ok()
                });
            match verdict {
                Some(Verdict::Go(writes)) => {
                    input.writes = writes;
                    automatic.push(input);
                }
                Some(Verdict::Ask) => gated.push(input),
                Some(Verdict::Review) => reviews.push(input),
                None => {
                    self.record_tool_result(ThreadEvent::ToolResult { call_id:input.call.id, tool_name:input.call.name, output:json!({"error":"effect denied for this audience or invalid arguments"}), is_error:true, interrupted:false, view_id:None })?;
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
            self.request_approval(ApprovalRequest {
                id: format!("tools-{}", self.state.next_seq),
                kind: ApprovalKind::ToolCalls(gated),
            })?;
        }
        self.schedule_tools(automatic)?;
        self.advance_tools()
    }

    fn llm_failed(&mut self, summary: String) -> Result<(), AgentError> {
        self.append(ThreadEvent::TurnFailed { summary })?;
        self.finish_turn()
    }

    fn finish_turn(&mut self) -> Result<(), AgentError> {
        self.state.phase = AgentPhase::Idle;
        self.state.active_turn_id = None;
        if self.state.wake_pending || !self.state.queued_inputs.is_empty() {
            self.schedule_llm()?;
        }
        Ok(())
    }

    fn request_approval(&mut self, request: ApprovalRequest) -> Result<(), AgentError> {
        if self.state.pending_approval.is_some() {
            self.state.queued_questions.push_back(request);
        } else {
            self.append(ThreadEvent::ApprovalRequested(request.clone()))?;
            self.state.pending_approval = Some(request);
        }
        Ok(())
    }

    fn resolve_approval(&mut self, resolution: ApprovalResolution) -> Result<(), AgentError> {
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
            ApprovalKind::ToolCalls(calls) if decision == ApprovalDecision::Approve => {
                self.schedule_tools(authorize(calls))?;
            }
            ApprovalKind::ToolCalls(calls) => {
                for call in calls {
                    self.record_tool_result(ThreadEvent::ToolResult {
                        call_id: call.call.id,
                        tool_name: call.call.name,
                        output: json!({"error": "user denied tool approval"}),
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
                    (ApprovalDecision::Approve | ApprovalDecision::Always, Some(answer)) => {
                        (json!({"answer": answer}), false)
                    }
                    (ApprovalDecision::Approve | ApprovalDecision::Always, None) => {
                        (json!({"approved": true}), false)
                    }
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
        if let Some(next) = self.state.queued_questions.pop_front() {
            self.request_approval(next)?;
        }
        self.advance_tools()
    }

    fn advance_tools(&mut self) -> Result<(), AgentError> {
        if let Some(script) = self
            .state
            .active_script_state
            .as_ref()
            .filter(|s| s.pending.is_empty())
        {
            let outer = script.outer.clone();
            if !self.state.pending_effects.values().any(|effect| matches!(effect, PendingEffectMeta::Tool { call_id, .. } if call_id == &outer.call.id)) { self.schedule_tools(vec![outer])?; }
        }
        if self.state.pending_approval.is_some() {
            self.state.phase = AgentPhase::WaitingApproval;
        } else if !self.state.pending_effects.is_empty() {
            self.state.phase = AgentPhase::RunningTools;
        } else if self.state.dormancy_requested
            && !self.state.wake_pending
            && self.state.queued_inputs.is_empty()
        {
            self.state.phase = AgentPhase::Dormant;
            self.state.dormancy_requested = false;
        } else {
            self.schedule_llm()?;
        }
        Ok(())
    }

    fn finish_tool(
        &mut self,
        id: EffectId,
        (call_id, tool_name): (String, String),
        outcome: EffectOutcome,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        if let EffectOutcome::Completed(bytes) = &outcome
            && let Ok(output) = decode::<ToolEffectOutput>(bytes)
            && let Some(yielded) = output.script
        {
            return self.suspend_script(yielded, policies, bounds, grants);
        }
        if self
            .state
            .active_script_state
            .as_ref()
            .is_some_and(|s| s.outer.call.id == call_id)
        {
            self.state.active_script_state = None;
        }
        let event = match outcome {
            EffectOutcome::Completed(data) => match decode(&data) {
                Ok(output) => self.apply_tool_output(id, call_id, tool_name, output)?,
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
        if let Some(event) = event {
            self.record_tool_result(event)?;
        }
        self.advance_tools()
    }

    fn suspend_script(
        &mut self,
        mut yielded: ScriptYield,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        let outer_call_id = yielded.state.outer.call.id.clone();
        let mut calls = Vec::new();
        for call in yielded.calls {
            let id = format!("script-{outer_call_id}-{}", call.id);
            yielded.state.pending.insert(id.clone(), call.id);
            calls.push(crate::llm::ToolCall {
                id,
                name: call.function,
                arguments: call.arguments,
            });
        }
        self.state.active_script_state = Some(yielded.state);
        for call in &calls {
            self.append(ThreadEvent::ScriptToolCall {
                outer_call_id: outer_call_id.clone(),
                call: call.clone(),
            })?;
        }
        self.route_calls(calls, policies, bounds, grants)
    }

    fn record_tool_result(&mut self, event: ThreadEvent) -> Result<u64, AgentError> {
        if let ThreadEvent::ToolResult {
            call_id,
            output,
            is_error,
            ..
        } = &event
            && let Some(script) = &mut self.state.active_script_state
            && let Some(id) = script.pending.remove(call_id)
        {
            let outer_call_id = script.outer.call.id.clone();
            let time_ms = script.now_ms;
            script.settled.push(Settled {
                call_id: id,
                time_ms,
                outcome: if *is_error {
                    Err(output.to_string())
                } else {
                    Ok(output.clone())
                },
            });
            return self.append(ThreadEvent::ScriptToolResult {
                outer_call_id,
                call_id: call_id.clone(),
                output: output.clone(),
                is_error: *is_error,
            });
        }
        self.append(event)
    }

    fn apply_tool_output(
        &mut self,
        id: EffectId,
        call_id: String,
        tool_name: String,
        output: ToolEffectOutput,
    ) -> Result<Option<ThreadEvent>, AgentError> {
        if let (Some(at), Some(script)) =
            (output.completed_ms, self.state.active_script_state.as_mut())
        {
            script.now_ms = at;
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
                let suffix = hex::encode(id.0);
                self.request_approval(ApprovalRequest {
                    id: format!("question-{suffix}"),
                    kind: ApprovalKind::Question {
                        call_id,
                        tool_name,
                        prompt,
                    },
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

    fn apply_views(&mut self, mutations: Vec<ViewMutation>) -> Result<(), AgentError> {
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

    fn apply_watch(&mut self, directive: WatchDirective) -> Result<(), AgentError> {
        match directive {
            WatchDirective::Register(watch) => {
                let alarm = watch_alarm(&watch.id);
                match watch.trigger {
                    WatchTrigger::Timer { at } => {
                        self.state
                            .active_alarms
                            .insert(hex::encode(alarm.0), watch.id.clone());
                        self.directives.push(Directive::SetAlarm { id: alarm, at });
                    }
                    WatchTrigger::External { .. } => self.cancel_alarm(alarm),
                }
                self.state
                    .active_watches
                    .insert(watch.id.clone(), watch.clone());
                self.append(ThreadEvent::WatchRegistered(watch))?;
            }
            WatchDirective::Cancel(id) => {
                if self.state.active_watches.remove(&id).is_some() {
                    self.cancel_alarm(watch_alarm(&id));
                    self.append(ThreadEvent::WatchCancelled { id })?;
                }
            }
        }
        Ok(())
    }

    fn cancel_alarm(&mut self, alarm: AlarmId) {
        if self
            .state
            .active_alarms
            .remove(&hex::encode(alarm.0))
            .is_some()
        {
            self.directives.push(Directive::CancelAlarm { id: alarm });
        }
    }

    fn alarm(&mut self, id: AlarmId, at: u64) -> Result<(), AgentError> {
        let key = hex::encode(id.0);
        let watch = self
            .state
            .active_alarms
            .get(&key)
            .and_then(|id| self.state.active_watches.get(id))
            .filter(
                |watch| matches!(watch.trigger, WatchTrigger::Timer { at: timer } if at == timer),
            );
        if let Some(watch) = watch.cloned() {
            self.state.active_alarms.remove(&key);
            self.trigger_watch(watch, None)?;
        }
        Ok(())
    }

    fn trigger_external(&mut self, wake: WatchWake) -> Result<(), AgentError> {
        let watch = self
            .state
            .active_watches
            .get(&wake.id)
            .filter(|watch| matches!(watch.trigger, WatchTrigger::External { .. }));
        if let Some(watch) = watch.cloned() {
            self.trigger_watch(watch, Some(wake.payload))?;
        }
        Ok(())
    }

    fn trigger_watch(
        &mut self,
        watch: WatchRecord,
        payload: Option<Value>,
    ) -> Result<(), AgentError> {
        self.state.active_watches.remove(&watch.id);
        self.append(ThreadEvent::WatchTriggered {
            id: watch.id,
            reason: watch.reason,
            payload,
        })?;
        self.wake()
    }

    fn interrupt(
        &mut self,
        id: EffectId,
        started_epoch: u64,
        summary: &str,
    ) -> Result<(), AgentError> {
        self.append(ThreadEvent::InterruptNotice {
            effect_id: id.0,
            started_epoch,
            summary: summary.to_owned(),
        })?;
        Ok(())
    }
}

fn authorize(calls: Vec<ToolEffectInput>) -> Vec<ToolEffectInput> {
    calls
        .into_iter()
        .map(|mut call| {
            call.writes = crate::permissions::Writes::Anywhere;
            call
        })
        .collect()
}

fn get<T: DeserializeOwned>(tx: &ScopeTx, key: &[u8]) -> Result<Option<T>, AgentError> {
    tx.get(key)?.map(decode).transpose().map_err(Into::into)
}

fn failed_tool(call_id: String, tool_name: String, summary: String) -> ThreadEvent {
    ThreadEvent::ToolResult {
        call_id,
        tool_name,
        output: json!({"error": summary}),
        is_error: true,
        interrupted: false,
        view_id: None,
    }
}

fn watch_alarm(id: &str) -> AlarmId {
    AlarmId(identifier("octoii/v2/watch-alarm", id.as_bytes()))
}

fn identifier(domain: &'static str, input: &[u8]) -> [u8; 16] {
    *blake3::derive_key(domain, input)
        .first_chunk()
        .expect("ID fits in a BLAKE3 hash")
}
