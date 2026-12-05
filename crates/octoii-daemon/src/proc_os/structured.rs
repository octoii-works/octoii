#[cfg(feature = "harnesses")]
use std::path::Path;
use std::{sync::Arc, time::Duration};

use octoii_core::proc_kernel::{
    AccessMode, AccountSource, CallerPrincipal, DispatchId, DriverAdmission, DriverCaps,
    DriverKind, FinishedTranscript, GateError, NoticeKind, ProcKind, RunId, SkillPrompt,
    SpawnRequest, TranscriptItem, WorkMode, WorkspaceRegistration,
};
use tokio::task::JoinHandle;

use octoii_ai::models::Models;

#[cfg(feature = "harnesses")]
mod acp_stdio;
#[cfg(feature = "harnesses")]
use {
    super::direct::{DirectAccount, DirectSession},
    crate::acp::AcpSession,
};

use super::{
    builtin::BuiltinSession,
    pty,
    runtime::ApprovalDispatchGate,
    runtime::tool_gateway::ToolGateway,
    store::{PendingDispatch, host_error},
    transcript::{LiveRun, Publisher},
};
use octoii_client::proc_os::ProcRpcError;

type Result<T> = std::result::Result<T, ProcRpcError>;

const SESSION_TIMEOUT: Duration = Duration::from_secs(20);
const RUN_TIMEOUT: Duration = Duration::from_secs(300);
pub(super) const MAX_RUN_BYTES: usize = 512 * 1024;
pub(super) const MAX_PROMPT_BYTES: usize = 128 * 1024;

pub(super) enum Launch {
    Builtin(Option<(Arc<Models>, String)>),
    #[cfg(feature = "harnesses")]
    Acp,
    #[cfg(feature = "harnesses")]
    Direct(DirectAccount),
}

impl Launch {
    pub(super) fn initial_caps(&self) -> DriverCaps {
        match self {
            Self::Builtin(_) => BuiltinSession::caps(),
            #[cfg(feature = "harnesses")]
            Self::Acp | Self::Direct(_) => DriverCaps::default(),
        }
    }
}

pub(super) fn supports(driver: &DriverKind) -> bool {
    match driver {
        DriverKind::Builtin => true,
        #[cfg(feature = "harnesses")]
        DriverKind::Acp { .. } | DriverKind::Direct { .. } => true,
        _ => false,
    }
}

pub(super) fn prepare(
    models: Option<&(Arc<Models>, String)>,
    #[cfg(feature = "harnesses")] root: &Path,
    principal: &CallerPrincipal,
    request: &SpawnRequest,
) -> Result<Launch> {
    if !principal.is_human() {
        return Err(GateError::Unauthorized.into());
    }
    if request.kind != ProcKind::Agent
        || (request.driver != DriverKind::Builtin && request.access_mode != AccessMode::Full)
        || request.work_mode != WorkMode::Execute
        || request.initial_pty_size.is_some()
        || !request.env_overrides.is_empty()
        || !request.granted_caps.is_empty()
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
    match (&request.driver, &request.account_source) {
        (DriverKind::Builtin, AccountSource::Default)
            if request.program.is_empty() && request.args.is_empty() =>
        {
            Ok(Launch::Builtin(models.cloned()))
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
                root, *provider, account,
            )?))
        }
        _ => {
            Err(GateError::InvalidRequest("invalid structured executable or account".into()).into())
        }
    }
}

pub(super) enum Session {
    Builtin(BuiltinSession),
    #[cfg(feature = "harnesses")]
    Acp(AcpSession),
    #[cfg(feature = "harnesses")]
    Direct(DirectSession),
}

impl Session {
    pub(super) fn is_closed(&self) -> bool {
        match self {
            #[cfg(feature = "harnesses")]
            Self::Acp(session) => session.is_closed(),
            _ => false,
        }
    }

