use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde_json::json;
use siphon_durable::{
    CheckpointRetention, Directive, DurableLimits, DurableScope, EffectId, EffectOutcome, TurnCx,
};
use siphon_store::{DeviceId, ScopeId};

use super::script::{SCRIPT_RESUME_TOPIC, script_parent};
use super::state::*;
use super::tools::authorize;
use super::{
    AgentError, AutomationRunOutcome, INBOX_TOPIC, LLM_EFFECT_KIND, LOCAL_INBOX_TOPIC,
    START_PENDING_TURN_TOPIC, THREAD_SETTLED_TOPIC, THREAD_SIGNAL_TOPIC, USER_CANCEL_TOPIC,
    USER_MESSAGE_TOPIC, USER_STEER_TOPIC, WATCH_TOPIC, turn_checkpoint,
};
use crate::compaction::{
    COMPACT_EFFECT_KIND, CONTEXT_OVERFLOW, Compaction, CompactionInput, Retention,
};
use crate::llm::LlmResponse;
use crate::permissions::{Bounds, Grants};
use crate::schema::{INBOX, META, STATE, ThreadMeta, decode, encode, view_key};
use crate::view::DurableView;

#[derive(Clone, Copy)]
enum CompactionRequest {
    Overflow,
    User,
}

pub(super) struct Transition<'a, 'scope, S> {
    pub(super) cx: &'a mut TurnCx<'scope, S>,
    pub(super) scope_id: ScopeId,
    pub(super) now_ms: &'a dyn Fn() -> u64,
    pub(super) approval_epoch: Option<u64>,
    pub(super) authorize_approval: &'a dyn Fn(DeviceId) -> bool,
    pub(super) interceptor: Option<&'a dyn super::TurnInterceptor>,
    pub(super) meta: ThreadMeta,
    pub(super) state: AgentState,
    pub(super) ready_scripts: Vec<String>,
}

impl<'a, 'scope, S: DurableScope> Transition<'a, 'scope, S> {
    pub(super) async fn new(
        cx: &'a mut TurnCx<'scope, S>,
        scope_id: ScopeId,
        now_ms: &'a dyn Fn() -> u64,
        approval_epoch: Option<u64>,
        authorize_approval: &'a dyn Fn(DeviceId) -> bool,
        interceptor: Option<&'a dyn super::TurnInterceptor>,
    ) -> Result<Self, AgentError> {
        let meta = get(cx, META)
            .await?
            .ok_or(AgentError::Invalid("thread metadata missing"))?;
        let state = get(cx, STATE).await?.unwrap_or_default();
        Ok(Self {
            cx,
            scope_id,
            now_ms,
            approval_epoch,
            authorize_approval,
            interceptor,
            meta,
            state,
            ready_scripts: Vec::new(),
        })
    }

    pub(super) fn commit(mut self) -> Result<(), AgentError> {
        #[cfg(any(test, debug_assertions))]
        self.verify_pending_scripts()?;
        if let Some(completed_turn) = self.state.settled_turn() {
            for sub in std::mem::take(&mut self.state.settlement_subscribers) {
                if completed_turn <= sub.after_turn.unwrap_or(0) {
                    self.state.settlement_subscribers.push(sub);
                    continue;
                }
                self.cx.directive(Directive::SendSignal {
                    target: sub.subscriber,
                    topic: Bytes::from_static(THREAD_SETTLED_TOPIC),
                    payload: encode(&ChildSettlement {
                        child: self.scope_id,
                        interest: sub.interest,
                        completed_turn,
                    })?,
                });
            }
        }
        self.cx.put(STATE, encode(&self.state)?)?;
        Ok(())
    }

