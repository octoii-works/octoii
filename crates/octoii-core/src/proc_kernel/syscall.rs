use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    future::Future,
    path::PathBuf,
    pin::Pin,
};

use serde::{Deserialize, Serialize};

use super::{
    AgentProfile, CallerPrincipal, Capability, DispatchId, DriverKind, DriverRequirements,
    GateError, SkillPrompt, TranscriptItem,
};

macro_rules! id_type {
    ($name:ident, $n:literal) => {
        #[derive(
            Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
        )]
        pub struct $name(pub [u8; $n]);

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                for byte in &self.0 {
                    write!(formatter, "{byte:02x}")?;
                }
                Ok(())
            }
        }

        impl std::str::FromStr for $name {
            type Err = hex::FromHexError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let mut id = [0; $n];
                hex::decode_to_slice(value, &mut id)?;
                Ok(Self(id))
            }
        }
    };
}

id_type!(WorkspaceId, 16);
id_type!(SessionId, 16);
id_type!(ProcId, 16);
id_type!(HostId, 32);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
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
pub struct ProcInstance {
    pub proc_id: ProcId,
    pub instance_gen: u64,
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
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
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
}

impl ProcState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Exited { .. } | Self::Failed { .. } | Self::Lost)
    }

    pub fn accepts_input(&self) -> bool {
        matches!(self, Self::Running | Self::Blocked { .. } | Self::Idle)
    }
}

/// The workdir root and generation were verified by the local host before registration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceRegistration {
    pub id: WorkspaceId,
    pub root: PathBuf,
    pub generation: u64,
    pub identity: WorkspaceIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: SessionId,
    pub workspace: WorkspaceId,
    pub title: String,
    pub created_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcRecord {
    pub id: ProcId,
    pub instance_gen: u64,
    pub display_ref: String,
    pub alias: Option<String>,
    pub session_id: SessionId,
    pub kind: ProcKind,
    pub spawned_by: Option<ProcId>,
    pub host: HostId,
    pub driver: DriverKind,
    pub account_source: AccountSource,
    pub access_mode: AccessMode,
    pub work_mode: WorkMode,
    pub state: ProcState,
    pub cwd_hint: String,
    pub created_ms: u64,
    pub exited_ms: Option<u64>,
}

impl ProcRecord {
    pub fn instance(&self) -> ProcInstance {
        ProcInstance {
            proc_id: self.id,
            instance_gen: self.instance_gen,
        }
    }

    pub fn depth(&self) -> u8 {
        u8::from(self.spawned_by.is_some())
    }
}

