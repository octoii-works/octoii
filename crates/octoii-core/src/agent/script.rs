use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use serde_json::json;
use siphon_durable::{Directive, DurableScope};

use super::AgentError;
use super::state::*;
use super::tools::failed_tool;
use super::transition::{Transition, get};
use crate::llm::ToolCall;
use crate::permissions::{Bounds, Grants};
use crate::schema::{encode, named_key};

pub(super) const SCRIPT_RESUME_TOPIC: &[u8] = b"octoii.script.resume";
const SCRIPT_CALL_PREFIX: &str = "script-";
const MAX_BATCH_CALLS: usize = 32;
const MAX_CHECKPOINT_BYTES: usize = 48 * 1024;

pub fn script_key(outer_call_id: &str) -> Bytes {
    named_key("script/", outer_call_id)
}

pub fn script_call_id(outer_id: &str, id: u32) -> String {
    format!("{SCRIPT_CALL_PREFIX}{outer_id}-{id}")
}

pub(super) fn script_parent(call_id: &str) -> Option<&str> {
    let (outer_id, suffix) = call_id.strip_prefix(SCRIPT_CALL_PREFIX)?.rsplit_once('-')?;
    let id = suffix.parse::<u32>().ok()?;
    (suffix == id.to_string()).then_some(outer_id)
}

impl<S: DurableScope> Transition<'_, '_, S> {
    #[cfg(any(test, debug_assertions))]
    pub(super) fn verify_pending_scripts(&self) -> Result<(), AgentError> {
        for (outer_id, slot) in &self.state.active_scripts {
            if &slot.outer.call.id != outer_id
                || !slot.outer.call.arguments.is_null()
                || slot
                    .pending
                    .iter()
                    .any(|(id, number)| id != &script_call_id(outer_id, *number))
            {
                return Err(AgentError::Invalid("inconsistent pending script route"));
            }
            crate::verify::StateVerifier::script_pending(
                slot.pending.values().copied(),
                slot.pending_batch.iter().map(|record| record.call_id),
                slot.last_call_id,
            )
            .map_err(|_| AgentError::Invalid("inconsistent pending script identities"))?;
        }
        Ok(())
    }