    async fn run(
        &mut self,
        id: RunId,
        dispatch: DispatchId,
        prompt: String,
        previous: Option<String>,
        tools: ToolGateway,
        live: Publisher,
    ) -> FinishedTranscript {
        match self {
            Self::Builtin(session) => {
                session
                    .run(id, dispatch, prompt, previous, &tools, &live)
                    .await
            }
            #[cfg(feature = "harnesses")]
            Self::Acp(session) => {
                session
                    .run_transcript(id, Some(dispatch), prompt, |delta| live.emit(Some(delta)))
                    .await
            }
            #[cfg(feature = "harnesses")]
            Self::Direct(session) => session.run(id, dispatch, prompt, &live).await,
        }
    }
}

pub(super) enum StructuredProc {
    Starting {
        task: Task<Result<(Session, DriverCaps)>>,
        admission: DriverAdmission,
        input: Option<String>,
    },
    Idle(Session),
    Running {
        task: Task<(Session, Option<FinishedTranscript>)>,
        dispatch: PendingDispatch,
        live: LiveRun,
    },
}

pub(super) struct Task<T>(JoinHandle<T>);

impl<T> Task<T> {
    pub(super) fn is_finished(&self) -> bool {
        self.0.is_finished()
    }

    pub(super) async fn finish(mut self) -> Result<T> {
        (&mut self.0).await.map_err(host_error)
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) fn start_run(
    mut session: Session,
    dispatch: DispatchId,
    prompt: String,
    previous: Option<String>,
    tools: ToolGateway,
    approval: Option<ApprovalDispatchGate>,
    live: Publisher,
) -> Task<(Session, Option<FinishedTranscript>)> {
    let run = RunId(hex::encode(dispatch.0));
    Task(tokio::task::spawn_local(async move {
        if let Some(approval) = approval
            && let Err(error) = approval.verify().await
        {
            tracing::debug!(%error, "Mobile approval lost permission before provider submission");
            return (
                session,
                Some(FinishedTranscript {
                    items: Vec::new(),
                    status: NoticeKind::Expired,
                }),
            );
        }
        // A failed dispatch or disconnected peer says nothing about whether
        // external effects happened. Do not reuse that session automatically.
        let result = tokio::time::timeout(
            RUN_TIMEOUT,
            session.run(run, dispatch, prompt, previous, tools, live),
        )
        .await
        .ok()
        .filter(|run| fits_cold_log(&run.items));
        (session, result)
    }))
}

fn fits_cold_log(items: &[TranscriptItem]) -> bool {
    let mut size = 0;
    items.iter().all(|item| {
        if let Ok(wire) = postcard::to_stdvec(item) {
            size += wire.len();
            size <= MAX_RUN_BYTES
        } else {
            false
        }
    })
}

pub(super) fn start(
    launch: Launch,
    mut request: SpawnRequest,
    workspace: WorkspaceRegistration,
    admission: DriverAdmission,
    #[cfg(feature = "harnesses")] mcp: Option<octoii_harness_core::McpStdio>,
) -> StructuredProc {
    let input = request.initial_input.take();
    let task = Task(tokio::task::spawn_local(async move {
        if pty::workspace_identity(&workspace.root).map_err(host_error)? != workspace.identity {
            return Err(GateError::StaleWorkspace.into());
        }
        match launch {
            Launch::Builtin(models) => {
                let session = tokio::time::timeout(SESSION_TIMEOUT, BuiltinSession::open(models))
                    .await
                    .map_err(host_error)??;
                Ok((Session::Builtin(session), BuiltinSession::caps()))
            }
            #[cfg(feature = "harnesses")]
            Launch::Acp => acp_stdio::open(&request, &workspace, admission, mcp)
                .await
                .map(|(session, caps)| (Session::Acp(session), caps)),
            #[cfg(feature = "harnesses")]
            Launch::Direct(account) => {
                let session = tokio::time::timeout(
                    SESSION_TIMEOUT,
                    DirectSession::open(account, &workspace.root, mcp),
                )
                .await
                .map_err(host_error)??;
                Ok((
                    Session::Direct(session),
                    DriverCaps {
                        structured_events: true,
                        ..DriverCaps::default()
                    },
                ))
            }
        }
    }));
    StructuredProc::Starting {
        task,
        admission,
        input,
    }
}
