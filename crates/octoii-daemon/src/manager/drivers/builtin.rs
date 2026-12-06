use std::sync::Arc;

use octoii_ai::models::Models;
use octoii_client::rpc::RpcError;
use octoii_core::{
    llm::{InputContent, LlmMessage},
    {
        ContextBuilder, DispatchId, DriverCaps, EntryBody, EntryId, ExecState, FinishedRun,
        MessageRole, NoticeKind, ProcAction, ProcKind, RunBuffer, RunId, StatusEntry, TextKind,
    },
};
use octoii_runtime::BuiltinModel;

use crate::{
    hub::entry_stream::Publisher,
    manager::tool_gateway::{self, ToolGateway},
    state::host_error,
};

const MAX_TOOL_ROUNDS: usize = 8;
const MAX_TOOL_CALLS: usize = 16;

pub(crate) struct BuiltinSession {
    model: BuiltinModel,
}

impl BuiltinSession {
    pub(crate) async fn open(models: Option<(Arc<Models>, String)>) -> Result<Self, RpcError> {
        let model = BuiltinModel::open(models).await.map_err(host_error)?;
        Ok(Self { model })
    }

    pub(crate) fn caps() -> DriverCaps {
        DriverCaps {
            structured_events: true,
            blocks_native_subagents: true,
            native_rewind: true,
            ..DriverCaps::default()
        }
    }

    pub(super) fn model(&self) -> BuiltinModel {
        self.model.clone()
    }

    pub(crate) async fn run(
        &self,
        id: RunId,
        dispatch: DispatchId,
        prompt: String,
        previous: Option<String>,
        tools: &ToolGateway,
        live: &Publisher,
    ) -> FinishedRun {
        let context = ContextBuilder {
            os_prompt: None,
            project: &[],
            native_context_files: &[],
            role: None,
            handoff: previous.as_deref(),
        };
        let mut messages = vec![LlmMessage::User(
            context.task_input(ProcKind::Agent, &prompt),
        )];
        let mut run = RunBuffer::new(id, Some(dispatch));
        let status = self
            .complete_turn(tools, &mut messages, live, &mut run)
            .await;
        live.emit(
            run.replace(
                EntryId("outcome".into()),
                EntryBody::Status(StatusEntry::Notice {
                    kind: status,
                    summary: match status {
                        NoticeKind::Completed => "Model completed the turn",
                        NoticeKind::NeedsHandoff => "Model requested an unavailable tool",
                        _ => "Model outcome could not be verified",
                    }
                    .into(),
                }),
            ),
        );
        FinishedRun {
            entries: run.finish(),
            status,
        }
    }

    async fn complete_turn(
        &self,
        gateway: &ToolGateway,
        messages: &mut Vec<LlmMessage>,
        live: &Publisher,
        run: &mut RunBuffer,
    ) -> NoticeKind {
        let mut count = 0;
        for round in 0..=MAX_TOOL_ROUNDS {
            let message = if round == 0 {
                EntryId("message".into())
            } else {
                EntryId(format!("message-{round}"))
            };
            let reasoning = EntryId(format!("reasoning-{round}"));
            let committed = run.entries().count();
            let Ok(response) = self
                .model
                .complete(
                    "You are Octoii, a local-first personal assistant.".into(),
                    messages.clone(),
                    vec![tool_gateway::declaration()],
                    |kind, text| {
                        let id = match kind {
                            TextKind::Message(_) => message.clone(),
                            TextKind::Reasoning => reasoning.clone(),
                        };
                        live.emit(run.append(id, kind, text));
                    },
                )
                .await
            else {
                run.truncate(committed);
                return NoticeKind::Unknown;
            };
            for (id, body, supplied) in [
                (
                    message,
                    EntryBody::Message {
                        role: MessageRole::Assistant,
                        markdown: response.text.clone(),
                    },
                    !response.text.is_empty(),
                ),
                (
                    reasoning,
                    EntryBody::Reasoning {
                        summary: None,
                        detail: response.reasoning.clone().unwrap_or_default(),
                    },
                    response.reasoning.is_some(),
                ),
            ] {
                if supplied || run.entries().any(|entry| entry.key.entry_id == id) {
                    live.emit(run.replace(id, body));
                }
            }
            if response.tool_calls.is_empty() {
                return NoticeKind::Completed;
            }
            count += response.tool_calls.len();
            if count > MAX_TOOL_CALLS || round == MAX_TOOL_ROUNDS {
                return NoticeKind::NeedsHandoff;
            }
            messages.push(LlmMessage::Assistant {
                text: response.text,
                tool_calls: response.tool_calls.clone(),
            });
            for (index, call) in response.tool_calls.into_iter().enumerate() {
                let result = if call.name == "execute"
                    && call
                        .arguments
                        .as_object()
                        .is_some_and(|args| args.len() == 1)
                    && let Some(code) = call
                        .arguments
                        .get("code")
                        .and_then(serde_json::Value::as_str)
                {
                    gateway
                        .execute(code)
                        .await
                        .map(|value| value.to_string())
                        .map_err(|error| error.to_string())
                } else {
                    Err("Tool unavailable or arguments invalid".into())
                };
                let is_error = result.is_err();
                let state = if is_error {
                    ExecState::Failed
                } else {
                    ExecState::Completed
                };
                live.emit(run.replace(
                    EntryId(format!("tool/{round}/{index}")),
                    EntryBody::Action(ProcAction::ToolCall {
                        name: "execute".into(),
                        state,
                        summary: None,
                    }),
                ));
                messages.push(LlmMessage::Tool {
                    call_id: call.id,
                    output: vec![InputContent::text(result.unwrap_or_else(|error| error))],
                    is_error,
                });
            }
        }
        NoticeKind::NeedsHandoff
    }
}
