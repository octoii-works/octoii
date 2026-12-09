use crate::error::DaemonError;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use octoii_core::{
    DirectProvider, EntryBody, EntryId, ExecState, FileEdit, FilePatch, FinishedRun, InspectOp,
    InteractionKind, InteractionPrompt, MessageRole, NoticeKind, PlanStep, ProcAction, RunBuffer,
    StatusEntry, TextKind,
};
use octoii_harness_claude::ClaudeAdapter;
use octoii_harness_codex::CodexAdapter;
use octoii_harness_core::{
    AccountStatus, Control, ControlRequest, HarnessAdapter, HarnessControl, InteractionResolution,
    McpStdio, OpenSession, SessionContinuation, StartTurn, TurnCorrelation, TurnEventKind,
};
use serde_json::Value;
use tokio::sync::watch;

use crate::{hub::entry_stream::Publisher, store::host_error};

use super::{super::interactions::TurnInteractions, Turn};
use octoii_protocol::interaction::InteractionReply;

pub(crate) struct DirectSession {
    adapter: Box<dyn HarnessAdapter>,
    handle: String,
}

#[derive(Clone)]
pub(crate) struct DirectAccount {
    provider: DirectProvider,
    executable: PathBuf,
    profile: PathBuf,
    model: Option<String>,
}

impl DirectAccount {
    pub(crate) fn load(
        root: &Path,
        provider: DirectProvider,
        account: &str,
        model: Option<&str>,
        preferred: Option<&str>,
    ) -> Result<Self, DaemonError> {
        let (executable, profile) =
            crate::harness::direct_account(root, provider, account).map_err(host_error)?;
        let name = match provider {
            DirectProvider::Codex => "openai",
            DirectProvider::Claude => "anthropic",
        };
        let local_model = |reference: &str| {
            let (provider, model) = reference.split_once('/')?;
            (provider == name && !model.is_empty()).then(|| model.to_owned())
        };
        let model = if let Some(reference) = model {
            Some(local_model(reference).ok_or_else(|| {
                octoii_core::GateError::InvalidRequest(
                    "the role model must use the authorized account's provider".into(),
                )
            })?)
        } else {
            preferred.and_then(local_model)
        };
        Ok(Self {
            provider,
            executable,
            profile,
            model,
        })
    }
}

impl DirectSession {
    pub(crate) async fn open(
        account: DirectAccount,
        cwd: &Path,
        mcp: Option<McpStdio>,
        resume: Option<String>,
    ) -> Result<Self, DaemonError> {
        let DirectAccount {
            provider,
            executable,
            profile,
            model,
        } = account;
        let mode = match provider {
            DirectProvider::Codex => "workspace-write",
            DirectProvider::Claude => "default",
        };
        let adapter: Box<dyn HarnessAdapter> = match provider {
            DirectProvider::Codex => Box::new(
                CodexAdapter::new(executable, &profile, AccountStatus::Ready, BTreeMap::new())
                    .map_err(host_error)?,
            ),
            DirectProvider::Claude => Box::new(
                ClaudeAdapter::new(executable, &profile, AccountStatus::Ready, BTreeMap::new())
                    .map_err(host_error)?,
            ),
        };
        let handle = adapter
            .open_session(OpenSession {
                cwd: cwd.to_owned(),
                continuation: resume.map_or(SessionContinuation::Create, |provider_handle| {
                    SessionContinuation::Resume { provider_handle }
                }),
                model,
                permission_mode: Some(mode.into()),
                mcp_servers: mcp.into_iter().collect(),
            })
            .await
            .map_err(|_| host_error("native provider could not open the authenticated session"))?;
        Ok(Self { adapter, handle })
    }

    pub(super) fn native_session_id(&self) -> String {
        self.handle.clone()
    }

    pub(super) fn can_interrupt(&self) -> bool {
        self.adapter
            .capabilities()
            .controls
            .contains(&HarnessControl::Interrupt)
    }

