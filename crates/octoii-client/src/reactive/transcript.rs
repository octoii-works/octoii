//! Transcript projection for the existing Direct and Builtin thread event streams.

use std::collections::BTreeMap;

use octoii_core::{
    agent::{ApprovalKind, StepDiffLineKind, ThreadEvent},
    harness::{HarnessActivity, HarnessInteractionKind},
    proc_kernel::{
        DiffLine, DiffLineKind, Exploration, FileEdit, InteractionKind, ItemId, NoticeKind,
        PlanStep, RunId, StepState, TranscriptContent, TranscriptInteraction, TranscriptItem,
        TranscriptKey, TranscriptPosition, TranscriptProjection, TranscriptStatus, WorkStep,
    },
    stream::LiveSnapshot,
};

use super::ThreadProjection;

impl ThreadProjection {
    /// Project the authorized tail using the verified cold log first, then the
    /// live assistant generation if it isn't covered by a reply or terminal event.
    pub fn transcript(&self, live: Option<&LiveSnapshot>) -> Vec<TranscriptItem> {
        let mut projection = TranscriptProjection::default();
        let mut calls = BTreeMap::new();
        for (&sequence, event) in self.events.iter() {
            for (item_offset, item) in cold_items(sequence, event, &mut calls)
                .into_iter()
                .enumerate()
            {
                projection.apply_committed(
                    TranscriptPosition {
                        source_seq: sequence,
                        item_offset,
                    },
                    item,
                );
            }
        }
        if let Some(live) = live
            && let Some(generation) = live.generation
            && self
                .live_covered_generation()
                .is_none_or(|covered| generation > covered)
            && live.sequence > self.committed_watermark
        {
            for delta in live.transcript_deltas() {
                projection.apply_live(delta);
            }
        }
        projection.into_items().collect()
    }
}

fn cold_items(
    sequence: u64,
    event: &ThreadEvent,
    calls: &mut BTreeMap<String, (RunId, WorkStep)>,
) -> Vec<TranscriptItem> {
    let run = RunId(format!("event/{sequence}"));
    let (item, content) = match event {
        ThreadEvent::AssistantTurn(reply) => return reply.transcript_items(sequence),
        ThreadEvent::HarnessActivity(HarnessActivity::ToolCall {
            request_id,
            name,
            input,
        }) => {
            let step = tool_call(name, input);
            calls.insert(request_id.clone(), (run.clone(), step.clone()));
            (
                ItemId(format!("work/{request_id}")),
                TranscriptContent::WorkStep(step),
            )
        }
        ThreadEvent::HarnessActivity(HarnessActivity::ToolUpdate {
            request_id, status, ..
        }) => {
            return vec![tool_result(
                calls,
                sequence,
                request_id,
                step_state(status),
                None,
            )];
        }
        ThreadEvent::HarnessActivity(HarnessActivity::StepList { payload, .. }) => {
            let steps = ["entries", "plan", "todos"]
                .into_iter()
                .find_map(|key| payload.get(key)?.as_array())
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    let label = ["content", "step"]
                        .into_iter()
                        .find_map(|key| entry.get(key)?.as_str())?;
                    let state = entry
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .map_or(StepState::Unknown, step_state);
                    Some(PlanStep {
                        label: label.into(),
                        state,
                    })
                })
                .collect();
            (ItemId("plan".into()), TranscriptContent::Plan(steps))
        }
        ThreadEvent::HarnessActivity(HarnessActivity::Exploration { .. }) => {
            // Provider collaboration activity does not establish a host Proc ID.
            (
                ItemId("notice".into()),
                notice("Provider reported delegated work"),
            )
        }
        ThreadEvent::HarnessActivity(HarnessActivity::ProjectionLimit) => (
            ItemId("notice".into()),
            notice("Some provider activity was omitted"),
        ),
        ThreadEvent::HarnessActivity(HarnessActivity::ControlNotice { message }) => {
            (ItemId("notice".into()), notice(message))
        }
        ThreadEvent::ToolCall(call) => {
            let step = tool_call(&call.name, &call.arguments);
            calls.insert(call.id.clone(), (run.clone(), step.clone()));
            (
                ItemId(format!("work/{}", call.id)),
                TranscriptContent::WorkStep(step),
            )
        }
        ThreadEvent::ToolResult {
            call_id,
            is_error,
            interrupted,
            file_diff,
            ..
        } => {
            let state = match (interrupted, is_error) {
                (true, _) => StepState::Cancelled,
                (false, true) => StepState::Failed,
                (false, false) => StepState::Completed,
            };
            let edit = file_diff.as_ref().map(|diff| FileEdit {
                lines: diff
                    .lines
                    .iter()
                    .map(|line| DiffLine {
                        kind: match line.kind {
                            StepDiffLineKind::Added => DiffLineKind::Added,
                            StepDiffLineKind::Removed => DiffLineKind::Removed,
                            StepDiffLineKind::Context => DiffLineKind::Context,
                        },
                        line: line.line_no,
                        text: line.text.clone(),
                    })
                    .collect(),
                ..file_edit(diff.path.clone())
            });
            return vec![tool_result(calls, sequence, call_id, state, edit)];
        }
        ThreadEvent::ApprovalRequested(request) => {
            let (kind, summary) = match &request.kind {
                ApprovalKind::Question { prompt, .. } => {
                    (InteractionKind::Question, prompt.clone())
                }
                ApprovalKind::SecretRequest { .. } => (
                    InteractionKind::SecretRequest,
                    "Secret input requested on the host".into(),
                ),
                ApprovalKind::Harness(interaction)
                    if interaction.kind == HarnessInteractionKind::Question =>
                {
                    (
                        InteractionKind::Question,
                        "Provider asked a question".into(),
                    )
                }
                _ => (InteractionKind::Approval, "Approval requested".into()),
            };
            (
                ItemId(format!("interaction/{}", request.id)),
                TranscriptContent::Interaction(TranscriptInteraction {
                    request_id: request.id.clone(),
                    kind,
                    summary,
                }),
            )
        }
        _ => return Vec::new(),
    };
    vec![make_item(run, item, sequence, content)]
}

