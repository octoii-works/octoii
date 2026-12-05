use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use octoii_core::{
    driver::HarnessDriverKind,
    proc_kernel::{
        DirectProvider, DispatchId, Exploration, FileEdit, FilePatch, FinishedTranscript,
        InteractionKind, ItemId, MessageRole, NoticeKind, PlanStep, RunId, StepState, TextKind,
        TranscriptContent, TranscriptInteraction, TranscriptRun, TranscriptStatus, WorkStep,
    },
};
use octoii_harness_claude::ClaudeAdapter;
use octoii_harness_codex::CodexAdapter;
use octoii_harness_core::{
    AccountStatus, HarnessAdapter, McpStdio, OpenSession, SessionContinuation, StartTurn,
    TurnCorrelation, TurnEventKind,
};
use serde_json::Value;

use super::{store::host_error, transcript::Publisher};
use octoii_client::proc_os::ProcRpcError;

pub(super) struct DirectSession {
    adapter: Box<dyn HarnessAdapter>,
    handle: String,
}

pub(super) struct DirectAccount {
    provider: DirectProvider,
    executable: PathBuf,
    profile: PathBuf,
}

impl DirectAccount {
    pub(super) fn load(
        root: &Path,
        provider: DirectProvider,
        account: &str,
    ) -> Result<Self, ProcRpcError> {
        let driver = match provider {
            DirectProvider::Codex => HarnessDriverKind::Codex,
            DirectProvider::Claude => HarnessDriverKind::Claude,
        };
        let (executable, profile) =
            crate::harness::direct_account(root, driver, account).map_err(host_error)?;
        Ok(Self {
            provider,
            executable,
            profile,
        })
    }
}