    pub(super) async fn run_turn(&self, turn: Turn) -> FinishedRun {
        let Turn {
            id,
            dispatch,
            prompt,
            live,
            cancel,
            interactions,
            ..
        } = turn;
        let correlation = TurnCorrelation {
            provider_handle: self.handle.clone(),
            logical_turn_id: id.0.clone(),
        };
        let mut run = RunBuffer::new(id, Some(dispatch));
        let status = match self
            .adapter
            .start_turn(StartTurn {
                correlation: correlation.clone(),
                prompt,
            })
            .await
        {
            Ok(()) => {
                self.collect(&correlation, &mut run, &live, &interactions, cancel)
                    .await
            }
            Err(_) => NoticeKind::Unknown,
        };
        live.emit(
            run.replace(
                EntryId("outcome".into()),
                EntryBody::Status(StatusEntry::Notice {
                    kind: status,
                    summary: match status {
                        NoticeKind::Completed => "Provider completed the turn",
                        NoticeKind::Cancelled => "Provider cancelled the turn",
                        NoticeKind::Failed => "Provider reported a failed turn",
                        NoticeKind::NeedsHandoff => "Provider interaction requires handoff",
                        _ => "Provider outcome could not be verified",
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

    async fn collect(
        &self,
        correlation: &TurnCorrelation,
        run: &mut RunBuffer,
        live: &Publisher,
        interactions: &TurnInteractions,
        cancel: Option<watch::Receiver<bool>>,
    ) -> NoticeKind {
        let Some(mut cancel) = cancel else {
            return self
                .collect_events(correlation, run, live, interactions, None)
                .await;
        };
        let events =
            self.collect_events(correlation, run, live, interactions, Some(cancel.clone()));
        tokio::pin!(events);
        tokio::select! {
            biased;
            status = &mut events => status,
            requested = async { cancel.wait_for(|requested| *requested).await.is_ok() } => {
                if !requested {
                    return events.await;
                }
                // Keep polling the same stream to the provider's terminal event.
                let (status, result) = tokio::join!(
                    events,
                    self.adapter.control(ControlRequest {
                        correlation: correlation.clone(),
                        control: Control::Interrupt,
                    }),
                );
                if let Err(error) = result {
                    tracing::debug!(%error, "Direct turn interrupt was not confirmed");
                }
                status
            }
        }
    }

    async fn collect_events(
        &self,
        correlation: &TurnCorrelation,
        run: &mut RunBuffer,
        live: &Publisher,
        interactions: &TurnInteractions,
        mut cancel: Option<watch::Receiver<bool>>,
    ) -> NoticeKind {
        let mut tools = BTreeMap::new();
        let mut remaining = super::MAX_RUN_BYTES;
        for _ in 0..8192 {
            let Ok(Some(event)) = self.adapter.next_event().await else {
                break;
            };
            if &event.correlation != correlation {
                break;
            }
            if let TurnEventKind::Question {
                request_id,
                payload,
            } = event.kind
            {
                let summary = question_summary(&payload);
                let Ok(mut prompt) = interactions
                    .request(InteractionKind::Question, &summary)
                    .await
                else {
                    return NoticeKind::NeedsHandoff;
                };
                live.emit(interaction(
                    run,
                    prompt.id().to_owned(),
                    InteractionKind::Question,
                    &summary,
                ));
                let answer = tokio::select! {
                    biased;
                    _ = async {
                        if let Some(cancel) = &mut cancel {
                            let _ = cancel.wait_for(|requested| *requested).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => continue,
                    answer = prompt.answer() => answer,
                };
                let Ok(InteractionReply::Text(answer) | InteractionReply::Option(answer)) = answer
                else {
                    return NoticeKind::NeedsHandoff;
                };
                if self
                    .adapter
                    .resolve_interaction(InteractionResolution {
                        correlation: correlation.clone(),
                        request_id,
                        response: serde_json::json!({"approved": true, "answer": answer}),
                    })
                    .await
                    .is_err()
                    || interactions.resume(prompt.id()).await.is_err()
                {
                    return NoticeKind::NeedsHandoff;
                }
                continue;
            }
            match project(run, &mut tools, event.kind, &mut remaining, live) {
                Ok(Some(status)) => return status,
                Ok(None) => {}
                Err(()) => break,
            }
        }
        NoticeKind::Unknown
    }
}

fn project(
    run: &mut RunBuffer,
    tools: &mut BTreeMap<String, ProcAction>,
    event: TurnEventKind,
    remaining: &mut usize,
    live: &Publisher,
) -> Result<Option<NoticeKind>, ()> {
    let update = match event {
        TurnEventKind::TextDelta { text } => {
            *remaining = remaining.checked_sub(text.len()).ok_or(())?;
            live.emit(run.append(
                EntryId("message".into()),
                TextKind::Message(MessageRole::Assistant),
                text,
            ));
            return Ok(None);
        }
        TurnEventKind::ThoughtDelta { text } => {
            *remaining = remaining.checked_sub(text.len()).ok_or(())?;
            live.emit(run.append(EntryId("reasoning".into()), TextKind::Reasoning, text));
            return Ok(None);
        }
        TurnEventKind::ToolCall {
            request_id,
            name,
            input,
        } => {
            let step = new_step(name, &input);
            tools.insert(request_id.clone(), step.clone());
            (format!("work/{request_id}"), EntryBody::Action(step))
        }
        TurnEventKind::ToolUpdate {
            request_id,
            status,
            output,
        } => {
            let Some(step) = tools.get_mut(&request_id) else {
                return Ok(None);
            };
            update_step(step, state(&status), output.as_ref());
            (
                format!("work/{request_id}"),
                EntryBody::Action(step.clone()),
            )
        }
        TurnEventKind::StepList {
            request_id,
            payload,
        } => (
            format!("plan/{request_id}"),
            EntryBody::Plan(plan(&payload)),
        ),
        TurnEventKind::Exploration { .. } => {
            // No kernel Proc identity accompanies provider-native delegation.
            return Ok(Some(NoticeKind::NeedsHandoff));
        }
        TurnEventKind::Approval { request_id, .. } => {
            live.emit(interaction(
                run,
                request_id,
                InteractionKind::Approval,
                "Provider requested approval",
            ));
            return Ok(Some(NoticeKind::NeedsHandoff));
        }
        TurnEventKind::Question { .. } => return Err(()),
        TurnEventKind::Completed => return Ok(Some(NoticeKind::Completed)),
        TurnEventKind::Cancelled => return Ok(Some(NoticeKind::Cancelled)),
        TurnEventKind::Failed { .. } => return Ok(Some(NoticeKind::Failed)),
        TurnEventKind::Unknown { .. } | TurnEventKind::ProviderHandle { .. } => {
            return Ok(Some(NoticeKind::Unknown));
        }
    };
    let size = postcard::to_stdvec(&update).map_err(|_| ())?.len();
    *remaining = remaining.checked_sub(size).ok_or(())?;
    live.emit(run.replace(EntryId(update.0), update.1));
    Ok(None)
}

fn question_summary(payload: &Value) -> String {
    let questions = payload["questions"].as_array().or_else(|| {
        payload
            .pointer("/input/questions")
            .and_then(Value::as_array)
    });
    let Some(question) = questions.and_then(|rows| rows.first()) else {
        return "Provider requested user input".into();
    };
    let mut summary: String = question["question"]
        .as_str()
        .unwrap_or("Provider requested user input")
        .chars()
        .take(512)
        .collect();
    if let Some(options) = question["options"].as_array() {
        for label in options
            .iter()
            .take(12)
            .filter_map(|option| option["label"].as_str())
        {
            summary.push_str("\n- ");
            summary.extend(label.chars().take(96));
        }
    }
    summary
}

fn interaction(
    run: &mut RunBuffer,
    request_id: String,
    kind: InteractionKind,
    summary: &str,
) -> Option<octoii_core::EntryDelta> {
    run.replace(
        EntryId(format!("interaction/{request_id}")),
        EntryBody::Interaction(InteractionPrompt {
            request_id,
            kind,
            summary: summary.into(),
        }),
    )
}

fn new_step(name: String, input: &Value) -> ProcAction {
    let state = ExecState::Running;
    match name.as_str() {
        "commandExecution" | "Bash" => ProcAction::Command {
            label: "Command".into(),
            command: input["command"].as_str().map(str::to_owned),
            state,
            exit_code: None,
            output_tail: None,
            output_artifact: None,
        },
        "fileChange" | "Edit" | "Write" => ProcAction::FileEdit {
            files: edits(input),
            state,
            unified_patch: None,
        },
        "Read" => ProcAction::Explore {
            operations: input["file_path"]
                .as_str()
                .map(|path| InspectOp::Read { path: path.into() })
                .into_iter()
                .collect(),
            state,
        },
        "Glob" | "Grep" | "webSearch" => ProcAction::Explore {
            operations: vec![InspectOp::Search {
                query: None,
                label: Some(name),
            }],
            state,
        },
        _ => ProcAction::ToolCall {
            name,
            state,
            summary: None,
        },
    }
}

fn update_step(step: &mut ProcAction, next: ExecState, output: Option<&Value>) {
    match step {
        ProcAction::Command {
            state,
            exit_code,
            output_tail,
            ..
        } => {
            *state = next;
            if let Some(output) = output {
                if let Some(code) = output["exitCode"]
                    .as_i64()
                    .and_then(|code| i32::try_from(code).ok())
                {
                    *exit_code = Some(code);
                }
                if next == ExecState::Running
                    && let Some(chunk) = output.as_str()
                {
                    let previous = output_tail.take().unwrap_or_default();
                    let chunk_tail = octoii_core::command_output_tail(chunk);
                    let joined = if chunk_tail.len() == chunk.len() {
                        previous + chunk_tail
                    } else {
                        chunk_tail.to_owned()
                    };
                    *output_tail = Some(octoii_core::command_output_tail(&joined).to_owned());
                } else if let Some(tail) = super::reported_command_output(output) {
                    *output_tail = Some(tail);
                }
            }
        }
        ProcAction::FileEdit {
            state,
            files,
            unified_patch,
        } => {
            *state = next;
            if let Some(output) = output {
                let changes = edits(output);
                if !changes.is_empty() {
                    *files = changes;
                    *unified_patch = output["changes"]
                        .as_array()
                        .map(|changes| {
                            changes
                                .iter()
                                .filter_map(|change| change["diff"].as_str())
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .filter(|patch| !patch.is_empty());
                }
            }
        }
        ProcAction::Explore { state, .. } | ProcAction::ToolCall { state, .. } => *state = next,
    }
}

fn edits(input: &Value) -> Vec<FileEdit> {
    let file = |path: &str, patch| FileEdit {
        path: path.into(),
        previous_path: None,
        patch,
    };
    if let Some(changes) = input["changes"].as_array() {
        return changes
            .iter()
            .filter_map(|change| Some(file(change["path"].as_str()?, None)))
            .collect();
    }
    input["file_path"]
        .as_str()
        .map(|path| {
            let patch = input["new_string"]
                .as_str()
                .or_else(|| input["content"].as_str())
                .map(|after| FilePatch {
                    before: input["old_string"].as_str().map(str::to_owned),
                    after: after.into(),
                });
            file(path, patch)
        })
        .into_iter()
        .collect()
}

fn plan(payload: &Value) -> Vec<PlanStep> {
    payload["plan"]
        .as_array()
        .or_else(|| payload["todos"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(PlanStep {
                label: entry["step"]
                    .as_str()
                    .or_else(|| entry["content"].as_str())?
                    .into(),
                state: state(entry["status"].as_str()?),
            })
        })
        .collect()
}

fn state(status: &str) -> ExecState {
    match status {
        "pending" => ExecState::Pending,
        "inProgress" | "in_progress" => ExecState::Running,
        "completed" => ExecState::Completed,
        "failed" => ExecState::Failed,
        "cancelled" => ExecState::Cancelled,
        _ => ExecState::Unknown,
    }
}
