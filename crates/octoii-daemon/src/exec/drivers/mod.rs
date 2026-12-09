use crate::error::DaemonError;
#[cfg(feature = "harnesses")]
mod acp;
mod builtin;
#[cfg(feature = "harnesses")]
mod direct;
pub(crate) mod profiles;
pub(crate) mod pty;
mod remote_origin;
pub(crate) mod remote_receiver;
mod remote_stop;
pub(crate) mod remote_terminal;
pub(crate) mod terminal;
pub use pty::run_term_holder_entry;
#[cfg(feature = "harnesses")]
use std::path::Path;
use std::{sync::Arc, time::Duration};

use octoii_core::{
    AccessMode, AccountSource, CallerPrincipal, DispatchId, DriverAdmission, DriverCaps,
    DriverKind, FinishedRun, GateError, NoticeKind, ProcEntry, ProcKind, RunId, SkillPrompt,
    SpawnRequest, WorkMode, WorkspaceRegistration,
};
use tokio::{sync::watch, task::JoinHandle};

use octoii_ai::models::Models;

#[cfg(feature = "harnesses")]
mod acp_stdio;
#[cfg(feature = "harnesses")]
use {
    self::acp::AcpSession,
    self::direct::{DirectAccount, DirectSession},
};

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
#[cfg(feature = "harnesses")]
fn reported_command_output(output: &serde_json::Value) -> Option<String> {
    let text = output
        .as_str()
        .or_else(|| output["aggregatedOutput"].as_str())
        .or_else(|| output["output"].as_str())
        .or_else(|| output["stdout"].as_str());
    if let Some(text) = text {
        return Some(octoii_core::command_output_tail(text).to_owned());
    }
    // Some harnesses return a list of text blocks. Keep only the rolling tail.
    let mut tail = None;
    for text in output
        .as_array()?
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
    {
        let text = octoii_core::command_output_tail(text);
        let mut joined: String = tail.take().unwrap_or_default();
        if !joined.is_empty() {
            joined.push('\n');
        }
        joined.push_str(text);
        tail = Some(octoii_core::command_output_tail(&joined).to_owned());
    }
    tail
}

pub(crate) const MAX_PROMPT_BYTES: usize = 128 * 1024;

#[derive(Clone)]
pub(crate) enum Launch {
    Builtin {
        models: Option<(Arc<Models>, String)>,
        default_model: Option<String>,
        role_model: Option<String>,
        stored_key: Option<octoii_protocol::settings::ProviderKey>,
    },
    #[cfg(feature = "harnesses")]
    Acp,
    #[cfg(feature = "harnesses")]
    Direct(DirectAccount),
}

impl Launch {
    pub(crate) fn initial_caps(&self) -> DriverCaps {
        match self {
            Self::Builtin { .. } => BuiltinSession::caps(),
            #[cfg(feature = "harnesses")]
            Self::Acp | Self::Direct(_) => DriverCaps::default(),
        }
    }
}

pub(crate) fn supports(driver: &DriverKind) -> bool {
    match driver {
        DriverKind::Builtin => true,
        #[cfg(feature = "harnesses")]
        DriverKind::Acp { .. } | DriverKind::Direct { .. } => true,
        _ => false,
    }
}

pub(crate) fn settings_providers(
    root: &std::path::Path,
) -> Vec<octoii_protocol::settings::ProviderSettings> {
    use {octoii_core::DirectProvider, octoii_protocol::settings::ProviderSettings};

    let labels = [
        (DirectProvider::Codex, "codex", "Codex Direct"),
        (DirectProvider::Claude, "claude", "Claude Direct"),
    ];
    let mut providers: Vec<_> = labels
        .into_iter()
        .map(|(_provider, id, label)| {
            #[cfg(feature = "harnesses")]
            let detail = match crate::harness::registered_direct_accounts(root, _provider) {
                Some(0) => "No private account registered".into(),
                Some(count) => format!("{count} private account registration(s)"),
                None => "Could not read account registrations".into(),
            };
            #[cfg(not(feature = "harnesses"))]
            let detail = "Direct driver is unavailable in this build".into();
            ProviderSettings {
                id: id.into(),
                label: label.into(),
                detail,
                key_configured: None,
                can_check: false,
            }
        })
        .collect();
    providers.push(ProviderSettings {
        id: "acp".into(),
        label: "ACP (stdio)".into(),
        detail: if cfg!(feature = "harnesses") {
            "Available for an explicitly configured executable"
        } else {
            "ACP is unavailable in this build"
        }
        .into(),
        key_configured: None,
        can_check: false,
    });
    let _ = root;
    providers
}

