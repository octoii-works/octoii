use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde_json::json;
use siphon_db::ScopeTx;
use siphon_durable::{Directive, EffectId, EffectOutcome};

use super::script::{SCRIPT_RESUME_TOPIC, script_parent};
use super::state::*;
use super::tools::authorize;
use super::{
    APPROVAL_TOPIC, AgentError, AutomationRunOutcome, INBOX_TOPIC, LLM_EFFECT_KIND,
    START_QUEUED_TURN_TOPIC, THREAD_SIGNAL_TOPIC, USER_CANCEL_TOPIC, USER_MESSAGE_TOPIC,
    USER_STEER_TOPIC, VIEW_INBOX_TOPIC, WATCH_TOPIC,
};
use crate::compaction::{
    COMPACT_EFFECT_KIND, CONTEXT_OVERFLOW, Compaction, CompactionInput, Retention,
};
use crate::llm::LlmResponse;
use crate::permissions::{Bounds, Grants};
use crate::schema::{INBOX, META, STATE, ThreadMeta, decode, encode, event_key, view_key};
use crate::view::DurableView;

#[derive(Clone, Copy)]
enum CompactionRequest {
    Overflow,
    User,
}

pub(super) struct Transition<'a> {
    pub(super) tx: &'a mut ScopeTx,
    pub(super) meta: ThreadMeta,
    pub(super) state: AgentState,
    pub(super) directives: Vec<Directive>,
    pub(super) ready_scripts: Vec<String>,
}

impl<'a> Transition<'a> {
    pub(super) fn new(tx: &'a mut ScopeTx) -> Result<Self, AgentError> {
        let meta = get(tx, META)?.ok_or(AgentError::Invalid("thread metadata missing"))?;
        let state = get(tx, STATE)?.unwrap_or_default();
        Ok(Self {
            tx,
            meta,
            state,
            directives: Vec::new(),
            ready_scripts: Vec::new(),
        })
    }

    pub(super) fn commit(self) -> Result<Vec<Directive>, AgentError> {
        self.tx.put(STATE, encode(&self.state)?);
        Ok(self.directives)
    }

    pub(super) fn append(&mut self, event: ThreadEvent) -> Result<u64, AgentError> {
        let seq = self.state.next_seq;
        self.state.next_seq = seq
            .checked_add(1)
            .ok_or(AgentError::Invalid("timeline overflow"))?;
        self.tx.put(event_key(seq), encode(&event)?);
        Ok(seq)
    }