impl DirectSession {
    pub(super) async fn open(
        account: DirectAccount,
        cwd: &Path,
        mcp: Option<McpStdio>,
    ) -> Result<Self, ProcRpcError> {
        let DirectAccount {
            provider,
            executable,
            profile,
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
                continuation: SessionContinuation::Create,
                model: None,
                permission_mode: Some(mode.into()),
                mcp_servers: mcp.into_iter().collect(),
            })
            .await
            .map_err(|_| host_error("native provider could not open the authenticated session"))?;
        Ok(Self { adapter, handle })
    }

    pub(super) async fn run(
        &self,
        id: RunId,
        dispatch: DispatchId,
        prompt: String,
        live: &Publisher,
    ) -> FinishedTranscript {
        let correlation = TurnCorrelation {
            provider_handle: self.handle.clone(),
            logical_turn_id: id.0.clone(),
        };
        let mut run = TranscriptRun::new(id, Some(dispatch));
        let status = match self
            .adapter
            .start_turn(StartTurn {
                correlation: correlation.clone(),
                prompt,
            })
            .await
        {
            Ok(()) => self.collect(&correlation, &mut run, live).await,
            Err(_) => NoticeKind::Unknown,
        };
        live.emit(
            run.replace(
                ItemId("outcome".into()),
                TranscriptContent::Status(TranscriptStatus::Notice {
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
        FinishedTranscript {
            items: run.finish(),
            status,
        }
    }

    async fn collect(
        &self,
        correlation: &TurnCorrelation,
        run: &mut TranscriptRun,
        live: &Publisher,
    ) -> NoticeKind {
        let mut tools = BTreeMap::new();
        let mut remaining = super::structured::MAX_RUN_BYTES;
        for _ in 0..8192 {
            let Ok(Some(event)) = self.adapter.next_event().await else {
                break;
            };
            if &event.correlation != correlation {
                break;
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
    run: &mut TranscriptRun,
    tools: &mut BTreeMap<String, WorkStep>,
    event: TurnEventKind,
    remaining: &mut usize,
    live: &Publisher,
) -> Result<Option<NoticeKind>, ()> {
    let update = match event {
        TurnEventKind::TextDelta { text } => {
            *remaining = remaining.checked_sub(text.len()).ok_or(())?;
            live.emit(run.append(
                ItemId("message".into()),
                TextKind::Message(MessageRole::Assistant),
                text,
            ));
            return Ok(None);
        }
        TurnEventKind::ThoughtDelta { text } => {
            *remaining = remaining.checked_sub(text.len()).ok_or(())?;
            live.emit(run.append(ItemId("reasoning".into()), TextKind::Reasoning, text));
            return Ok(None);
        }
        TurnEventKind::ToolCall {
            request_id,
            name,
            input,
        } => {
            let step = new_step(name, &input);
            tools.insert(request_id.clone(), step.clone());
            (
                format!("work/{request_id}"),
                TranscriptContent::WorkStep(step),
            )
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
                TranscriptContent::WorkStep(step.clone()),
            )
        }
        TurnEventKind::StepList {
            request_id,
            payload,
        } => (
            format!("plan/{request_id}"),
            TranscriptContent::Plan(plan(&payload)),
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
        TurnEventKind::Question { request_id, .. } => {
            live.emit(interaction(
                run,
                request_id,
                InteractionKind::Question,
                "Provider requested user input",
            ));
            return Ok(Some(NoticeKind::NeedsHandoff));
        }
        TurnEventKind::Completed => return Ok(Some(NoticeKind::Completed)),
        TurnEventKind::Cancelled => return Ok(Some(NoticeKind::Cancelled)),
        TurnEventKind::Failed { .. } => return Ok(Some(NoticeKind::Failed)),
        TurnEventKind::Unknown { .. } | TurnEventKind::ProviderHandle { .. } => {
            return Ok(Some(NoticeKind::Unknown));
        }
    };
    let size = postcard::to_stdvec(&update).map_err(|_| ())?.len();
    *remaining = remaining.checked_sub(size).ok_or(())?;
    live.emit(run.replace(ItemId(update.0), update.1));
    Ok(None)
}

fn interaction(
    run: &mut TranscriptRun,
    request_id: String,
    kind: InteractionKind,
    summary: &str,
) -> Option<octoii_core::proc_kernel::LiveDelta> {
    run.replace(
        ItemId(format!("interaction/{request_id}")),
        TranscriptContent::Interaction(TranscriptInteraction {
            request_id,
            kind,
            summary: summary.into(),
        }),
    )
}

fn new_step(name: String, input: &Value) -> WorkStep {
    let state = StepState::Running;
    match name.as_str() {
        "commandExecution" | "Bash" => WorkStep::Command {
            label: "Command".into(),
            command: input["command"].as_str().map(str::to_owned),
            state,
            exit_code: None,
        },
        "fileChange" | "Edit" | "Write" => WorkStep::FileEdit {
            files: edits(input),
            state,
            unified_patch: None,
        },
        "Read" => WorkStep::Explore {
            operations: input["file_path"]
                .as_str()
                .map(|path| Exploration::Read { path: path.into() })
                .into_iter()
                .collect(),
            state,
        },
        "Glob" | "Grep" | "webSearch" => WorkStep::Explore {
            operations: vec![Exploration::Search {
                query: None,
                label: Some(name),
            }],
            state,
        },
        _ => WorkStep::ToolCall {
            name,
            state,
            summary: None,
        },
    }
}

fn update_step(step: &mut WorkStep, next: StepState, output: Option<&Value>) {
    match step {
        WorkStep::Command {
            state, exit_code, ..
        } => {
            *state = next;
            *exit_code = output
                .and_then(|output| output["exitCode"].as_i64())
                .and_then(|code| i32::try_from(code).ok());
        }
        WorkStep::FileEdit {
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
        WorkStep::Explore { state, .. } | WorkStep::ToolCall { state, .. } => *state = next,
    }
}

fn edits(input: &Value) -> Vec<FileEdit> {
    let file = |path: &str, patch| FileEdit {
        path: path.into(),
        previous_path: None,
        diff: None,
        patch,
        lines: Vec::new(),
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

fn state(status: &str) -> StepState {
    match status {
        "pending" => StepState::Pending,
        "inProgress" | "in_progress" => StepState::Running,
        "completed" => StepState::Completed,
        "failed" => StepState::Failed,
        "cancelled" => StepState::Cancelled,
        _ => StepState::Unknown,
    }
}