pub(crate) fn prepare(
    models: Option<&(Arc<Models>, String)>,
    #[cfg(feature = "harnesses")] root: &Path,
    principal: &CallerPrincipal,
    request: &SpawnRequest,
    default_model: Option<String>,
    stored_key: Option<octoii_protocol::settings::ProviderKey>,
) -> Result<Launch> {
    if !principal.is_human() && request.driver != DriverKind::Builtin {
        return Err(GateError::Unauthorized.into());
    }
    if request.kind != ProcKind::Agent
        || (request.driver != DriverKind::Builtin
            && (request.access_mode != AccessMode::Full || request.work_mode != WorkMode::Execute))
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
            request
                .work_mode
                .validate_builtin_access(request.access_mode)?;
            Ok(Launch::Builtin {
                models: models.cloned(),
                default_model,
                role_model: role_model.map(str::to_owned),
                stored_key,
            })
        }
        #[cfg(feature = "harnesses")]
        (DriverKind::Acp { extension_id }, AccountSource::Default)
            if extension_id == "stdio" && Path::new(&request.program).is_absolute() =>
        {
            Ok(Launch::Acp)
        }
        #[cfg(feature = "harnesses")]
        (DriverKind::Direct { provider }, AccountSource::Isolated(account))
            if request.program.is_empty() && request.args.is_empty() =>
        {
            Ok(Launch::Direct(DirectAccount::load(
                root,
                *provider,
                account,
                role_model,
                default_model.as_deref(),
            )?))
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
    #[cfg(feature = "harnesses")]
    interactions: super::interactions::TurnInteractions,
}

pub(crate) struct Session {
    surface: Box<dyn StructuredSurface<Turn = Turn>>,
    pub(super) can_cancel_turn: bool,
    pub(super) model: Option<BuiltinModel>,
    pub(super) native_session_id: Option<String>,
    pub(super) handoff: Option<String>,
    pub(super) first_turn: bool,
    role_prompt: Option<String>,
    #[cfg(feature = "harnesses")]
    restart: Option<Box<(Launch, StructuredLaunch)>>,
}

impl Session {
    pub(super) fn is_closed(&self) -> bool {
        self.surface.is_closed()
    }

    async fn fresh(mut self) -> Result<Self> {
        self.handoff = None;
        #[cfg(feature = "harnesses")]
        if let Some(restart) = self.restart.take() {
            let (launch, spec) = *restart;
            let previous = if matches!(launch, Launch::Direct(_)) {
                self.native_session_id.take()
            } else {
                None
            };
            let (session, _) = launch.spawn(spec).await?;
            if previous.is_some() && previous == session.native_session_id {
                return Err(GateError::Unsupported(
                    "provider returned the previous session during a fresh reset".into(),
                )
                .into());
            }
            drop(self);
            return Ok(session);
        }
        Ok(self)
    }
}

impl StructuredSurface for BuiltinSession {
    type Turn = Turn;

    fn run(&mut self, turn: Turn) -> ProcFuture<'_, FinishedRun> {
        Box::pin(self.run_turn(turn))
    }
}

#[cfg(feature = "harnesses")]
impl StructuredSurface for AcpSession {
    type Turn = Turn;

    fn run(&mut self, turn: Turn) -> ProcFuture<'_, FinishedRun> {
        Box::pin(async move {
            self.run_entries(turn.id, Some(turn.dispatch), turn.prompt, |delta| {
                turn.live.emit(Some(delta))
            })
            .await
        })
    }

    fn is_closed(&self) -> bool {
        AcpSession::is_closed(self)
    }
}

