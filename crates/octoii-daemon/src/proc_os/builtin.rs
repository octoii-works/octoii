use std::{num::NonZeroUsize, sync::Arc};

use octoii_ai::models::Models;
use octoii_client::proc_os::ProcRpcError;
use octoii_core::{
    llm::{InputContent, LlmMessage, LlmResponse},
    proc_kernel::{
        ContextBuilder, DispatchId, DriverCaps, FinishedTranscript, ItemId, MessageRole,
        NoticeKind, ProcKind, RunId, StepState, TextKind, TranscriptContent, TranscriptRun,
        TranscriptStatus, WorkStep,
    },
    stream::{LiveEvent, LiveEventBus, LiveReceiver, LiveRecvError},
};
use octoii_runtime::BuiltinModel;

use super::{
    runtime::tool_gateway::{self, ToolGateway},
    store::host_error,
    transcript::Publisher,
};

const MAX_TOOL_ROUNDS: usize = 8;
const MAX_TOOL_CALLS: usize = 16;

pub(super) struct BuiltinSession {
    model: BuiltinModel,
}

impl BuiltinSession {
    pub(super) async fn open(models: Option<(Arc<Models>, String)>) -> Result<Self, ProcRpcError> {
        let model = BuiltinModel::open(models).await.map_err(host_error)?;
        Ok(Self { model })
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
        live: &Publisher,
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
        let mut run = TranscriptRun::new(id, Some(dispatch));
        let status = self
            .complete_turn(tools, &mut messages, live, &mut run)
            .await;
        live.emit(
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
            ),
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
        live: &Publisher,
        run: &mut TranscriptRun,
    ) -> NoticeKind {
        let mut count = 0;
        for round in 0..=MAX_TOOL_ROUNDS {
            let message = if round == 0 {
                ItemId("message".into())
            } else {
                ItemId(format!("message-{round}"))
            };
            let reasoning = ItemId(format!("reasoning-{round}"));
            // The final response determines the durable content and item order.
            let output = ModelOutput {
                live,
                run: TranscriptRun::new(run.id.clone(), run.dispatch_id),
                message: message.clone(),
                reasoning: reasoning.clone(),
            };
            let Ok(response) = self.complete_model(messages.clone(), output).await else {
                return NoticeKind::Unknown;
            };
            run.append(
                message,
                TextKind::Message(MessageRole::Assistant),
                response.text.clone(),
            );
            if let Some(detail) = response.reasoning {
                run.append(reasoning, TextKind::Reasoning, detail);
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
                live.emit(run.replace(
                    ItemId(format!("tool/{round}/{index}")),
                    TranscriptContent::WorkStep(WorkStep::ToolCall {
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

    async fn complete_model(
        &self,
        messages: Vec<LlmMessage>,
        mut output: ModelOutput<'_>,
    ) -> octoii_runtime::Result<LlmResponse> {
        let bus = LiveEventBus::new(NonZeroUsize::new(128).expect("nonzero capacity"));
        let mut receiver = bus.subscribe();
        let completion = self.model.complete(
            "You are Octoii, a local-first personal assistant.".into(),
            messages,
            vec![tool_gateway::declaration()],
            &bus,
        );
        tokio::pin!(completion);
        let result = loop {
            tokio::select! {
                biased;
                event = receiver.recv() => output.receive(event, &bus, &mut receiver),
                result = &mut completion => break result,
            }
        };
        loop {
            match receiver.try_recv() {
                Err(LiveRecvError::Empty | LiveRecvError::Closed) => break,
                event => output.receive(event, &bus, &mut receiver),
            }
        }
        result
    }
}

struct ModelOutput<'a> {
    live: &'a Publisher,
    run: TranscriptRun,
    message: ItemId,
    reasoning: ItemId,
}

impl ModelOutput<'_> {
    fn receive(
        &mut self,
        event: Result<LiveEvent, LiveRecvError>,
        bus: &LiveEventBus,
        receiver: &mut LiveReceiver,
    ) {
        match event {
            Ok(LiveEvent::TokenDelta(text)) => self.live.emit(self.run.append(
                self.message.clone(),
                TextKind::Message(MessageRole::Assistant),
                text,
            )),
            Ok(LiveEvent::ReasoningDelta(text)) => self.live.emit(self.run.append(
                self.reasoning.clone(),
                TextKind::Reasoning,
                text,
            )),
            Err(LiveRecvError::Lagged(_)) => {
                let subscription = bus.subscribe_with_snapshot();
                *receiver = subscription.receiver;
                if !subscription.snapshot.text.is_empty() {
                    self.live.emit(self.run.replace(
                        self.message.clone(),
                        TranscriptContent::Message {
                            role: MessageRole::Assistant,
                            markdown: subscription.snapshot.text,
                        },
                    ));
                }
                if !subscription.snapshot.reasoning.is_empty() {
                    self.live.emit(self.run.replace(
                        self.reasoning.clone(),
                        TranscriptContent::Reasoning {
                            summary: None,
                            detail: subscription.snapshot.reasoning,
                        },
                    ));
                }
            }
            // Tool arguments, results and other provider events stay out of the live transcript.
            _ => {}
        }
    }
}
