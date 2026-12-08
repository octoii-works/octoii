use std::{future::Future, path::PathBuf, pin::Pin};

use serde::{Deserialize, Serialize};

use super::{
    Capability, FinishedRun, GateError, ProcBudget, ProcId, ProcInstance, ProcToken,
    ScreenSnapshot, SessionId, SpawnRequest, TerminalAttachmentId, TerminalRole, WorkspaceId,
};

pub type ProcFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

mod context;
mod profiles;
pub use context::{ContextBuilder, ProjectContext};
pub use profiles::{AgentProfile, AgentProfileError, StopMode, SubmitMode};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum DriverKind {
    Pty { agent: Option<String> },
    Acp { extension_id: String },
    Direct { provider: DirectProvider },
    Builtin,
    RemoteCommand,
    RemoteTerminal,
}

impl Default for DriverKind {
    fn default() -> Self {
        Self::Pty { agent: None }
    }
}

impl DriverKind {
    pub fn has_entries(&self) -> bool {
        matches!(self, Self::Acp { .. } | Self::Direct { .. } | Self::Builtin)
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::RemoteCommand | Self::RemoteTerminal)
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
    pub fn assemble(&self, budget: &ProcBudget) -> Option<String> {
        match self {
            Self::Disabled => None,
            Self::Custom(text) => Some(text.clone()),
            Self::Default if budget.max_depth > 0 && budget.max_concurrent_children > 0
                && budget.max_total_spawns > 0 => Some("Use octoii proc spawn for delegation within your Proc budget. Run octoii --skill for the host tools and scope.".into()),
            Self::Default => Some("Complete the assigned task within your Proc budget. Run octoii --skill for the host tools and scope.".into()),
        }
    }
}

#[derive(Clone)]
pub struct AgentInjection {
    pub token: ProcToken,
    pub uds_path: PathBuf,
    pub mcp_endpoint: Option<PathBuf>,
    pub skill_prompt: Option<String>,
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

#[derive(Clone, Debug, thiserror::Error)]
pub enum DriverError {
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error("driver operation is unsupported: {0}")]
    Unsupported(&'static str),
    #[error("driver operation failed: {0}")]
    Failed(String),
}

/// Launch adapters consume an already admitted request. The manager owns authority
/// checks, durable reservations and recovery decisions.
pub trait ProcDriver {
    type Launch;
    type Handle;
    type Error;

    fn spawn(
        self,
        launch: Self::Launch,
    ) -> impl std::future::Future<Output = Result<Self::Handle, Self::Error>>;
}

pub trait TerminalSurface {
    type Attachment;
    type Error;

    fn attach(
        &self,
        attachment_id: TerminalAttachmentId,
        role: TerminalRole,
    ) -> impl std::future::Future<Output = Result<Self::Attachment, Self::Error>>;
    fn detach(
        &self,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>>;
    fn read_screen(&self, history_lines: usize) -> ScreenSnapshot;
}

pub trait StructuredSurface {
    type Turn;

    fn run(&mut self, turn: Self::Turn) -> ProcFuture<'_, FinishedRun>;

    fn is_closed(&self) -> bool {
        false
    }
}
