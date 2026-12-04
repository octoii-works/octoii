use std::{num::NonZeroUsize, rc::Rc};

use octoii_client::proc_os::ProcRpcError;
use octoii_core::{
    llm::LlmMessage,
    proc_kernel::{
        ContextBuilder, DispatchId, DriverCaps, FinishedTranscript, ItemId, MessageRole,
        NoticeKind, ProcKind, RunId, TextKind, TranscriptContent, TranscriptRun, TranscriptStatus,
    },
    stream::LiveEventBus,
};
use octoii_runtime::{BuiltinModel, hosting::Node};

use super::store::host_error;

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
    ) -> FinishedTranscript {
        let context = ContextBuilder {
            os_prompt: None,
            project: &[],
            native_context_files: &[],
            role: None,
            handoff: previous.as_deref(),
        };
        let messages = vec![LlmMessage::User(
            context.task_input(ProcKind::Agent, &prompt),
        )];
        let live = LiveEventBus::new(NonZeroUsize::new(128).expect("nonzero capacity"));
        let response = self
            .model
            .complete(
                self.node.profile(),
                "You are Octoii, a local-first personal assistant.".into(),
                messages,
                &live,
            )
            .await;
        let mut run = TranscriptRun::new(id, Some(dispatch));
        let status = match response {
            Ok(response) if response.tool_calls.is_empty() => {
                run.append(
                    ItemId("message".into()),
                    TextKind::Message(MessageRole::Assistant),
                    response.text,
                );
                if let Some(reasoning) = response.reasoning {
                    run.append(ItemId("reasoning".into()), TextKind::Reasoning, reasoning);
                }
                NoticeKind::Completed
            }
            Ok(_) => NoticeKind::NeedsHandoff,
            Err(_) => NoticeKind::Unknown,
        };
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
}
