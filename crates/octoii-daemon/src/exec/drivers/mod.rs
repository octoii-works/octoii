use crate::error::DaemonError;
mod builtin;
pub(crate) mod profiles;
pub(crate) mod pty;
mod remote_origin;
pub(crate) mod remote_receiver;
mod remote_stop;
pub(crate) mod remote_terminal;
pub(crate) mod terminal;
pub use pty::run_term_holder_entry;
use std::{sync::Arc, time::Duration};

use octoii_core::{
    AccessMode, AccountSource, CallerPrincipal, DispatchId, DriverAdmission, DriverCaps,
    DriverKind, FinishedRun, GateError, NoticeKind, ProcEntry, ProcKind, RunId, SkillPrompt,
    SpawnRequest, WorkspaceRegistration,
};
use tokio::{sync::watch, task::JoinHandle};

use octoii_ai::models::Models;

use self::builtin::BuiltinSession;
use crate::{
    exec::{ApprovalDispatchGate, attachments::RunAttachments, tool_gateway::ToolGateway},
    hub::entry_stream::{LiveRun, Publisher},
    store::{PendingDispatch, host_error},
};
use octoii_core::{ProcDriver, ProcFuture, StructuredSurface};
use octoii_runtime::BuiltinModel;

type Result<T> = std::result::Result<T, DaemonError>;

const SESSION_TIMEOUT: Duration = Duration::from_secs(20);
const RUN_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const MAX_RUN_BYTES: usize = 512 * 1024;

pub(crate) const MAX_PROMPT_BYTES: usize = 128 * 1024;

#[derive(Clone)]
pub(crate) enum Launch {
    Builtin {
        models: Option<(Arc<Models>, String)>,
        default_model: Option<String>,
        role_model: Option<String>,
        stored_key: Option<octoii_protocol::settings::ProviderKey>,
    },
}

impl Launch {
    pub(crate) fn initial_caps(&self) -> DriverCaps {
        match self {
            Self::Builtin { .. } => BuiltinSession::caps(),
        }
    }
}

pub(crate) fn supports(driver: &DriverKind) -> bool {
    matches!(driver, DriverKind::Builtin)
}

pub(crate) fn settings_providers(
    root: &std::path::Path,
) -> Vec<octoii_protocol::settings::ProviderSettings> {
    let _ = root;
    Vec::new()
}

pub(crate) fn prepare(
    models: Option<&(Arc<Models>, String)>,
    principal: &CallerPrincipal,
    request: &SpawnRequest,
    default_model: Option<String>,
    stored_key: Option<octoii_protocol::settings::ProviderKey>,
) -> Result<Launch> {
    if !principal.is_human() && request.driver != DriverKind::Builtin {
        return Err(GateError::Unauthorized.into());
    }
    if request.kind != ProcKind::Agent
        || (request.driver != DriverKind::Builtin && request.access_mode != AccessMode::Full)
        || request.initial_pty_size.is_some()
        || !request.env_overrides.is_empty()
        || (request.driver != DriverKind::Builtin
            && request
                .granted_caps
                .iter()
                .any(|capability| !matches!(capability, octoii_core::Capability::Schedule)))
        || matches!(request.skill_prompt, SkillPrompt::Custom(_))
    {
        return Err(GateError::Unsupported("structured driver launch policy".into()).into());
    }
    if request
        .initial_input
        .as_ref()
        .is_some_and(|text| text.len() > MAX_PROMPT_BYTES)
    {
        return Err(GateError::InvalidRequest("prompt exceeds the input budget".into()).into());
    }
    let role_model = request
        .resolved_role
        .as_ref()
        .and_then(|role| role.model.as_deref());
    if role_model.is_some()
        && !matches!(
            request.driver,
            DriverKind::Builtin | DriverKind::Direct { .. }
        )
    {
        return Err(GateError::Unsupported(
            "the selected driver does not accept a model override".into(),
        )
        .into());
    }
    match (&request.driver, &request.account_source) {
        (DriverKind::Builtin, AccountSource::Default)
            if request.program.is_empty() && request.args.is_empty() =>
        {
            Ok(Launch::Builtin {
                models: models.cloned(),
                default_model,
                role_model: role_model.map(str::to_owned),
                stored_key,
            })
        }
        _ => {
            Err(GateError::InvalidRequest("invalid structured executable or account".into()).into())
        }
    }
}

pub(crate) struct Turn {
    id: RunId,
    dispatch: DispatchId,
    prompt: String,
    attachments: Option<Arc<RunAttachments>>,
    tools: ToolGateway,
    live: Publisher,
    cancel: Option<watch::Receiver<bool>>,
}

pub(crate) struct Session {
    surface: Box<dyn StructuredSurface<Turn = Turn>>,
    pub(super) can_cancel_turn: bool,
    pub(super) model: Option<BuiltinModel>,
    pub(super) native_session_id: Option<String>,
    pub(super) handoff: Option<String>,
    pub(super) first_turn: bool,
    role_prompt: Option<String>,
}

impl Session {
    pub(super) fn is_closed(&self) -> bool {
        self.surface.is_closed()
    }

    async fn fresh(mut self) -> Result<Self> {
        self.handoff = None;
        Ok(self)
    }
}

impl StructuredSurface for BuiltinSession {
    type Turn = Turn;

    fn run(&mut self, turn: Turn) -> ProcFuture<'_, FinishedRun> {
        Box::pin(self.run_turn(turn))
    }
}

pub(crate) enum StructuredProc {
    Starting {
        task: Task<Result<(Session, DriverCaps)>>,
        admission: DriverAdmission,
        input: Option<String>,
    },
    Idle(Session),
    Running {
        task: Task<(Option<Session>, Option<FinishedRun>)>,
        dispatch: PendingDispatch,
        live: LiveRun,
        model: Option<BuiltinModel>,
        cancel: Option<watch::Sender<bool>>,
    },
}