#[cfg(feature = "harnesses")]
impl StructuredSurface for DirectSession {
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
    #[cfg(feature = "harnesses")]
    pub(super) interactions: super::interactions::TurnInteractions,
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
                #[cfg(feature = "harnesses")]
                interactions: input.interactions,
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
    request: SpawnRequest,
    workspace: WorkspaceRegistration,
    continuation: Continuation,
    context: octoii_storage::AgentContext,
    #[cfg(feature = "harnesses")]
    admission: DriverAdmission,
    #[cfg(feature = "harnesses")]
    mcp: Option<octoii_harness_core::McpStdio>,
}

impl ProcDriver for Launch {
    type Launch = StructuredLaunch;
    type Handle = (Session, DriverCaps);
    type Error = DaemonError;

    async fn spawn(self, launch: StructuredLaunch) -> Result<Self::Handle> {
        if launch.continuation.native.is_some()
            && (!cfg!(feature = "harnesses")
                || !matches!(launch.request.driver, DriverKind::Direct { .. }))
        {
            return Err(GateError::Unsupported(
                "native continuation requires a Direct driver".into(),
            )
            .into());
        }
        #[cfg(feature = "harnesses")]
        let restart = (!matches!(self, Self::Builtin { .. })).then(|| {
            Box::new((
                self.clone(),
                StructuredLaunch {
                    continuation: Continuation::default(),
                    ..launch.clone()
                },
            ))
        });
        let StructuredLaunch {
            #[cfg(feature = "harnesses")]
            request,
            workspace,
            continuation,
            context,
            #[cfg(feature = "harnesses")]
            admission,
            #[cfg(feature = "harnesses")]
            mcp,
            ..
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
                        #[cfg(feature = "harnesses")]
                        restart: None,
                    },
                    BuiltinSession::caps(),
                ))
            }
            #[cfg(feature = "harnesses")]
            Launch::Acp => acp_stdio::open(&request, &workspace, admission, mcp)
                .await
                .map(|(session, caps)| {
                    let native_session_id = Some(session.native_session_id());
                    (
                        Session {
                            surface: Box::new(session),
                            can_cancel_turn: false,
                            model: None,
                            native_session_id,
                            handoff: continuation.handoff,
                            first_turn: true,
                            role_prompt,
                            restart,
                        },
                        caps,
                    )
                }),
            #[cfg(feature = "harnesses")]
            Launch::Direct(account) => {
                let (session, handoff) = tokio::time::timeout(SESSION_TIMEOUT, async {
                    if let Some(native) = continuation.native {
                        match DirectSession::open(account.clone(), &workspace.root, mcp.clone(), Some(native)).await {
                            Ok(session) => return Ok((session, None)),
                            Err(error) => tracing::debug!(%error, "native continuation unavailable; opening an independent provider context"),
                        }
                    }
                    DirectSession::open(account, &workspace.root, mcp, None).await.map(|session| (session, continuation.handoff))
                }).await.map_err(host_error)??;
                let native_session_id = Some(session.native_session_id());
                let can_cancel_turn = session.can_interrupt();
                Ok((
                    Session {
                        surface: Box::new(session),
                        can_cancel_turn,
                        model: None,
                        native_session_id,
                        handoff,
                        first_turn: true,
                        role_prompt,
                        restart,
                    },
                    DriverCaps {
                        structured_events: true,
                        native_resume: true,
                        ..DriverCaps::default()
                    },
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
    #[cfg(feature = "harnesses")] mcp: Option<octoii_harness_core::McpStdio>,
) -> StructuredProc {
    let input = request.initial_input.take();
    let task = Task(tokio::task::spawn_local(async move {
        launch
            .spawn(StructuredLaunch {
                request,
                workspace,
                continuation,
                context,
                #[cfg(feature = "harnesses")]
                admission,
                #[cfg(feature = "harnesses")]
                mcp,
            })
            .await
    }));
    StructuredProc::Starting {
        task,
        admission,
        input,
    }
}
