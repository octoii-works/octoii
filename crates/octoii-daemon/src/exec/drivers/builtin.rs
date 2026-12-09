use crate::error::DaemonError;
use std::sync::Arc;

use octoii_ai::models::Models;
use octoii_runtime::BuiltinModel;
use {
    octoii_core::{
        DriverCaps, EntryBody, EntryId, ExecState, FinishedRun, MessageRole, NoticeKind,
        ProcAction, RunBuffer, StatusEntry, TextKind,
    },
    octoii_protocol::settings::ProviderKey,
    octoii_runtime::llm::{Files, InputContent, LlmMessage},
};

use super::Turn;
use tokio::sync::watch;

use crate::{
    exec::tool_gateway::{self, ToolGateway},
    hub::entry_stream::Publisher,
    store::host_error,
};

const MAX_TOOL_ROUNDS: usize = 8;
const MAX_TOOL_CALLS: usize = 16;

pub(crate) struct BuiltinSession {
    model: BuiltinModel,
    frozen_context: String,
}

impl BuiltinSession {
    pub(crate) async fn open(
        models: Option<(Arc<Models>, String)>,
        default_model: Option<String>,
        role_model: Option<&str>,
        stored_key: Option<ProviderKey>,
        frozen_context: String,
    ) -> Result<Self, DaemonError> {
        let model = BuiltinModel::open_with_key(models, default_model, role_model, stored_key)
            .await
            .map_err(host_error)?;
        Ok(Self {
            model,
            frozen_context,
        })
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

    pub(super) async fn run_turn(&self, turn: Turn) -> FinishedRun {
        let Turn {
            id,
            dispatch,
            prompt,
            attachments,
            tools,
            live,
            cancel,
            ..
        } = turn;
        let mut cancel = cancel.expect("Builtin turn has a cancellation receiver");
        let (message, files) = if let Some(attachments) = attachments {
            (
                LlmMessage::Content(attachments.content(prompt)),
                Some(attachments as Arc<dyn Files>),
            )
        } else {
            (LlmMessage::User(prompt), None)
        };
        let mut messages = vec![message];
        let mut run = RunBuffer::new(id, Some(dispatch));
        let status = self
            .complete_turn(&tools, &mut messages, files, &live, &mut run, &mut cancel)
            .await;
        live.emit(
            run.replace(
                EntryId("outcome".into()),
                EntryBody::Status(StatusEntry::Notice {
                    kind: status,
                    summary: match status {
                        NoticeKind::Completed => "Model completed the turn",
                        NoticeKind::NeedsHandoff => "Model requested an unavailable tool",
                        NoticeKind::Cancelled => "Agent turn cancelled",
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
        files: Option<Arc<dyn Files>>,
        live: &Publisher,
        run: &mut RunBuffer,
        cancel: &mut watch::Receiver<bool>,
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
            let response = tokio::select! {
                biased;
                _ = cancel.wait_for(|requested| *requested) => {
                    run.truncate(committed);
                    return NoticeKind::Cancelled;
                }
                response = self.model.complete_with_files(
                    "You are Octoii, a local-first personal assistant.".into(),
                    &self.frozen_context,
                    messages.clone(),
                    tool_gateway::declarations(),
                    files.clone(),
                    |kind, text| {
                        let id = match kind {
                            TextKind::Message(_) => message.clone(),
                            TextKind::Reasoning => reasoning.clone(),
                        };
                        live.emit(run.append(id, kind, text));
                    },
                ) => response,
            };
            let Ok(response) = response else {
                run.truncate(committed);
                return NoticeKind::Unknown;
            };
            for (id, body, supplied) in [
                (
                    message,
                    EntryBody::Message {
                        role: MessageRole::Assistant,
                        markdown: response.text.clone(),
                        attachments: Vec::new(),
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
                // Let an admitted tool finish before closing its dispatch. The
                // tool may be committing a Session mutation when Stop arrives.
                if *cancel.borrow() {
                    return NoticeKind::Cancelled;
                }
                let result = match call.name.as_str() {
                    "execute"
                        if call
                            .arguments
                            .as_object()
                            .is_some_and(|args| args.len() == 1) =>
                    {
                        match call
                            .arguments
                            .get("code")
                            .and_then(serde_json::Value::as_str)
                        {
                            Some(code) => gateway
                                .execute(code)
                                .await
                                .map_err(|error| error.to_string()),
                            None => Err("Tool arguments invalid".into()),
                        }
                    }
                    "search_tools"
                        if call
                            .arguments
                            .as_object()
                            .is_some_and(|args| args.len() == 1) =>
                    {
                        match call
                            .arguments
                            .get("query")
                            .and_then(serde_json::Value::as_str)
                        {
                            Some(query) => gateway
                                .search(query)
                                .await
                                .map_err(|error| error.to_string()),
                            None => Err("Tool arguments invalid".into()),
                        }
                    }
                    _ => Err("Tool unavailable or arguments invalid".into()),
                };
                let suspended = result
                    .as_ref()
                    .is_ok_and(|value| value["status"] == "suspended");
                let result = result.map(|value| value.to_string());
                let is_error = result.is_err();
                let state = if is_error {
                    ExecState::Failed
                } else {
                    ExecState::Completed
                };
                live.emit(run.replace(
                    EntryId(format!("tool/{round}/{index}")),
                    EntryBody::Action(ProcAction::ToolCall {
                        name: call.name.clone(),
                        state,
                        summary: None,
                    }),
                ));
                messages.push(LlmMessage::Tool {
                    call_id: call.id,
                    output: vec![InputContent::text(result.unwrap_or_else(|error| error))],
                    is_error,
                });
                if suspended {
                    return NoticeKind::NeedsHandoff;
                }
            }
        }
        NoticeKind::NeedsHandoff
    }
}
