//! Proc identities, lifecycle state, and kernel admission data.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    AgentProfile, Capability, DispatchId, DriverKind, DriverRequirements, GateError, HostId,
    NoticeKind, ProcId, PtySize, SessionId, SkillPrompt,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcRef {
    pub host: Option<ProcHost>,
    pub handle: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ProcHost {
    Id(HostId),
    Name(String),
}

impl std::str::FromStr for ProcHost {
    type Err = GateError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if let Ok(id) = value.parse() {
            Ok(Self::Id(id))
        } else if (1..=63).contains(&value.len())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            Ok(Self::Name(value.into()))
        } else {
            Err(GateError::UnknownHost)
        }
    }
}

impl ProcRef {
    pub fn local(handle: impl Into<String>) -> Self {
        Self {
            host: None,
            handle: handle.into(),
        }
    }
}

impl std::str::FromStr for ProcRef {
    type Err = GateError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (host, handle) = match value.split_once('/') {
            Some((host, handle)) => (Some(host.parse()?), handle),
            None => (None, value),
        };
        if handle.is_empty() || handle.contains('/') {
            return Err(GateError::InvalidProcRef);
        }
        Ok(Self {
            host,
            handle: handle.into(),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcInstance {
    pub proc_id: ProcId,
    pub instance_gen: u64,
}

/// An address resolved on admission, or a generation already pinned by the caller.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ProcTarget {
    Ref(ProcRef),
    Exact(ProcInstance),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum WaitMode {
    Any,
    #[default]
    All,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcWait {
    pub processes: Vec<ProcRecord>,
    pub turn: Option<TurnCompletion>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TurnCompletion {
    pub dispatch: DispatchId,
    pub outcome: NoticeKind,
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum AccessMode {
    ReadOnly,
    #[default]
    Ask,
    Auto,
    Full,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum WorkMode {
    #[default]
    Execute,
    Plan,
}

impl WorkMode {
    pub fn validate_builtin_access(self, access: AccessMode) -> Result<(), GateError> {
        if self == Self::Plan && access != AccessMode::ReadOnly {
            return Err(GateError::InvalidRequest(
                "Builtin Plan requires read-only access".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum AccountSource {
    #[default]
    Default,
    Isolated(String),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum ProcKind {
    Agent,
    #[default]
    Command,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum BlockReason {
    Approval {
        approval_id: String,
    },
    Question {
        request_id: String,
    },
    Secret {
        request_id: String,
    },
    Terminal,
    Quota {
        window: String,
        resets_at_ms: Option<u64>,
    },
    Budget {
        rule: String,
    },
    NeedsHandoff {
        reason: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ProcState {
    Starting,
    Running,
    Blocked {
        reason: BlockReason,
        summary: String,
    },
    NeedsHandoff {
        reason: String,
    },
    Idle,
    Exited {
        code: Option<i32>,
    },
    Failed {
        reason: String,
    },
    Lost,
    Unknown,
    Waiting {
        /// Live children from this turn. An empty set waits for any new mailbox envelope.
        pending_children: BTreeSet<ProcId>,
    },
}

impl ProcState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Exited { .. } | Self::Failed { .. } | Self::Lost)
    }

    pub fn accepts_input(&self) -> bool {
        matches!(self, Self::Running | Self::Blocked { .. } | Self::Idle)
    }

    pub(crate) fn requires_verified_admission(&self) -> bool {
        self.accepts_input() || matches!(self, Self::Waiting { .. })
    }

    pub fn blocked_ticket(&self) -> Option<&str> {
        match self {
            Self::Blocked {
                reason:
                    BlockReason::Approval { approval_id: id }
                    | BlockReason::Question { request_id: id }
                    | BlockReason::Secret { request_id: id },
                ..
            } => Some(id),
            _ => None,
        }
    }

    /// The current turn or command has settled, including a parked turn.
    pub fn is_settled(&self) -> bool {
        !matches!(self, Self::Starting | Self::Running)
    }
}

/// The workdir root and generation were verified by the local host before registration.

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProcBudget {
    pub max_concurrent_children: u16,
    /// Remaining delegation levels below this process.
    pub max_depth: u8,
    /// Lifetime number of admitted descendants in this subtree.
    pub max_total_spawns: u32,
    /// Lifetime structured turns charged to this Proc and its descendants.
    pub max_turns: u32,
    /// Optional lifetime cost ceiling in millionths of a US dollar.
    pub max_cost_micros: Option<u64>,
    pub idle_ttl_secs: Option<u64>,
}

impl ProcBudget {
    pub const DEPTH_LIMIT: u8 = 3;
}

impl Default for ProcBudget {
    fn default() -> Self {
        Self {
            max_concurrent_children: 4,
            max_depth: 1,
            max_total_spawns: 24,
            max_turns: 64,
            max_cost_micros: None,
            idle_ttl_secs: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ProcIsolation {
    #[default]
    Shared,
    Worktree {
        base_ref: Option<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcRecord {
    pub id: ProcId,
    pub instance_gen: u64,
    pub display_ref: String,
    pub name: Option<String>,
    pub session_id: SessionId,
    pub kind: ProcKind,
    pub spawned_by: Option<ProcId>,
    pub depth: u8,
    pub budget: ProcBudget,
    pub isolation: ProcIsolation,
    pub host: HostId,
    pub driver: DriverKind,
    pub provider_binding: Option<ProviderBinding>,
    pub account_source: AccountSource,
    pub access_mode: AccessMode,
    pub work_mode: WorkMode,
    pub state: ProcState,
    pub cwd_hint: String,
    pub created_ms: u64,
    pub exited_ms: Option<u64>,
}

/// Durable provider-session evidence. The native handle carries no authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderBinding {
    pub driver: DriverKind,
    pub native_session_id: Option<String>,
    pub last_clean_seq: u64,
    pub tainted: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ContextMode {
    #[default]
    Fresh,
    Resume {
        from: ProcRef,
    },
    Fork {
        from: ProcRef,
        at_seq: Option<u64>,
    },
    Handoff {
        from: ProcRef,
        include_artifacts: bool,
    },
}

impl ProcRecord {
    pub fn instance(&self) -> ProcInstance {
        ProcInstance {
            proc_id: self.id,
            instance_gen: self.instance_gen,
        }
    }

    pub fn depth(&self) -> u8 {
        self.depth
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnRequest {
    pub program: String,
    pub profile: Option<String>,
    pub inherit_access: bool,
    /// Resolved by the resident from the chosen role before driver admission.
    #[serde(skip)]
    pub resolved_role: Option<Box<AgentProfile>>,
    pub args: Vec<String>,
    pub kind: ProcKind,
    pub name: Option<String>,
    pub budget: Option<ProcBudget>,
    pub isolation: ProcIsolation,
    pub driver: DriverKind,
    pub context: ContextMode,
    pub account_source: AccountSource,
    pub access_mode: AccessMode,
    pub work_mode: WorkMode,
    pub requirements: DriverRequirements,
    pub initial_input: Option<String>,
    pub initial_pty_size: Option<PtySize>,
    pub skill_prompt: SkillPrompt,
    pub env_overrides: BTreeMap<String, String>,
    pub granted_caps: BTreeSet<Capability>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Cascade {
    #[default]
    No,
    All,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum InputCancellation {
    ControlChanged,
    OwnerChanged,
    Explicit,
    SecretInput,
    ProcessExited,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SendReceipt {
    Written,
    Cancelled(InputCancellation),
    PendingTimeout,
    /// The structured driver queued the input. Provider acceptance is separate.
    Queued,
}
