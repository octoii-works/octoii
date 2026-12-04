use std::{num::NonZeroUsize, rc::Rc};

use octoii_client::proc_os::ProcRpcError;
use octoii_core::{
    llm::{InputContent, LlmMessage},
    proc_kernel::{
        ContextBuilder, DispatchId, DriverCaps, FinishedTranscript, ItemId, MessageRole,
        NoticeKind, ProcKind, RunId, StepState, TextKind, TranscriptContent, TranscriptRun,
        TranscriptStatus, WorkStep,
    },
    stream::LiveEventBus,
};
use octoii_runtime::{BuiltinModel, hosting::Node};

use super::{
    runtime::tool_gateway::{self, ToolGateway},
    store::host_error,
};

const MAX_TOOL_ROUNDS: usize = 8;
const MAX_TOOL_CALLS: usize = 16;

pub(super) struct BuiltinSession {
    node: Rc<Node>,
    model: BuiltinModel,
}

impl BuiltinSession {
    pub(super) async fn open(node: Rc<Node>) -> Result<Self, ProcRpcError> {
        let model = node.open_builtin_model().await.map_err(host_error)?;
        Ok(Self { node, model })
    }

    pub(super) fn caps() -> DriverCaps {
        DriverCaps {
            structured_events: true,
            blocks_native_subagents: true,
            native_rewind: true,
            ..DriverCaps::default()
        }
    }

    pub(super) async fn run(
        &self,
        id: RunId,
        dispatch: DispatchId,
        prompt: String,
        previous: Option<String>,
        tools: &ToolGateway,
    ) -> FinishedTranscript {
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
        let live = LiveEventBus::new(NonZeroUsize::new(128).expect("nonzero capacity"));
        let mut run = TranscriptRun::new(id, Some(dispatch));
        let status = self
            .complete_turn(tools, &mut messages, &live, &mut run)
            .await;
        run.replace(
            ItemId("outcome".into()),
            TranscriptContent::Status(TranscriptStatus::Notice {
                kind: status,
                summary: match status {
                    NoticeKind::Completed => "Model completed the turn",
                    NoticeKind::NeedsHandoff => "Model requested an unavailable tool",
                    _ => "Model outcome could not be verified",
                }
                .into(),
            }),
        );
        FinishedTranscript {
            items: run.finish(),
            status,
        }
    }

    async fn complete_turn(
        &self,
        gateway: &ToolGateway,
        messages: &mut Vec<LlmMessage>,
        live: &LiveEventBus,
        run: &mut TranscriptRun,
    ) -> NoticeKind {
        let mut count = 0;
        for round in 0..=MAX_TOOL_ROUNDS {
            let Ok(response) = self
                .model
                .complete(
                    self.node.profile(),
                    "You are Octoii, a local-first personal assistant.".into(),
                    messages.clone(),
                    vec![tool_gateway::declaration()],
                    live,
                )
                .await
            else {
                return NoticeKind::Unknown;
            };
            let message_id = if round == 0 {
                "message".into()
            } else {
                format!("message-{round}")
            };
            run.append(
                ItemId(message_id),
                TextKind::Message(MessageRole::Assistant),
                response.text.clone(),
            );
            if let Some(reasoning) = response.reasoning {
                run.append(
                    ItemId(format!("reasoning-{round}")),
                    TextKind::Reasoning,
                    reasoning,
                );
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
                    StepState::Failed
                } else {
                    StepState::Completed
                };
                run.replace(
                    ItemId(format!("tool/{round}/{index}")),
                    TranscriptContent::WorkStep(WorkStep::ToolCall {
                        name: "execute".into(),
                        state,
                        summary: None,
                    }),
                );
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