fn tool_call(name: &str, input: &serde_json::Value) -> WorkStep {
    let state = StepState::Pending;
    let path = ["path", "file_path"]
        .into_iter()
        .find_map(|key| input.get(key)?.as_str());
    match name {
        "commandExecution" | "Bash" | "shell" => WorkStep::Command {
            label: name.into(),
            command: None,
            state,
            exit_code: None,
        },
        "Read" | "read_file" => WorkStep::Explore {
            operations: path
                .iter()
                .map(|path| Exploration::Read {
                    path: (*path).into(),
                })
                .collect(),
            state,
        },
        "Grep" | "Glob" | "webSearch" | "search" => WorkStep::Explore {
            operations: ["query", "pattern"]
                .into_iter()
                .find_map(|key| input.get(key)?.as_str())
                .map(|query| Exploration::Search {
                    query: Some(query.into()),
                    label: None,
                })
                .into_iter()
                .collect(),
            state,
        },
        "fileChange" | "Edit" | "Write" => WorkStep::FileEdit {
            files: path
                .into_iter()
                .map(|path| file_edit(path.into()))
                .collect(),
            state,
            unified_patch: None,
        },
        _ => WorkStep::ToolCall {
            name: name.into(),
            state,
            summary: None,
        },
    }
}

fn tool_result(
    calls: &mut BTreeMap<String, (RunId, WorkStep)>,
    seq: u64,
    id: &str,
    state: StepState,
    edit: Option<FileEdit>,
) -> TranscriptItem {
    let (run, step) = calls.entry(id.into()).or_insert_with(|| {
        (
            RunId(format!("event/{seq}")),
            WorkStep::ToolCall {
                name: "Tool call".into(),
                state,
                summary: None,
            },
        )
    });
    if let Some(edit) = edit {
        *step = WorkStep::FileEdit {
            files: vec![edit],
            state,
            unified_patch: None,
        };
    }
    match step {
        WorkStep::Explore { state: current, .. }
        | WorkStep::Command { state: current, .. }
        | WorkStep::FileEdit { state: current, .. }
        | WorkStep::ToolCall { state: current, .. } => *current = state,
    }
    make_item(
        run.clone(),
        ItemId(format!("work/{id}")),
        seq,
        TranscriptContent::WorkStep(step.clone()),
    )
}

fn step_state(status: &str) -> StepState {
    match status {
        "pending" => StepState::Pending,
        "in_progress" | "inProgress" => StepState::Running,
        "completed" => StepState::Completed,
        "failed" => StepState::Failed,
        "cancelled" | "interrupted" => StepState::Cancelled,
        _ => StepState::Unknown,
    }
}

fn file_edit(path: String) -> FileEdit {
    FileEdit {
        path,
        previous_path: None,
        diff: None,
        patch: None,
        lines: Vec::new(),
    }
}

fn notice(text: &str) -> TranscriptContent {
    TranscriptContent::Status(TranscriptStatus::Notice {
        kind: NoticeKind::Information,
        summary: text.into(),
    })
}

fn make_item(
    run_id: RunId,
    item_id: ItemId,
    revision: u64,
    content: TranscriptContent,
) -> TranscriptItem {
    TranscriptItem {
        key: TranscriptKey { run_id, item_id },
        dispatch_id: None,
        revision,
        content,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::llm::LlmResponse;
    use std::sync::Arc;

    #[test]
    fn verified_assistant_reply_replaces_the_live_item_and_keeps_original_tool_identity() {
        let mut thread = ThreadProjection::default();
        let live = LiveSnapshot {
            generation: Some(7),
            sequence: 12,
            text: "partial".into(),
            ..Default::default()
        };
        let hot = thread.transcript(Some(&live));
        thread.insert_event(
            8,
            Arc::new(ThreadEvent::HarnessActivity(HarnessActivity::ToolCall {
                request_id: "command-1".into(),
                name: "commandExecution".into(),
                input: serde_json::json!({"command":"private argument"}),
            })),
        );
        thread.insert_event(
            9,
            Arc::new(ThreadEvent::HarnessActivity(HarnessActivity::ToolUpdate {
                request_id: "command-1".into(),
                status: "completed".into(),
                output: Some(serde_json::json!({"stdout":"private output"})),
            })),
        );
        thread.insert_event(
            10,
            Arc::new(ThreadEvent::AssistantTurn(LlmResponse {
                generation: Some(7),
                live_watermark: Some(12),
                text: "complete".into(),
                ..Default::default()
            })),
        );
        let cold = thread.transcript(Some(&live));
        assert_eq!(hot.len(), 1);
        assert_eq!(cold.len(), 2);
        assert_eq!(cold[1].key, hot[0].key);
        assert!(matches!(
            &cold[0].content,
            TranscriptContent::WorkStep(WorkStep::Command {
                state: StepState::Completed,
                command: None,
                ..
            })
        ));
        assert!(
            matches!(&cold[1].content, TranscriptContent::Message { markdown, .. } if markdown == "complete")
        );
        assert!(!serde_json::to_string(&cold).unwrap().contains("private"));
    }
}
