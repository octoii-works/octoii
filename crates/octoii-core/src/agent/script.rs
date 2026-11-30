use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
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

pub(super) fn script_parent(call_id: &str) -> Option<&str> {
    let (outer_id, suffix) = call_id.strip_prefix(SCRIPT_CALL_PREFIX)?.rsplit_once('-')?;
    let id = suffix.parse::<u32>().ok()?;
    (suffix == id.to_string()).then_some(outer_id)
}

impl<S: DurableScope> Transition<'_, '_, S> {
    pub(super) async fn suspend_script(
        &mut self,
        outer: ToolEffectInput,
        yielded: ScriptYield,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        if matches!(outer.invocation, Invocation::Script) {
            self.record_tool_result(failed_tool(
                outer.call.id,
                outer.call.name,
                "a script tool cannot start a nested checkpoint".into(),
            ))
            .await?;
            return self.advance_tools().await;
        }

        let outer_id = outer.call.id.clone();
        let caller = outer.caller;
        let active = self.state.active_scripts.get(&outer_id);
        let last_call_id = active.and_then(|slot| slot.last_call_id);
        let mut ids = BTreeSet::new();
        if yielded.calls.is_empty()
            || yielded.calls.len() > MAX_BATCH_CALLS
            || yielded.calls.iter().any(|call| {
                last_call_id.is_some_and(|last| call.id <= last) || !ids.insert(call.id)
            })
        {
            return self.fail_script(outer, "invalid script call batch").await;
        }

        match (active, yielded.checkpoint) {
            (None, Some(checkpoint)) if checkpoint.batches.is_empty() => {
                let encoded = encode(&checkpoint)?;
                self.cx.put(script_key(&outer_id), encoded)?;
                self.state.active_scripts.insert(
                    outer_id.clone(),
                    ScriptSlot {
                        outer,
                        pending: BTreeMap::new(),
                        pending_batch: Vec::new(),
                        now_ms: checkpoint.began_ms,
                        last_call_id: None,
                    },
                );
            }
            (Some(slot), None) if slot.pending.is_empty() && slot.pending_batch.is_empty() => {}
            _ => {
                return self
                    .fail_script(outer, "invalid script checkpoint transition")
                    .await;
            }
        }

        let slot = self
            .state
            .active_scripts
            .get_mut(&outer_id)
            .expect("active script");
        slot.last_call_id = ids.last().copied();
        let calls = yielded
            .calls
            .into_iter()
            .map(|call| {
                let id = format!("{SCRIPT_CALL_PREFIX}{outer_id}-{}", call.id);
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
        self.route_calls(calls, caller, Invocation::Script, policies, bounds, grants)
            .await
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
        event: ThreadEvent,
    ) -> Result<(), AgentError> {
        if let ThreadEvent::ToolResult {
            call_id,
            output,
            is_error,
            ..
        } = &event
            && let Some(outer_id) = script_parent(call_id)
            && let Some(slot) = self.state.active_scripts.get_mut(outer_id)
            && let Some(id) = slot.pending.remove(call_id)
        {
            if slot.pending.is_empty() {
                self.ready_scripts.push(outer_id.to_owned());
            }
            let result_seq = self
                .cx
                .emit(encode(&ThreadEvent::ScriptToolResult {
                    outer_call_id: outer_id.to_owned(),
                    call_id: call_id.clone(),
                    output: output.clone(),
                    is_error: *is_error,
                })?)
                .await?;
            slot.pending_batch.push(SettledCall {
                call_id: id,
                result_seq,
            });
        } else {
            self.append(event).await?;
        }
        Ok(())
    }

    pub(super) fn queue_script_resumes(&mut self) {
        // Resume is queued atomically with the last settlement and survives lease handoff.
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
            .filter(|slot| slot.pending.is_empty() && !slot.pending_batch.is_empty())
        else {
            return Ok(());
        };
        let outer = slot.outer.clone();
        let key = script_key(outer_id);
        let Some(mut checkpoint) = get::<ScriptCheckpoint>(self.cx, &key).await? else {
            return self.fail_script(outer, "script checkpoint missing").await;
        };
        checkpoint.batches.push(SettledBatch {
            time_ms: slot.now_ms,
            settlements: std::mem::take(&mut slot.pending_batch),
        });
        let encoded = encode(&checkpoint)?;
        if encoded.len() > MAX_CHECKPOINT_BYTES {
            return self
                .fail_script(outer, "execute exhausted its durable checkpoint budget")
                .await;
        }

        self.cx.put(key, encoded)?;
        self.schedule_tools(vec![outer]).await?;
        self.advance_tools().await
    }

    async fn fail_script(
        &mut self,
        outer: ToolEffectInput,
        summary: &str,
    ) -> Result<(), AgentError> {
        self.close_script(&outer.call.id)?;
        self.record_tool_result(failed_tool(outer.call.id, outer.call.name, summary.into()))
            .await?;
        self.advance_tools().await
    }

    pub(super) fn close_script(&mut self, outer_id: &str) -> Result<(), AgentError> {
        if self.state.active_scripts.remove(outer_id).is_some() {
            self.cx.delete(script_key(outer_id))?;
        }
        Ok(())
    }
}