pub(crate) struct Task<T>(JoinHandle<T>);

impl<T> Task<T> {
    pub(crate) fn is_finished(&self) -> bool {
        self.0.is_finished()
    }

    pub(crate) async fn finish(mut self) -> Result<T> {
        (&mut self.0).await.map_err(host_error)
    }

    pub(super) async fn cancel(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) struct RunInput {
    pub(super) prompt: String,
    pub(super) previous: Option<String>,
    pub(super) fresh: bool,
    pub(super) attachments: Option<Arc<RunAttachments>>,
    pub(super) cancel: Option<watch::Receiver<bool>>,
}

pub(super) fn start_run(
    mut session: Session,
    dispatch: DispatchId,
    input: RunInput,
    tools: ToolGateway,
    approval: Option<ApprovalDispatchGate>,
    live: Publisher,
) -> Task<(Option<Session>, Option<FinishedRun>)> {
    let run = RunId(hex::encode(dispatch.0));
    Task(tokio::task::spawn_local(async move {
        if let Some(approval) = approval
            && let Err(error) = approval.verify().await
        {
            tracing::debug!(%error, "Mobile approval lost permission before provider submission");
            return (
                Some(session),
                Some(FinishedRun {
                    entries: Vec::new(),
                    status: NoticeKind::Expired,
                }),
            );
        }
        if input.fresh {
            session = match session.fresh().await {
                Ok(session) => session,
                Err(error) => {
                    tracing::warn!(%error, "could not open a fresh provider session");
                    return (None, None);
                }
            };
        }
        let first_turn = session.first_turn || input.fresh;
        let role = if first_turn {
            session.role_prompt.as_deref()
        } else {
            None
        };
        session.first_turn = false;
        let handoff = if session.model.is_none() {
            session
                .handoff
                .take()
                .map(|text| format!("Previous task handoff:\n{text}\n\nCurrent task:"))
        } else {
            input.previous
        };
        let context = octoii_core::ContextBuilder {
            os_prompt: None,
            project: &[],
            native_context_files: &[],
            role,
            handoff: handoff.as_deref(),
        };
        let prompt = context.task_input(ProcKind::Agent, &input.prompt);
        // A failed dispatch or disconnected peer says nothing about whether
        // external effects happened. Do not reuse that session automatically.
        let result = tokio::time::timeout(
            RUN_TIMEOUT,
            session.surface.run(Turn {
                id: run,
                dispatch,
                prompt,
                attachments: input.attachments,
                tools,
                live,
                cancel: input.cancel,
            }),
        )
        .await
        .ok()
        .filter(|run| fits_cold_log(&run.entries));
        if session.model.is_some()
            && result
                .as_ref()
                .is_some_and(|run| run.status == NoticeKind::Cancelled)
        {
            session.first_turn = first_turn;
        }
        (Some(session), result)
    }))
}

fn fits_cold_log(entries: &[ProcEntry]) -> bool {
    let mut size = 0;
    entries.iter().all(|item| {
        if let Ok(wire) = postcard::to_stdvec(item) {
            size += wire.len();
            size <= MAX_RUN_BYTES
        } else {
            false
        }
    })
}

#[derive(Clone, Default)]
pub(super) struct Continuation {
    pub(super) native: Option<String>,
    pub(super) handoff: Option<String>,
}

#[derive(Clone)]
pub(crate) struct StructuredLaunch {
    workspace: WorkspaceRegistration,
    continuation: Continuation,
    context: octoii_storage::AgentContext,
}

impl ProcDriver for Launch {
    type Launch = StructuredLaunch;
    type Handle = (Session, DriverCaps);
    type Error = DaemonError;

    async fn spawn(self, launch: StructuredLaunch) -> Result<Self::Handle> {
        if launch.continuation.native.is_some() {
            return Err(GateError::Unsupported(
                "native continuation is unavailable for the builtin driver".into(),
            )
            .into());
        }
        let StructuredLaunch {
            workspace,
            continuation,
            context,
        } = launch;
        if crate::platform::workspace::workspace_identity(&workspace.root).map_err(host_error)?
            != workspace.identity
        {
            return Err(GateError::StaleWorkspace.into());
        }
        let prompt = context.prompt();
        let role_prompt = (!prompt.is_empty()).then_some(prompt);
        match self {
            Launch::Builtin {
                models,
                default_model,
                role_model,
                stored_key,
            } => {
                let session = tokio::time::timeout(
                    SESSION_TIMEOUT,
                    BuiltinSession::open(
                        models,
                        default_model,
                        role_model.as_deref(),
                        stored_key,
                        role_prompt.unwrap_or_default(),
                    ),
                )
                .await
                .map_err(host_error)??;
                let model = Some(session.model());
                Ok((
                    Session {
                        surface: Box::new(session),
                        can_cancel_turn: true,
                        model,
                        native_session_id: None,
                        handoff: continuation.handoff,
                        first_turn: true,
                        role_prompt: None,
                    },
                    BuiltinSession::caps(),
                ))
            }
        }
    }
}

pub(super) fn start(
    launch: Launch,
    mut request: SpawnRequest,
    workspace: WorkspaceRegistration,
    admission: DriverAdmission,
    continuation: Continuation,
    context: octoii_storage::AgentContext,
) -> StructuredProc {
    let input = request.initial_input.take();
    let task = Task(tokio::task::spawn_local(async move {
        launch
            .spawn(StructuredLaunch {
                workspace,
                continuation,
                context,
            })
            .await
    }));
    StructuredProc::Starting {
        task,
        admission,
        input,
    }
}