/// This identity stays in the execution host's private index.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalProcState {
    pub instance: ProcInstance,
    pub pid: u32,
    pub start_time: u64,
    pub holder_gen: u64,
    pub holder_socket_path: PathBuf,
    pub terminal_id: u64,
    pub provider_session_id: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpawnRequest {
    pub program: String,
    pub args: Vec<String>,
    pub kind: ProcKind,
    pub alias: Option<String>,
    pub driver: DriverKind,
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
pub enum DeliveryMode {
    #[default]
    Queue,
    Steer,
    Immediate,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Cascade {
    #[default]
    No,
    Agents,
    All,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScheduleRequest {
    Wake {
        target: ProcInstance,
        at_ms: u64,
    },
    Independent {
        session: SessionId,
        spec: Box<SpawnRequest>,
        at_ms: u64,
    },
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

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct ViewerId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ViewerRole {
    Observer,
    Controller,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

impl Default for PtySize {
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

impl PtySize {
    pub fn is_valid(self) -> bool {
        (1..=1000).contains(&self.cols)
            && (1..=1000).contains(&self.rows)
            && usize::from(self.cols) * usize::from(self.rows) <= 262_144
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalKey {
    Bytes(Vec<u8>),
    Enter,
    Escape,
    Backspace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum IncompleteReason {
    AltScreen,
    ReplayGap,
    ScreenGap,
    Busy,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScreenSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub alt_screen: bool,
    pub raw_offset: u64,
    pub visible_text: String,
    pub history_tail: Option<String>,
    pub incomplete_reason: Option<IncompleteReason>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PtySnapshotTrigger {
    Blocked,
    Done,
    Error,
    Exit,
    Manual,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtySnapshot {
    pub target: ProcInstance,
    pub trigger: PtySnapshotTrigger,
    pub visible_text: String,
}

impl PtySnapshot {
    pub const MAX_VISIBLE_BYTES: usize = 16 * 1024;

    pub fn valid_text(text: &str) -> bool {
        text.len() <= Self::MAX_VISIBLE_BYTES
            && !text.trim().is_empty()
            && !text.chars().any(|ch| ch.is_control() && ch != '\n')
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtySnapshotPage {
    pub snapshots: Vec<(u64, PtySnapshot)>,
    pub next_after: Option<u64>,
    pub cold_gap: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PtySnapshotReceipt {
    Published,
    Duplicate,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranscriptPage {
    pub items: Vec<(u64, TranscriptItem)>,
    pub next_after: Option<u64>,
    pub cold_gap: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranscriptMatch {
    pub session: SessionId,
    pub proc: ProcInstance,
    pub seq: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalAttachment {
    pub target: ProcInstance,
    pub viewer: ViewerId,
    pub attachment_gen: u64,
    pub owner_epoch: Option<u64>,
    pub size: PtySize,
    pub stream_offset: u64,
    pub ansi: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalFrame {
    Data { stream_offset: u64, bytes: Vec<u8> },
    ResyncRequired,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentSummary {
    pub name: String,
    pub description: Option<String>,
    pub driver: DriverKind,
}

impl From<&AgentProfile> for AgentSummary {
    fn from(profile: &AgentProfile) -> Self {
        Self {
            name: profile.name.clone(),
            description: profile.description.clone(),
            driver: profile.driver.clone(),
        }
    }
}

/// Local callers share these authenticated operation envelopes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Syscall {
    WorkspaceRegister {
        path: PathBuf,
        #[serde(default)]
        id: Option<WorkspaceId>,
    },
    Spawn {
        session: SessionId,
        spec: SpawnRequest,
    },
    List {
        session: Option<SessionId>,
    },
    Get {
        target: ProcRef,
    },
    Send {
        target: ProcRef,
        text: String,
        mode: DeliveryMode,
    },
    Interrupt {
        target: ProcRef,
    },
    Wait {
        target: ProcRef,
    },
    Read {
        target: ProcRef,
        history_lines: usize,
    },
    Attach {
        target: ProcRef,
        role: ViewerRole,
    },
    Detach {
        target: ProcInstance,
        viewer: ViewerId,
        attachment_gen: u64,
    },
    SetOwner {
        target: ProcInstance,
        viewer: ViewerId,
        attachment_gen: u64,
    },
    Keys {
        target: ProcInstance,
        viewer: ViewerId,
        attachment_gen: u64,
        owner_epoch: u64,
        keys: Vec<TerminalKey>,
    },
    Resize {
        target: ProcInstance,
        viewer: ViewerId,
        attachment_gen: u64,
        owner_epoch: u64,
        size: PtySize,
    },
    Kill {
        target: ProcRef,
        cascade: Cascade,
    },
    Agents,
    SessionList,
    SessionRead {
        session: SessionId,
    },
    SessionCreate {
        workspace: WorkspaceId,
        title: String,
    },
    SessionFork {
        session: SessionId,
        title: String,
        spec: SpawnRequest,
    },
    SessionHandoff {
        target: ProcRef,
        spec: SpawnRequest,
    },
    ScheduleCreate {
        schedule: ScheduleRequest,
    },
    Transcript {
        target: ProcRef,
        after: Option<u64>,
    },
    SearchTranscripts {
        query: String,
    },
    RewindBuiltin {
        target: ProcRef,
        checkpoint: u64,
    },
    /// Persist input in its source Session until it can be delivered to a local Proc.
    EnqueueInput {
        source: SessionId,
        target: ProcRef,
        id: DispatchId,
        text: String,
    },
    ExecuteProc {
        code: String,
    },
    RequestMobileApproval {
        target: ProcRef,
        approver: HostId,
        text: String,
    },
    FollowTranscript {
        target: ProcInstance,
        after: Option<u64>,
    },
    SpawnWithPtySnapshots {
        session: SessionId,
        spec: SpawnRequest,
    },
    PublishPtySnapshot {
        target: ProcInstance,
    },
    PtySnapshots {
        target: ProcInstance,
        after: Option<u64>,
    },
    SpawnRemote {
        session: SessionId,
        executor: ProcHost,
        checkout: PathBuf,
        command: Vec<String>,
    },
    RefreshRemote {
        target: ProcRef,
    },
    WorkspaceRelocate {
        workspace: WorkspaceId,
        destination: PathBuf,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SyscallReply {
    Workspace(WorkspaceRegistration),
    Spawned(ProcRecord),
    Processes(Vec<ProcRecord>),
    Process(ProcRecord),
    Sent(SendReceipt),
    Screen(ScreenSnapshot),
    Attached(TerminalAttachment),
    OwnerEpoch(u64),
    Stopped(Vec<ProcInstance>),
    Sessions(Vec<SessionRecord>),
    Session(SessionRecord),
    Profiles(Vec<AgentSummary>),
    Ack,
    Transcript(TranscriptPage),
    TranscriptMatches(Vec<TranscriptMatch>),
    ToolValue { json: String },
    MobileApproval(super::MobileApprovalTicket),
    PtySnapshotPublished(PtySnapshotReceipt),
    PtySnapshots(PtySnapshotPage),
}

pub type ProcFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub trait SyscallHandler {
    fn call(
        &self,
        principal: CallerPrincipal,
        syscall: Syscall,
    ) -> ProcFuture<'_, Result<SyscallReply, GateError>>;
}