    pub(super) async fn suspend_script(
        &mut self,
        outer: ToolEffectInput,
        mut output: ToolEffectOutput,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        if matches!(outer.invocation, Invocation::Script) || outer.call.name != "execute" {
            self.record_tool_result(failed_tool(
                outer.call.id,
                outer.call.name,
                "only a direct execute call may produce a script step".into(),
            ))
            .await?;
            return self.advance_tools().await;
        }

        let yielded = output.script.take().expect("script step output");
        let outer_id = outer.call.id.clone();
        match (self.state.active_scripts.get(&outer_id), yielded.checkpoint) {
            (None, Some(checkpoint))
                if checkpoint.history == ScriptHistory::default()
                    && checkpoint.generation == 0
                    && checkpoint.call_base == 0 =>
            {
                let encoded = encode(&checkpoint)?;
                if encoded.len() > MAX_CHECKPOINT_BYTES {
                    return self
                        .fail_script(outer, "script checkpoint exceeds its budget")
                        .await;
                }
                self.cx.put(script_key(&outer_id), encoded)?;
                let mut route = outer.clone();
                route.call.arguments = serde_json::Value::Null;
                // Resuming the persisted VM performs no new outer tool invocation.
                route.approval_requirement = None;
                route.approval = None;
                self.state.active_scripts.insert(
                    outer_id.clone(),
                    ScriptSlot {
                        outer: route,
                        pending: BTreeMap::new(),
                        pending_batch: Vec::new(),
                        now_ms: checkpoint.began_ms,
                        last_call_id: None,
                        last_progress_id: 0,
                        generation: 0,
                        running: true,
                    },
                );
            }
            (None, None) if matches!(yielded.action, ScriptAction::Complete) => {}
            (Some(slot), None) if slot.running => {}
            _ => {
                return self
                    .fail_script(outer, "invalid script checkpoint transition")
                    .await;
            }
        }

        if !self
            .record_script_progress(&outer_id, yielded.progress)
            .await?
        {
            return self
                .fail_script(outer, "invalid script progress sequence")
                .await;
        }
        self.cancel_script_children(&outer_id, &yielded.cancelled)
            .await?;

        match yielded.action {
            ScriptAction::Wait(calls) => {
                let Some(slot) = self.state.active_scripts.get_mut(&outer_id) else {
                    return self.fail_script(outer, "missing script checkpoint").await;
                };
                let mut last_call_id = slot.last_call_id;
                if slot.pending.len() + calls.len() > MAX_BATCH_CALLS
                    || (slot.pending.is_empty()
                        && slot.pending_batch.is_empty()
                        && calls.is_empty())
                    || calls.iter().any(|call| {
                        call.id == 0
                            || last_call_id
                                .replace(call.id)
                                .is_some_and(|last| call.id <= last)
                    })
                {
                    return self.fail_script(outer, "invalid script call batch").await;
                }
                slot.running = false;
                slot.last_call_id = last_call_id;
                if slot.ready() {
                    self.ready_scripts.push(outer_id.clone());
                }
                let calls = calls
                    .into_iter()
                    .map(|call| {
                        let id = script_call_id(&outer_id, call.id);
                        slot.pending.insert(id.clone(), call.id);
                        ToolCall {
                            id,
                            name: call.function,
                            arguments: call.arguments,
                        }
                    })
                    .collect::<Vec<_>>();
                for call in &calls {
                    self.append(ThreadEvent::ScriptToolCall {
                        outer_call_id: outer_id.clone(),
                        call: call.clone(),
                    })
                    .await?;
                }
                self.route_calls(
                    calls,
                    outer.caller,
                    Invocation::Script,
                    policies,
                    bounds,
                    grants,
                )
                .await
            }
            ScriptAction::Continue { state, call_cursor } => {
                self.continue_script(outer, state, call_cursor).await
            }
            ScriptAction::Complete => {
                if let Some(slot) = self.state.active_scripts.get(&outer_id) {
                    if output.is_error
                        && let Some(result) = output.result.as_object_mut()
                    {
                        result.insert(
                            "pending_calls".into(),
                            json!(slot.pending.keys().collect::<Vec<_>>()),
                        );
                    }
                    let pending = slot.pending.values().copied().collect::<Vec<_>>();
                    self.cancel_script_children(&outer_id, &pending).await?;
                }
                let active = self.state.active_scripts.remove(&outer_id);
                if let Some(slot) = active {
                    if output.is_error {
                        if let Some(object) = output.result.as_object_mut() {
                            object.insert(
                                "checkpoint".into(),
                                json!({
                                    "id": outer_id, "generation": slot.generation,
                                }),
                            );
                            if !slot.pending_batch.is_empty() {
                                object.insert(
                                    "committed_while_stepping".into(),
                                    json!(slot.pending_batch),
                                );
                            }
                        }
                    } else {
                        self.cx.delete(script_key(&outer_id))?;
                    }
                }
                if let Some(event) = self.apply_tool_output(&outer, output).await? {
                    self.record_tool_result(event).await?;
                }
                self.advance_tools().await
            }
        }
    }

    async fn continue_script(
        &mut self,
        outer: ToolEffectInput,
        state: serde_json::Value,
        call_cursor: u32,
    ) -> Result<(), AgentError> {
        let outer_id = &outer.call.id;
        let key = script_key(outer_id);
        let Some(mut checkpoint) = get::<ScriptCheckpoint>(self.cx, &key).await? else {
            return self.fail_script(outer, "script checkpoint missing").await;
        };
        let slot = self
            .state
            .active_scripts
            .get_mut(outer_id)
            .expect("active script");
        if !slot.pending.is_empty()
            || !slot.pending_batch.is_empty()
            || slot.last_call_id.is_some_and(|last| call_cursor < last)
            || call_cursor < checkpoint.call_base
        {
            return self.fail_script(outer, "unsafe script continuation").await;
        }
        let Some(generation) = checkpoint.generation.checked_add(1) else {
            return self
                .fail_script(outer, "script generations exhausted")
                .await;
        };
        let last_batch = checkpoint.history.latest;
        checkpoint.generation = generation;
        checkpoint.history = ScriptHistory::default();
        checkpoint.state = ScriptState::Json(state);
        checkpoint.call_base = call_cursor;
        checkpoint.began_ms = slot
            .now_ms
            .max(i64::try_from((self.now_ms)()).unwrap_or(i64::MAX));
        let encoded = encode(&checkpoint)?;
        if encoded.len() > MAX_CHECKPOINT_BYTES {
            return self
                .fail_script(outer, "script continuation state exceeds its budget")
                .await;
        }

        slot.generation = generation;
        slot.last_call_id = Some(call_cursor);
        slot.last_progress_id = 0;
        slot.now_ms = checkpoint.began_ms;
        let outer = slot.outer.clone();
        self.cx.put(key, encoded)?;
        self.append(ThreadEvent::ScriptGenerationSealed {
            outer_call_id: outer_id.clone(),
            generation: generation - 1,
            last_batch,
            call_cursor,
        })
        .await?;
        self.schedule_tool_effect(outer).await?;
        self.advance_tools().await
    }

