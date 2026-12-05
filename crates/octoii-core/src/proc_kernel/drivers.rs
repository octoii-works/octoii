use std::{collections::BTreeSet, path::PathBuf, pin::Pin, rc::Rc};

use futures_util::Stream;
use serde::{Deserialize, Serialize};

use super::{
    CallerPrincipal, Capability, DeliveryMode, GateError, LocalProcState, ProcFuture, ProcId,
    ProcInstance, ProcRecord, ProcState, ProcToken, PtySize, ScreenSnapshot, SendReceipt,
    SessionId, SpawnRequest, SyscallHandler, TerminalAttachment, TerminalFrame, TerminalKey,
    ViewerId, ViewerRole, WorkspaceId,
};

mod context;
mod profiles;
pub use context::{ContextBuilder, ProjectContext};
pub use profiles::{AgentProfile, AgentProfileError, StopMode, SubmitMode};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DriverKind {
    Pty { agent: Option<String> },
    Acp { extension_id: String },
    Direct { provider: DirectProvider },
    Builtin,
    RemoteCommand,
}

impl Default for DriverKind {
    fn default() -> Self {
        Self::Pty { agent: None }
    }
}

impl DriverKind {
    pub fn has_transcript(&self) -> bool {
        matches!(self, Self::Acp { .. } | Self::Direct { .. } | Self::Builtin)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DirectProvider {
    Codex,
    Claude,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DriverCaps {
    pub terminal_io: bool,
    pub structured_events: bool,
    pub structured_approvals: bool,
    pub steer_in_flight: bool,
    pub native_resume: bool,
    pub native_rewind: bool,
    pub survives_daemon_restart: bool,
    pub blocks_native_subagents: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DriverRequirements {
    pub blocks_native_subagents: bool,
    pub precise_native_subagent_budget: bool,
    pub filesystem_isolation: bool,
    pub network_isolation: bool,
}

/// Capability evidence for a particular account, driver and launch configuration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DriverAdmission {
    pub caps: DriverCaps,
    pub filesystem_isolated: bool,
    pub network_isolated: bool,
    pub account_authorized: bool,
}

impl DriverAdmission {
    pub fn remote_command() -> Self {
        Self {
            account_authorized: true,
            ..Self::default()
        }
    }

    pub fn native_pty() -> Self {
        Self {
            caps: DriverCaps {
                terminal_io: true,
                survives_daemon_restart: true,
                ..DriverCaps::default()
            },
            account_authorized: true,
            ..Self::default()
        }
    }

    pub fn verify(self, requirements: DriverRequirements) -> Result<(), GateError> {
        if !self.account_authorized {
            return Err(GateError::AccountUnauthorized);
        }
        if (requirements.blocks_native_subagents || requirements.precise_native_subagent_budget)
            && !self.caps.blocks_native_subagents
        {
            return Err(GateError::NativeSubagentsUnverified);
        }
        if (requirements.filesystem_isolation && !self.filesystem_isolated)
            || (requirements.network_isolation && !self.network_isolated)
        {
            return Err(GateError::IsolationUnavailable);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum SkillPrompt {
    #[default]
    Default,
    Disabled,
    Custom(String),
}

impl SkillPrompt {
    pub fn assemble(&self, depth: u8) -> Option<String> {
        match self {
            Self::Disabled => None,
            Self::Custom(text) => Some(text.clone()),
            Self::Default if depth == 0 => Some("Use octoii proc spawn for delegation. Run octoii --skill for the host tools and scope.".into()),
            Self::Default => Some("You are a derived process. Complete the assigned task without creating other executors. Run octoii --skill for the host tools and scope.".into()),
        }
    }
}

#[derive(Clone)]
pub struct AgentInjection {
    pub token: ProcToken,
    pub uds_path: PathBuf,
    pub mcp_endpoint: Option<PathBuf>,
    pub skill_prompt: Option<String>,
    pub direct_syscall: Option<Rc<dyn SyscallHandler>>,
}

pub struct ProcSpawnSpec {
    pub instance: ProcInstance,
    pub session_id: SessionId,
    pub workspace_id: WorkspaceId,
    pub checkout_generation: u64,
    pub spawned_by: Option<ProcId>,
    pub request: SpawnRequest,
    pub injection: Option<AgentInjection>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KillReason {
    UserRequested,
    CascadeFromSpawner,
    Timeout,
    HostShutdown,
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum DriverError {
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error("driver operation is unsupported: {0}")]
    Unsupported(&'static str),
    #[error("driver operation failed: {0}")]
    Failed(String),
}

pub trait ProcDriver {
    fn id(&self) -> &str;
    fn kind(&self) -> DriverKind;
    fn declared_caps(&self) -> DriverCaps;
    fn spawn(
        &self,
        spec: ProcSpawnSpec,
    ) -> ProcFuture<'_, Result<Box<dyn ProcHandle>, DriverError>>;
    fn reclaim<'a>(
        &'a self,
        record: &'a ProcRecord,
        local: Option<&'a LocalProcState>,
    ) -> ProcFuture<'a, Result<ReclaimOutcome, DriverError>>;
}

pub enum ReclaimOutcome {
    Reattached(Box<dyn ProcHandle>),
    AlreadyExited {
        code: Option<i32>,
        final_snapshot: Option<String>,
    },
    Unknown {
        reason: String,
    },
    Lost {
        reason: String,
    },
}

pub type ProcEventStream = Pin<Box<dyn Stream<Item = ProcEvent>>>;
pub type TerminalFrameStream = Pin<Box<dyn Stream<Item = TerminalFrame>>>;

pub trait ProcHandle {
    fn caps(&self) -> &DriverCaps;
    fn send(
        &self,
        caller: CallerPrincipal,
        text: String,
        mode: DeliveryMode,
    ) -> ProcFuture<'_, Result<SendReceipt, DriverError>>;
    fn interrupt(&self, caller: CallerPrincipal) -> ProcFuture<'_, Result<(), DriverError>>;
    fn kill(
        &self,
        caller: CallerPrincipal,
        reason: KillReason,
    ) -> ProcFuture<'_, Result<(), DriverError>>;
    fn events(&self) -> ProcEventStream;

    fn as_terminal(&self) -> Option<&dyn TerminalSurface> {
        None
    }
    fn as_structured(&self) -> Option<&dyn StructuredSurface> {
        None
    }
}

pub trait TerminalSurface {
    fn attach(
        &self,
        viewer: ViewerId,
        role: ViewerRole,
    ) -> ProcFuture<'_, Result<(TerminalAttachment, TerminalFrameStream), DriverError>>;
    fn detach(
        &self,
        viewer: ViewerId,
        attachment_gen: u64,
    ) -> ProcFuture<'_, Result<(), DriverError>>;
    fn set_owner(
        &self,
        viewer: ViewerId,
        attachment_gen: u64,
    ) -> ProcFuture<'_, Result<u64, DriverError>>;
    fn resize(
        &self,
        viewer: ViewerId,
        attachment_gen: u64,
        owner_epoch: u64,
        size: PtySize,
    ) -> ProcFuture<'_, Result<(), DriverError>>;
    fn send_keys<'a>(
        &'a self,
        viewer: ViewerId,
        attachment_gen: u64,
        owner_epoch: u64,
        keys: &'a [TerminalKey],
    ) -> ProcFuture<'a, Result<SendReceipt, DriverError>>;
    fn read_screen(
        &self,
        history_lines: usize,
    ) -> ProcFuture<'_, Result<ScreenSnapshot, DriverError>>;
}

pub trait StructuredSurface {
    fn resolve_interaction(
        &self,
        resolution: InteractionResolution,
    ) -> ProcFuture<'_, Result<(), DriverError>>;
    fn configure(&self, patch: DriverConfigPatch) -> ProcFuture<'_, Result<(), DriverError>>;
    fn rewind(&self, _: u64) -> ProcFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Err(DriverError::Unsupported("rewind")) })
    }
}

#[derive(Clone, Debug)]
pub enum InteractionResolution {
    Approve { id: String },
    Reject { id: String },
    Answer { id: String, text: String },
}

#[derive(Clone, Debug, Default)]
pub struct DriverConfigPatch {
    pub model: Option<String>,
    pub work_mode: Option<super::WorkMode>,
    pub capabilities: BTreeSet<Capability>,
}

#[derive(Clone, Debug)]
pub enum ProcEvent {
    StateChanged(ProcState),
    LiveDelta(super::LiveDelta),
    TranscriptCommitted {
        position: super::TranscriptPosition,
        item: super::TranscriptItem,
    },
    Exited {
        code: Option<i32>,
        final_snapshot: Option<String>,
    },
}