    pub(super) fn signal(
        &mut self,
        topic: &[u8],
        payload: Bytes,
        policies: &BTreeMap<String, AgentToolPolicy>,
    ) -> Result<(), AgentError> {
        match topic {
            INBOX_TOPIC if payload.starts_with(INBOX) => {
                if let Some(item) = get::<InboxItem>(self.tx, &payload)? {
                    self.input(item, policies)?;
                    self.tx.delete(payload);
                }
            }
            VIEW_INBOX_TOPIC => {
                let notice: ViewInboxNotice = decode(&payload)?;
                if notice.key.starts_with(INBOX)
                    && let Some(InboxItem::SetViewVisibility { id, visibility }) =
                        get(self.tx, &notice.key)?
                    && notice.id == id
                {
                    if let Some(mut view) = get::<DurableView>(self.tx, &view_key(&id))? {
                        let open = visibility == ViewVisibility::Open;
                        if view.open != open {
                            view.open = open;
                            self.apply_views(vec![ViewMutation::Put(view)])?;
                        }
                    }
                    self.tx.delete(Bytes::from(notice.key));
                }
            }
            USER_MESSAGE_TOPIC | USER_STEER_TOPIC => self.steer(decode(&payload)?)?,
            USER_CANCEL_TOPIC => self.cancel()?,
            START_QUEUED_TURN_TOPIC => self.start_queued_turn()?,
            APPROVAL_TOPIC => self.resolve_approval(decode(&payload)?, policies)?,
            SCRIPT_RESUME_TOPIC => {
                if let Ok(outer_id) = std::str::from_utf8(&payload) {
                    self.resume_script(outer_id)?;
                }
            }
            WATCH_TOPIC => self.trigger_external(decode(&payload)?)?,
            THREAD_SIGNAL_TOPIC => {
                self.append(ThreadEvent::ThreadSignal(decode(&payload)?))?;
                self.wake()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn input(
        &mut self,
        item: InboxItem,
        policies: &BTreeMap<String, AgentToolPolicy>,
    ) -> Result<(), AgentError> {
        match item {
            InboxItem::SubmitMessage(message) | InboxItem::Steer(message) => self.steer(message),
            InboxItem::QueuedMessage(action) => {
                let was_empty = self.state.queued_messages.is_empty();
                if let Some(message) = action.apply(&mut self.state.queued_messages) {
                    return self.steer(message);
                }
                if was_empty {
                    self.start_pending_turn()?;
                }
                Ok(())
            }
            InboxItem::Cancel => self.cancel(),
            InboxItem::DiscardThread => {
                self.state.queued_messages.clear();
                self.cancel()
            }
            InboxItem::CompactContext => {
                if matches!(self.state.phase, AgentPhase::Idle | AgentPhase::Dormant) {
                    self.schedule_compaction(CompactionRequest::User)?;
                }
                Ok(())
            }
            InboxItem::ResolveApproval(resolution) => self.resolve_approval(resolution, policies),
            InboxItem::Watch(control) => self.control_watch(control),
            InboxItem::Signal(_) | InboxItem::SetViewVisibility { .. } => Err(AgentError::Invalid(
                "relay envelopes must be forwarded as native signals",
            )),
        }
    }

    fn steer(&mut self, message: UserMessage) -> Result<(), AgentError> {
        self.state.queued_inputs.push_back(message);
        self.start_pending_turn()
    }

    pub(super) fn wake(&mut self) -> Result<(), AgentError> {
        self.state.wake_pending = true;
        self.start_pending_turn()
    }

    pub(super) fn start_pending_turn(&mut self) -> Result<(), AgentError> {
        if !matches!(self.state.phase, AgentPhase::Idle | AgentPhase::Dormant) {
            return Ok(());
        }
        if self.state.wake_pending || !self.state.queued_inputs.is_empty() {
            self.schedule_llm()?;
        } else if !self.state.queued_messages.is_empty() {
            let head = self
                .tx
                .snapshot()
                .head()
                .ok_or(AgentError::Invalid("queued turn requires a thread head"))?;
            // Queue controls already accepted by Siphon run before a waiting message is sent.
            self.directives.push(Directive::SendSignal {
                target: head.scope_id,
                topic: Bytes::from_static(START_QUEUED_TURN_TOPIC),
                payload: Bytes::new(),
            });
        }
        Ok(())
    }

    fn start_queued_turn(&mut self) -> Result<(), AgentError> {
        if matches!(self.state.phase, AgentPhase::Idle | AgentPhase::Dormant)
            && let Some(entry) = self.state.queued_messages.pop_front()
        {
            self.state.active_turn_id = Some(self.append(entry.message.into())?);
            self.schedule_llm()?;
        }
        Ok(())
    }

    fn cancel(&mut self) -> Result<(), AgentError> {
        let effects = std::mem::take(&mut self.state.pending_effects);
        let mut cancelled = BTreeSet::new();
        for (id, effect) in effects {
            self.directives.push(Directive::CancelEffect { id });
            match effect {
                PendingEffectMeta::Tool { input } => {
                    cancelled.insert(input.call.id.clone());
                    self.cancelled_tool(input.call.id, input.call.name)?;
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
            .chain(std::mem::take(&mut self.state.queued_approvals));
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
        for (outer_id, slot) in std::mem::take(&mut self.state.active_scripts) {
            self.tx.delete(super::script_key(&outer_id));
            if !cancelled.contains(&outer_id) {
                self.cancelled_tool(outer_id, slot.outer.call.name)?;
            }
        }
        self.stop_watch_runs();
        self.state.queued_inputs.clear();
        self.state.wake_pending = false;
        self.state.dormancy_requested = false;
        self.state.phase = AgentPhase::Idle;
        self.state.active_turn_id = None;
        self.append(ThreadEvent::TurnCancelled)?;
        self.start_pending_turn()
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

    pub(super) fn schedule_llm(&mut self) -> Result<(), AgentError> {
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
        self.start_watch_runs(turn_id);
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

    pub(super) fn effect_id(&self, domain: &'static str, seed: &[u8]) -> EffectId {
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

    pub(super) fn finish_effect(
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
            PendingEffectMeta::Compact | PendingEffectMeta::ManualCompact => match outcome {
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
                    match effect {
                        PendingEffectMeta::Compact => self.schedule_llm(),
                        _ => self.finish_turn(AutomationRunOutcome::Succeeded),
                    }
                }
                EffectOutcome::Interrupted { started_epoch } => {
                    self.interrupt(id, started_epoch, "Compaction interrupted")?;
                    self.finish_turn(AutomationRunOutcome::Interrupted)
                }
                EffectOutcome::Failed(bytes) => {
                    self.llm_failed(String::from_utf8_lossy(&bytes).into_owned())
                }
            },
            PendingEffectMeta::Review { calls } => {
                let decision = match outcome {
                    EffectOutcome::Completed(bytes) => decode::<ReviewDecision>(&bytes).ok(),
                    _ => None,
                };
                match decision {
                    Some(decision) if decision.approved => self.schedule_tools(authorize(calls))?,
                    decision => self.request_reviewed_approval(
                        ApprovalKind::ToolCalls(calls),
                        decision.map(|review| review.reason),
                    )?,
                }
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
            PendingEffectMeta::Tool { input } => {
                self.finish_tool(id, input, outcome, policies, bounds, grants)
            }
        }
    }

    fn schedule_compaction(&mut self, request: CompactionRequest) -> Result<(), AgentError> {
        if self.state.next_seq == 0 {
            return self.llm_failed("context has no compactable completed step".into());
        }
        let (domain, meta, retention) = match request {
            CompactionRequest::Overflow => (
                "octoii/v2/compact",
                PendingEffectMeta::Compact,
                Retention::TokenBudget {
                    initiating_user: self.state.active_turn_id,
                },
            ),
            CompactionRequest::User => (
                "octoii/v2/requested-compact",
                PendingEffectMeta::ManualCompact,
                Retention::LatestTurn,
            ),
        };
        let input = CompactionInput {
            model: self.meta.model.clone(),
            window_start: self.state.active_window_start,
            retention,
        };
        let id = self.effect_id(domain, COMPACT_EFFECT_KIND);
        self.state.pending_effects.insert(id, meta);
        self.state.phase = AgentPhase::RunningLlm;
        self.directives.push(Directive::ScheduleEffect {
            id,
            kind: Bytes::from_static(COMPACT_EFFECT_KIND),
            payload: encode(&input)?,
        });
        Ok(())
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
                return self.schedule_compaction(CompactionRequest::Overflow);
            }
            EffectOutcome::Failed(error) => {
                return self.llm_failed(String::from_utf8_lossy(&error).into_owned());
            }
            EffectOutcome::Interrupted { started_epoch } => {
                self.interrupt(id, started_epoch, "LLM generation interrupted")?;
                return self.finish_turn(AutomationRunOutcome::Interrupted);
            }
        };
        let mut ids = BTreeSet::new();
        if response.tool_calls.len() > 32
            || response.tool_calls.iter().any(|call| {
                call.id.is_empty()
                    || call.id.len() > 128
                    || call.name.len() > 128
                    || !ids.insert(call.id.as_str())
            })
            || ids
                .iter()
                .any(|id| script_parent(id).is_some_and(|parent| ids.contains(parent)))
        {
            return self.llm_failed("LLM response included invalid tool calls".into());
        }

        self.state.live_watermark = self
            .state
            .live_watermark
            .max(response.live_watermark.unwrap_or(0));
        let calls = response.tool_calls.clone();
        self.append(ThreadEvent::AssistantTurn(response))?;
        if calls.is_empty() {
            if !self.state.queued_inputs.is_empty() {
                return self.schedule_llm();
            }
            return self.finish_turn(AutomationRunOutcome::Succeeded);
        }

        for call in &calls {
            self.append(ThreadEvent::ToolCall(call.clone()))?;
        }
        self.route_calls(calls, Invocation::Direct, policies, bounds, grants)
    }

    fn llm_failed(&mut self, summary: String) -> Result<(), AgentError> {
        self.append(ThreadEvent::TurnFailed { summary })?;
        self.finish_turn(AutomationRunOutcome::Failed)
    }

    fn finish_turn(&mut self, outcome: AutomationRunOutcome) -> Result<(), AgentError> {
        self.state.phase = AgentPhase::Idle;
        self.mark_turn_completed(outcome);
        self.start_pending_turn()
    }

    pub(super) fn mark_turn_completed(&mut self, outcome: AutomationRunOutcome) {
        if let Some(turn_id) = self.state.active_turn_id.take() {
            self.settle_watch_runs(turn_id, outcome);
            self.state.completed_turn = self.state.next_seq.checked_sub(1);
        }
    }

    pub(super) fn interrupt(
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

pub(super) fn get<T: DeserializeOwned>(tx: &ScopeTx, key: &[u8]) -> Result<Option<T>, AgentError> {
    tx.get(key)?.map(decode).transpose().map_err(Into::into)
}