    async fn record_script_progress(
        &mut self,
        outer_id: &str,
        progress: Vec<ScriptProgressEvent>,
    ) -> Result<bool, AgentError> {
        let slot = self.state.active_scripts.get_mut(outer_id);
        let (generation, last) = slot
            .as_ref()
            .map_or((0, 0), |slot| (slot.generation, slot.last_progress_id));
        let mut id = last;
        if progress.iter().any(|event| {
            let next = id.checked_add(1);
            id = event.id;
            next != Some(id)
        }) {
            return Ok(false);
        }
        if let Some(slot) = slot {
            slot.last_progress_id = id;
        }
        for event in progress {
            self.append(ThreadEvent::ScriptProgress {
                outer_call_id: outer_id.to_owned(),
                generation,
                event,
            })
            .await?;
        }
        Ok(true)
    }

    async fn cancel_script_children(
        &mut self,
        outer_id: &str,
        ids: &[u32],
    ) -> Result<(), AgentError> {
        if ids.is_empty() {
            return Ok(());
        }
        let cancelled = ids
            .iter()
            .map(|id| script_call_id(outer_id, *id))
            .collect::<BTreeSet<_>>();
        let mut pending = Vec::new();
        if let Some(slot) = self.state.active_scripts.get_mut(outer_id) {
            for id in &cancelled {
                if slot.pending.remove(id).is_some() {
                    pending.push(id.clone());
                }
            }
            slot.pending_batch
                .retain(|settled| !ids.contains(&settled.call_id));
        }
        for call_id in pending {
            self.abandon_tool_receipt(&call_id).await?;
            self.append(ThreadEvent::ScriptToolResult {
                outer_call_id: outer_id.to_owned(),
                call_id,
                output: json!({"status": "cancelled", "error": "script cancelled the pending call"}),
                is_error: true,
            }).await?;
        }
        self.state.pending_effects.retain(|id, effect| {
            let matches = |call: &ToolEffectInput| cancelled.contains(&call.call.id);
            let should_cancel = match effect {
                PendingEffectMeta::Tool { input }
                | PendingEffectMeta::ManagedReconciliation { input } => matches(input),
                PendingEffectMeta::Review { calls } | PendingEffectMeta::Grant { calls } => {
                    calls.retain(|call| !matches(call));
                    calls.is_empty()
                }
                _ => false,
            };
            if should_cancel {
                self.cx.directive(Directive::CancelEffect { id: *id });
            }
            !should_cancel
        });

        self.state
            .queued_approvals
            .retain_mut(|request| retain_approval(request, &cancelled));
        if let Some(mut request) = self.state.pending_approval.take() {
            let changed = match &request.kind {
                ApprovalKind::ToolCalls(calls) => {
                    calls.iter().any(|call| cancelled.contains(&call.call.id))
                }
                ApprovalKind::Question { call_id, .. } => cancelled.contains(call_id),
                ApprovalKind::SecretRequest { call, .. } => cancelled.contains(&call.call.id),
                ApprovalKind::Harness(_) => false,
            };
            if !changed {
                self.state.pending_approval = Some(request);
            } else {
                self.append(ThreadEvent::ApprovalResolved(ApprovalResolution::uniform(
                    &request,
                    ApprovalDecision::Deny,
                    None,
                )))
                .await?;
                if retain_approval(&mut request, &cancelled) {
                    self.request_reviewed_approval(request.kind, request.review_reason)
                        .await?;
                } else if let Some(next) = self.state.queued_approvals.pop_front() {
                    self.offer_approval(next).await?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn note_script_completion(&mut self, call_id: &str, completed_ms: i64) {
        if let Some(outer_id) = script_parent(call_id)
            && let Some(slot) = self.state.active_scripts.get_mut(outer_id)
            && slot.pending.contains_key(call_id)
        {
            slot.now_ms = slot.now_ms.max(completed_ms);
        }
    }

    pub(super) async fn record_tool_result(
        &mut self,
        mut event: ThreadEvent,
    ) -> Result<(), AgentError> {
        self.record_tool_receipt(&mut event).await?;
        self.record_codemode_result(&event).await?;
        if let ThreadEvent::ToolResult {
            call_id,
            output,
            is_error,
            ..
        } = &event
            && let Some(outer_id) = script_parent(call_id)
            && self.state.active_scripts.contains_key(outer_id)
        {
            let result_seq = self
                .append(ThreadEvent::ScriptToolResult {
                    outer_call_id: outer_id.to_owned(),
                    call_id: call_id.clone(),
                    output: output.clone(),
                    is_error: *is_error,
                })
                .await?;
            if let Some(slot) = self.state.active_scripts.get_mut(outer_id)
                && let Some(id) = slot.pending.remove(call_id)
            {
                let was_ready = slot.ready();
                slot.pending_batch.push(SettledCall {
                    call_id: id,
                    result_seq,
                });
                if !was_ready && slot.ready() {
                    self.ready_scripts.push(outer_id.to_owned());
                }
            }
        } else {
            self.append(event).await?;
        }
        Ok(())
    }

    pub(super) fn queue_script_resumes(&mut self) {
        for outer_id in self.ready_scripts.drain(..) {
            self.cx.directive(Directive::SendSignal {
                target: self.scope_id,
                topic: Bytes::from_static(SCRIPT_RESUME_TOPIC),
                payload: Bytes::from(outer_id),
            });
        }
    }

    pub(super) async fn resume_script(&mut self, outer_id: &str) -> Result<(), AgentError> {
        let Some(slot) = self
            .state
            .active_scripts
            .get_mut(outer_id)
            .filter(|slot| slot.ready())
        else {
            return Ok(());
        };
        let outer = slot.outer.clone();
        let generation = slot.generation;
        let batch = SettledBatch {
            time_ms: slot.now_ms,
            settlements: std::mem::take(&mut slot.pending_batch),
        };
        slot.running = true;

        let key = script_key(outer_id);
        let Some(mut checkpoint) = get::<ScriptCheckpoint>(self.cx, &key).await? else {
            return self.fail_script(outer, "script checkpoint missing").await;
        };
        if checkpoint.generation != generation {
            return self
                .fail_script(outer, "script checkpoint generation mismatch")
                .await;
        }
        if checkpoint.history.batches >= MAX_SCRIPT_HISTORY_BATCHES {
            return self
                .fail_script(outer, "script history exhausted its generation budget")
                .await;
        }
        let batches = checkpoint.history.batches + 1;
        let seq = self
            .append(ThreadEvent::ScriptSettlementBatch {
                outer_call_id: outer_id.to_owned(),
                generation,
                previous: checkpoint.history.latest,
                batch,
            })
            .await?;
        checkpoint.history = ScriptHistory {
            batches,
            latest: Some(seq),
        };
        self.cx.put(key, encode(&checkpoint)?)?;
        self.schedule_tool_effect(outer).await?;
        self.advance_tools().await
    }

    async fn fail_script(
        &mut self,
        outer: ToolEffectInput,
        summary: &str,
    ) -> Result<(), AgentError> {
        self.close_script(&outer.call.id).await?;
        self.record_tool_result(failed_tool(outer.call.id, outer.call.name, summary.into()))
            .await?;
        self.advance_tools().await
    }

    pub(super) async fn close_script(&mut self, outer_id: &str) -> Result<(), AgentError> {
        let Some(slot) = self.state.active_scripts.get(outer_id) else {
            return Ok(());
        };
        let calls = slot.pending.values().copied().collect::<Vec<_>>();
        self.cancel_script_children(outer_id, &calls).await?;
        self.state.active_scripts.remove(outer_id);
        self.cx.delete(script_key(outer_id))?;
        Ok(())
    }
}

fn retain_approval(request: &mut ApprovalRequest, cancelled: &BTreeSet<String>) -> bool {
    match &mut request.kind {
        ApprovalKind::ToolCalls(calls) => {
            calls.retain(|call| !cancelled.contains(&call.call.id));
            !calls.is_empty()
        }
        ApprovalKind::Question { call_id, .. } => !cancelled.contains(call_id),
        ApprovalKind::SecretRequest { call, .. } => !cancelled.contains(&call.call.id),
        ApprovalKind::Harness(_) => true,
    }
}