    pub(super) async fn append(&mut self, mut event: ThreadEvent) -> Result<u64, AgentError> {
        let excerpt = match &mut event {
            ThreadEvent::AssistantTurn(response) => {
                response.turn_id = self.state.active_turn_id;
                crate::catalog::bounded_excerpt(
                    &response.text,
                    crate::catalog::SUMMARY_EXCERPT_MAX_CHARS,
                )
            }

            ThreadEvent::UserMessage { parts, .. } => parts.iter().find_map(|part| match part {
                MessagePart::Content(crate::llm::InputContent::InputText { text }) => {
                    crate::catalog::bounded_excerpt(text, crate::catalog::SUMMARY_EXCERPT_MAX_CHARS)
                }
                _ => None,
            }),
            _ => None,
        };
        if excerpt.is_some() {
            self.state.latest_excerpt = excerpt;
        }
        Ok(self.cx.emit(encode(&event)?).await?)
    }

    pub(super) async fn signal(
        &mut self,
        topic: &[u8],
        payload: Bytes,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        match topic {
            INBOX_TOPIC => {
                self.input(decode(&payload)?, policies, bounds, grants)
                    .await?
            }
            LOCAL_INBOX_TOPIC if payload.starts_with(INBOX) => {
                if let Some(item) = get::<InboxItem>(self.cx, &payload).await? {
                    self.input(item, policies, bounds, grants).await?;
                    self.cx.delete(payload)?;
                }
            }
            USER_MESSAGE_TOPIC => self.receive_message(decode(&payload)?).await?,
            USER_STEER_TOPIC => self.steer(decode(&payload)?).await?,
            USER_CANCEL_TOPIC => self.cancel().await?,
            START_PENDING_TURN_TOPIC => self.start_deferred_turn().await?,
            SCRIPT_RESUME_TOPIC => {
                if let Ok(outer_id) = std::str::from_utf8(&payload) {
                    self.resume_script(outer_id).await?;
                }
            }
            WATCH_TOPIC => self.trigger_external(decode(&payload)?).await?,
            THREAD_SIGNAL_TOPIC => {
                let Ok(signal) = decode::<ThreadSignal>(&payload) else {
                    return Ok(());
                };
                // Metadata and delivery share the leased target transaction.
                if crate::verify::StateVerifier::tool_authority(signal.caller_mode, self.meta.mode)
                    .is_err()
                {
                    return Ok(());
                }
                if signal.action == ThreadDispatchAction::Cancel {
                    return self.cancel().await;
                }
                if let Some(cursor) = signal.settlement_request {
                    self.subscribe_settlement(SettlementSubscription {
                        subscriber: signal.sender,
                        interest: SettlementInterest::Dispatch(cursor),
                        after_turn: self.state.completed_turn,
                    });
                }
                let sender_id = hex::encode(signal.sender.0);
                let seq = match signal.kind {
                    ThreadDispatchKind::Message | ThreadDispatchKind::MergeBack => {
                        let direction = if signal.kind == ThreadDispatchKind::MergeBack {
                            PeerExchangeDirection::MergedBack
                        } else {
                            PeerExchangeDirection::Received
                        };
                        let excerpt = crate::catalog::bounded_excerpt(
                            &signal.text,
                            PEER_EXCHANGE_EXCERPT_MAX_CHARS,
                        )
                        .unwrap_or_default();
                        self.append(ThreadEvent::PeerExchange {
                            direction,
                            peer_thread: signal
                                .merge_source
                                .map_or(sender_id, |id| hex::encode(id.0)),
                            excerpt,
                            message: Some(PeerMessage {
                                sender: signal.sender,
                                merge_source: signal.merge_source,
                                text: signal.text,
                            }),
                            artifact_ids: signal.artifacts,
                            diff_stat: None,
                        })
                        .await?
                    }
                    ThreadDispatchKind::Delegate | ThreadDispatchKind::Fork => {
                        self.append(ThreadEvent::ThreadSignal(json!({
                            "sender": sender_id,
                            "text": signal.text,
                            "handoff": signal.handoff,
                            "artifact_ids": signal.artifacts,
                        })))
                        .await?
                    }
                };
                self.wake(seq).await?;
            }
            super::SETTLEMENT_SUBSCRIPTION_TOPIC => match decode::<SettlementUpdate>(&payload)? {
                SettlementUpdate::Subscribe(sub) => self.subscribe_settlement(sub),
                SettlementUpdate::Unsubscribe {
                    subscriber,
                    interest,
                } => {
                    self.state
                        .settlement_subscribers
                        .retain(|sub| sub.subscriber != subscriber || sub.interest != interest);
                }
            },
            THREAD_SETTLED_TOPIC => {
                let settlement = ChildSettlement::decode(&payload)?;
                match settlement.interest {
                    SettlementInterest::Dispatch(cursor) => {
                        let key = (hex::encode(settlement.child.0), cursor);
                        if let Some((child_id, _)) = self.state.pending_dispatches.take(&key) {
                            let seq = self
                                .append(ThreadEvent::ChildSettled {
                                    child_id,
                                    completed_turn: settlement.completed_turn,
                                })
                                .await?;
                            self.wake(seq).await?;
                        }
                    }
                    SettlementInterest::Watch { id, generation } => {
                        self.trigger_thread_settled(
                            &id,
                            generation,
                            settlement.child,
                            settlement.completed_turn,
                        )
                        .await?
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn input(
        &mut self,
        item: InboxItem,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        match item {
            InboxItem::SubmitMessage(message) => self.receive_message(message).await,
            InboxItem::Steer(message) => self.steer(message).await,
            InboxItem::QueuedMessage(action) => {
                let was_empty = self.state.queued_messages.is_empty();
                if let Some(message) = action.apply(&mut self.state.queued_messages) {
                    return self.receive_message(message).await;
                }
                if was_empty {
                    self.start_pending_turn().await?;
                }
                Ok(())
            }
            InboxItem::Cancel => self.cancel().await,
            InboxItem::DiscardThread => {
                self.state.queued_messages.clear();
                self.cancel().await
            }
            InboxItem::CompactContext => {
                if matches!(self.state.phase, AgentPhase::Idle | AgentPhase::Dormant) {
                    self.schedule_compaction(CompactionRequest::User).await?;
                }
                Ok(())
            }
            InboxItem::CodeMode(intent) => {
                self.begin_code_mode(intent, policies, bounds, grants).await
            }
            InboxItem::ResolveApproval(resolution) => {
                self.resolve_approval(resolution, policies).await
            }
            InboxItem::Watch(control) => self.control_watch(control).await,
            InboxItem::KeepAdvisory { id } => {
                let key = crate::advisory::advisory_key(&id)
                    .ok_or(AgentError::Invalid("invalid advisory identity"))?;
                if let Some(mut advisory) = get::<crate::advisory::Advisory>(self.cx, &key).await?
                    && advisory.keep()
                {
                    self.cx.put(key, encode(&advisory)?)?;
                }
                Ok(())
            }
            InboxItem::SetViewVisibility { id, visibility } => {
                if let Some(mut view) = get::<DurableView>(self.cx, &view_key(&id)).await? {
                    let open = visibility == ViewVisibility::Open;
                    if view.open != open {
                        view.open = open;
                        self.apply_views(vec![ViewMutation::Put(view)]).await?;
                    }
                }
                Ok(())
            }
            InboxItem::Signal(_) => Err(AgentError::Invalid(
                "relay envelopes must be forwarded as native signals",
            )),
        }
    }

    async fn steer(&mut self, message: UserMessage) -> Result<(), AgentError> {
        if let Some((turn_id, instance)) = self.active_harness() {
            return self.steer_harness(turn_id, instance, message).await;
        }
        self.receive_message(message).await
    }

    async fn receive_message(&mut self, message: UserMessage) -> Result<(), AgentError> {
        if let Some(uncertainty) = self.state.harness_uncertain {
            self.state.queued_inputs.push_front(message);
            return match uncertainty {
                crate::harness::HarnessUncertainty::Turn => self.schedule_llm().await,
                crate::harness::HarnessUncertainty::Interaction => Ok(()),
            };
        }
        self.state.queued_inputs.push_back(message);
        self.start_pending_turn().await
    }

    pub(super) async fn wake(&mut self, seq: u64) -> Result<(), AgentError> {
        self.state.pending_wake.get_or_insert(seq);
        self.start_pending_turn().await
    }

    pub(super) async fn start_pending_turn(&mut self) -> Result<(), AgentError> {
        if self.state.harness_uncertain.is_some()
            || !matches!(self.state.phase, AgentPhase::Idle | AgentPhase::Dormant)
        {
            return Ok(());
        }
        if self.state.pending_wake.is_some() || !self.state.queued_inputs.is_empty() {
            self.schedule_llm().await?;
        } else {
            self.defer_pending_turn();
        }
        Ok(())
    }

    async fn start_deferred_turn(&mut self) -> Result<(), AgentError> {
        if self.state.harness_uncertain.is_some()
            || !matches!(self.state.phase, AgentPhase::Idle | AgentPhase::Dormant)
        {
            return Ok(());
        }
        if self.state.pending_wake.is_none()
            && self.state.queued_inputs.is_empty()
            && let Some(entry) = self.state.queued_messages.pop_front()
        {
            self.state.queued_inputs.push_back(entry.message);
        }
        if self.state.pending_wake.is_some() || !self.state.queued_inputs.is_empty() {
            self.schedule_llm().await?;
        }
        Ok(())
    }

    pub(super) fn defer_pending_turn(&mut self) {
        if self.state.pending_wake.is_some()
            || !self.state.queued_inputs.is_empty()
            || !self.state.queued_messages.is_empty()
        {
            // A separate transaction pins the completed turn and lets queued controls run first.
            self.cx.directive(Directive::SendSignal {
                target: self.scope_id,
                topic: Bytes::from_static(START_PENDING_TURN_TOPIC),
                payload: Bytes::new(),
            });
        }
    }

    async fn cancel(&mut self) -> Result<(), AgentError> {
        if self.harness_interrupt_pending().await? {
            return Ok(());
        }
        self.state.thread_change = None;
        let harness = self.active_harness();
        let effects = std::mem::take(&mut self.state.pending_effects);
        let mut cancelled = BTreeSet::new();
        for (id, effect) in effects {
            self.cx.directive(Directive::CancelEffect { id });
            match effect {
                PendingEffectMeta::Harness => self.abandon_harness_dispatch(id).await?,
                PendingEffectMeta::Tool { input }
                | PendingEffectMeta::ManagedReconciliation { input } => {
                    cancelled.insert(input.call.id.clone());
                    self.cancelled_tool(input.call.id, input.call.name).await?;
                }
                PendingEffectMeta::Review { calls } | PendingEffectMeta::Grant { calls } => {
                    for call in calls {
                        cancelled.insert(call.call.id.clone());
                        self.cancelled_tool(call.call.id, call.call.name).await?;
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
                        self.cancelled_tool(entry.call.id, entry.call.name).await?;
                    }
                }
                ApprovalKind::Question {
                    call_id, tool_name, ..
                } => {
                    self.cancelled_tool(call_id, tool_name).await?;
                }
                ApprovalKind::SecretRequest { call, .. } => {
                    self.cancelled_tool(call.call.id, call.call.name).await?;
                }
                ApprovalKind::Harness(_) => {}
            }
        }
        for outer_id in self
            .state
            .active_scripts
            .keys()
            .cloned()
            .collect::<Vec<_>>()
        {
            let tool_name = self.state.active_scripts[&outer_id].outer.call.name.clone();
            self.close_script(&outer_id).await?;
            if !cancelled.contains(&outer_id) {
                self.cancelled_tool(outer_id, tool_name).await?;
            }
        }
        self.stop_watch_runs();
        self.state.queued_inputs.clear();
        self.state.pending_wake = None;
        self.state.dormancy_requested = false;
        if let Some((turn_id, instance)) = harness {
            self.schedule_harness(turn_id, instance, crate::harness::HarnessAction::Interrupt)
                .await?;
            return Ok(());
        }
        self.state.phase = AgentPhase::Idle;
        self.append(ThreadEvent::TurnCancelled).await?;
        self.mark_turn_completed(AutomationRunOutcome::Stopped)
            .await?;
        self.defer_pending_turn();
        Ok(())
    }

    async fn cancelled_tool(
        &mut self,
        call_id: String,
        tool_name: String,
    ) -> Result<(), AgentError> {
        self.record_tool_result(ThreadEvent::ToolResult {
            call_id,
            tool_name,
            output: json!({"error": "turn cancelled"}),
            is_error: true,
            interrupted: true,
            view_id: None,
            duration_ms: None,
            file_diff: None,
        })
        .await?;
        Ok(())
    }

    pub(super) async fn schedule_llm(&mut self) -> Result<(), AgentError> {
        let mut first_input = None;
        for message in std::mem::take(&mut self.state.queued_inputs) {
            let seq = self.append(message.into()).await?;
            first_input.get_or_insert(seq);
        }
        let through_seq = self.cx.event_cursor().await?;
        if through_seq == 0 {
            return Err(AgentError::Invalid("LLM turn requires a timeline event"));
        }
        let turn_id = if let Some(turn_id) = self.state.active_turn_id {
            turn_id
        } else {
            let turn_id = first_input
                .or(self.state.pending_wake)
                .ok_or(AgentError::Invalid(
                    "new LLM turn requires an input or wake event",
                ))?;
            self.cx
                .checkpoint_retention(CheckpointRetention::keep_latest(
                    NonZeroUsize::new(DurableLimits::DEFAULT.max_checkpoints)
                        .expect("nonzero checkpoint cap"),
                )?);
            self.cx.checkpoint(turn_checkpoint(turn_id)?);
            self.state.active_turn_id = Some(turn_id);
            turn_id
        };
        self.start_watch_runs(turn_id);
        if let crate::driver::DriverBinding::External { instance, .. } = &self.meta.driver_binding {
            let replace_uncertain = self.state.harness_uncertain.take().is_some();
            self.state.pending_wake = None;
            self.state.dormancy_requested = false;
            return self
                .schedule_harness(
                    turn_id,
                    instance.clone(),
                    crate::harness::HarnessAction::Start { replace_uncertain },
                )
                .await;
        }
        let input = LlmTurnInput {
            turn_id,
            through_seq,
            active_window_start: self.state.active_window_start,
            model: self.meta.model.clone(),
            workspace_id: self.meta.workspace_id.clone(),
            audience: self.meta.audience,
        };
        let id = self
            .effect_id("octoii/v1/llm-effect", LLM_EFFECT_KIND)
            .await?;
        self.state
            .pending_effects
            .insert(id, PendingEffectMeta::Llm);
        self.state.phase = AgentPhase::RunningLlm;
        self.state.pending_wake = None;
        self.state.dormancy_requested = false;
        self.cx.directive(Directive::ScheduleEffect {
            id,
            kind: Bytes::from_static(LLM_EFFECT_KIND),
            payload: encode(&input)?,
        });
        Ok(())
    }

    pub(super) async fn effect_id(
        &self,
        domain: &'static str,
        seed: &[u8],
    ) -> Result<EffectId, AgentError> {
        let thread = blake3::hash(self.meta.thread_id.as_bytes());
        let mut material = blake3::Hasher::new_derive_key(domain);
        material.update(thread.as_bytes());
        material.update(&self.cx.event_cursor().await?.to_be_bytes());
        material.update(seed);
        Ok(EffectId(
            *material
                .finalize()
                .as_bytes()
                .first_chunk()
                .expect("effect ID fits in a BLAKE3 hash"),
        ))
    }

    pub(super) async fn finish_effect(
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
            PendingEffectMeta::Llm => self.finish_llm(id, outcome, policies, bounds, grants).await,
            PendingEffectMeta::Harness => self.finish_harness(id, outcome).await,
            PendingEffectMeta::Compact | PendingEffectMeta::ManualCompact => match outcome {
                EffectOutcome::Completed(bytes) => {
                    let recap: Compaction = decode(&bytes)?;
                    if recap.cut.from <= self.state.active_window_start
                        || recap.cut.from > self.cx.event_cursor().await?
                    {
                        return self
                            .llm_failed("compaction did not advance the window".into())
                            .await;
                    }
                    self.state.active_window_start = recap.cut.from;
                    self.append(ThreadEvent::CompactionRecap {
                        cut: recap.cut,
                        summary: recap.summary,
                    })
                    .await?;
                    match effect {
                        PendingEffectMeta::Compact => self.schedule_llm().await,
                        _ => self.finish_turn(AutomationRunOutcome::Succeeded).await,
                    }
                }
                EffectOutcome::Interrupted { started_epoch } => {
                    self.interrupt(id, started_epoch, "Compaction interrupted")
                        .await?;
                    self.finish_turn(AutomationRunOutcome::Interrupted).await
                }
                EffectOutcome::Failed(bytes) => {
                    self.llm_failed(String::from_utf8_lossy(&bytes).into_owned())
                        .await
                }
            },
            PendingEffectMeta::Review { mut calls } => {
                let decision = match outcome {
                    EffectOutcome::Completed(bytes) => decode::<ReviewDecision>(&bytes).ok(),
                    _ => None,
                };
                match decision {
                    Some(decision) if decision.approved => {
                        for call in &mut calls {
                            call.approval_requirement = None;
                        }
                        self.schedule_tools(authorize(calls)).await?
                    }
                    decision => {
                        self.request_reviewed_approval(
                            ApprovalKind::ToolCalls(calls),
                            decision.map(|review| review.reason),
                        )
                        .await?
                    }
                }
                self.advance_tools().await
            }
            PendingEffectMeta::Grant { calls } => {
                match outcome {
                    EffectOutcome::Completed(bytes) => {
                        grants.add(decode(&bytes)?);
                        self.schedule_tools(authorize(calls)).await?;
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
                                duration_ms: None,
                                file_diff: None,
                            })
                            .await?;
                        }
                    }
                }
                self.advance_tools().await
            }
            PendingEffectMeta::Tool { input }
                if input.managed_approval.is_some()
                    && matches!(outcome, EffectOutcome::Interrupted { .. }) =>
            {
                self.reconcile_managed_tool(input).await
            }
            PendingEffectMeta::Tool { input }
            | PendingEffectMeta::ManagedReconciliation { input } => {
                self.finish_tool(id, input, outcome, policies, bounds, grants)
                    .await
            }
        }
    }

    async fn schedule_compaction(&mut self, request: CompactionRequest) -> Result<(), AgentError> {
        if self.cx.event_cursor().await? == 0 {
            return self
                .llm_failed("context has no compactable completed step".into())
                .await;
        }
        let (domain, meta, retention) = match request {
            CompactionRequest::Overflow => (
                "octoii/v1/compact",
                PendingEffectMeta::Compact,
                Retention::TokenBudget {
                    initiating_user: self.state.active_turn_id,
                },
            ),
            CompactionRequest::User => (
                "octoii/v1/requested-compact",
                PendingEffectMeta::ManualCompact,
                Retention::LatestTurn,
            ),
        };
        let input = CompactionInput {
            model: self.meta.model.clone(),
            window_start: self.state.active_window_start,
            retention,
        };
        let id = self.effect_id(domain, COMPACT_EFFECT_KIND).await?;
        self.state.pending_effects.insert(id, meta);
        self.state.phase = AgentPhase::RunningLlm;
        self.cx.directive(Directive::ScheduleEffect {
            id,
            kind: Bytes::from_static(COMPACT_EFFECT_KIND),
            payload: encode(&input)?,
        });
        Ok(())
    }

    async fn finish_llm(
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
                Err(error) => {
                    return self
                        .llm_failed(format!("invalid LLM response: {error}"))
                        .await;
                }
            },
            EffectOutcome::Failed(error) if error.as_ref() == CONTEXT_OVERFLOW => {
                return self.schedule_compaction(CompactionRequest::Overflow).await;
            }
            EffectOutcome::Failed(error) => {
                return self
                    .llm_failed(String::from_utf8_lossy(&error).into_owned())
                    .await;
            }
            EffectOutcome::Interrupted { started_epoch } => {
                self.interrupt(id, started_epoch, "LLM generation interrupted")
                    .await?;
                return self.finish_turn(AutomationRunOutcome::Interrupted).await;
            }
        };
        let mut ids = BTreeSet::new();
        if response.tool_calls.len() > 32
            || response.tool_calls.iter().any(|call| {
                call.id.is_empty()
                    || call.id.len() > 128
                    || call.id.starts_with(super::codemode::OUTER_PREFIX)
                    || call.name.len() > 128
                    || !ids.insert(call.id.as_str())
            })
            || ids
                .iter()
                .any(|id| script_parent(id).is_some_and(|parent| ids.contains(parent)))
        {
            return self
                .llm_failed("LLM response included invalid tool calls".into())
                .await;
        }

        self.state.live_watermark = self
            .state
            .live_watermark
            .max(response.live_watermark.unwrap_or(0));
        let calls = response.tool_calls.clone();
        self.append(ThreadEvent::AssistantTurn(response)).await?;
        if calls.is_empty() {
            if !self.state.queued_inputs.is_empty() {
                return self.schedule_llm().await;
            }
            return self.finish_turn(AutomationRunOutcome::Succeeded).await;
        }

        for call in &calls {
            self.append(ThreadEvent::ToolCall(call.clone())).await?;
        }
        self.route_calls(
            calls,
            crate::declarations::ToolCaller::from(&self.meta.driver_binding),
            Invocation::Direct,
            policies,
            bounds,
            grants,
        )
        .await
    }

    pub(super) async fn llm_failed(&mut self, summary: String) -> Result<(), AgentError> {
        self.append(ThreadEvent::TurnFailed { summary }).await?;
        self.finish_turn(AutomationRunOutcome::Failed).await
    }

    pub(super) async fn finish_turn(
        &mut self,
        outcome: AutomationRunOutcome,
    ) -> Result<(), AgentError> {
        self.state.phase = AgentPhase::Idle;
        self.mark_turn_completed(outcome).await?;
        self.defer_pending_turn();
        Ok(())
    }

    pub(super) async fn mark_turn_completed(
        &mut self,
        outcome: AutomationRunOutcome,
    ) -> Result<(), AgentError> {
        if let Some(turn_id) = self.state.active_turn_id.take() {
            self.settle_watch_runs(turn_id, outcome);
            let completed_turn = self.cx.event_cursor().await?;
            self.state.completed_turn = Some(completed_turn);
            self.state.completed_turn_outcome = Some(outcome);
        }
        Ok(())
    }

    pub(super) async fn interrupt(
        &mut self,
        id: EffectId,
        started_epoch: u64,
        summary: &str,
    ) -> Result<(), AgentError> {
        self.append(ThreadEvent::InterruptNotice {
            effect_id: id.0,
            started_epoch,
            summary: summary.to_owned(),
        })
        .await?;
        Ok(())
    }
}

pub(super) async fn get<T: DeserializeOwned>(
    cx: &TurnCx<'_, impl DurableScope>,
    key: &[u8],
) -> Result<Option<T>, AgentError> {
    cx.get(key)
        .await?
        .map(|value| decode(value.as_ref()))
        .transpose()
        .map_err(Into::into)
}
