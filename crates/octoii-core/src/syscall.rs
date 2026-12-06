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
    GateError, NoticeKind, ProcEntry, SkillPrompt,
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

impl HostId {
    pub fn from_verifying_key(key: &ed25519_dalek::VerifyingKey) -> Self {
        Self::from_verification_bytes(key.to_bytes())
    }

    pub const fn from_verification_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn matches_verifying_key(self, key: &ed25519_dalek::VerifyingKey) -> bool {
        self == Self::from_verifying_key(key)
    }

    pub fn verifying_key(
        self,
    ) -> Result<ed25519_dalek::VerifyingKey, ed25519_dalek::SignatureError> {
        ed25519_dalek::VerifyingKey::from_bytes(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct SessionAddr {
    pub host: HostId,
    pub session: SessionId,
}

impl SessionAddr {
    pub const fn new(host: HostId, session: SessionId) -> Self {
        Self { host, session }
    }
}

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

    pub fn is_settled(&self) -> bool {
        !matches!(self, Self::Starting | Self::Running)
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
#[serde(default, deny_unknown_fields)]
pub struct ProcBudget {
    pub max_concurrent_children: u16,
    /// Remaining delegation levels below this process.
    pub max_depth: u8,
    /// Lifetime number of admitted descendants in this subtree.
    pub max_total_spawns: u32,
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
            idle_ttl_secs: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

/// This identity stays in the execution host's private index.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalProcState {
    pub instance: ProcInstance,
    pub pid: u32,
    pub start_time: u64,
    pub holder_gen: u64,
    pub holder_socket_path: PathBuf,
    pub terminal_id: u64,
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtyRead {
    pub screen: ScreenSnapshot,
    pub metadata: TerminalMetadata,
    pub fragments: Vec<TerminalLine>,
    pub scrollback_gap: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalLine {
    pub seq: u64,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PipeRead {
    pub stdout: PipeChunk,
    pub stderr: PipeChunk,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PipeChunk {
    pub offset: u64,
    pub next_offset: u64,
    pub eof: bool,
    pub gap: bool,
    pub bytes: Vec<u8>,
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
pub struct EntryPage {
    pub entries: Vec<(u64, ProcEntry)>,
    pub next_after: Option<u64>,
    pub cold_gap: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EntryMatch {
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalProgramState {
    Working,
    Blocked,
    Idle,
    Done,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalProgramStatus {
    pub state: TerminalProgramState,
    pub summary: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalProgressState {
    Clear,
    Normal,
    Error,
    Indeterminate,
    Paused,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalProgress {
    pub state: TerminalProgressState,
    pub percent: Option<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalShellBoundary {
    PromptStart,
    CommandStart,
    CommandExecuted,
    CommandFinished { exit_code: Option<i32> },
}

/// Untrusted parsed display hints. These do not grant authority or advance the byte stream.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalMetadata {
    pub status: Option<TerminalProgramStatus>,
    pub cwd: Option<String>,
    pub progress: Option<TerminalProgress>,
}

/// An exact Proc instance's display state, independent of any PTY viewer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalActivity {
    pub target: ProcInstance,
    pub session: SessionId,
    pub metadata: TerminalMetadata,
    pub boundary: Option<TerminalShellBoundary>,
}

/// A transient notification from an untrusted program. It carries no actions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalNotice {
    pub target: ProcInstance,
    pub session: SessionId,
    pub title: Option<String>,
    pub body: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalActivityFrame {
    Snapshot(Vec<TerminalActivity>),
    Updated(TerminalActivity),
    Removed(ProcInstance),
    Notification(TerminalNotice),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalFrame {
    Data { stream_offset: u64, bytes: Vec<u8> },
    ResyncRequired,
    Metadata(TerminalMetadata),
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteSpawnRequest {
    pub session: SessionId,
    pub executor: ProcHost,
    pub checkout: PathBuf,
    pub name: Option<String>,
    pub command: Vec<String>,
    pub initial_pty_size: Option<PtySize>,
    pub isolation: ProcIsolation,
    pub sync_dirty: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorktreeDiff {
    pub base: String,
    pub patch: String,
}

/// Local callers share these authenticated operation envelopes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Syscall {
    Preferences,
    SetPreferences(crate::Preferences),
    ScriptEdit {
        path: String,
        contents: Option<String>,
    },
    ApprovedConfig,
    ApproveConfig {
        digest: [u8; 32],
    },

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
        target: ProcTarget,
        text: String,
        artifacts: Vec<String>,
        fresh: bool,
        wait: bool,
    },
    Interrupt {
        target: ProcRef,
    },
    Wait {
        targets: Vec<ProcRef>,
        mode: WaitMode,
        timeout_ms: Option<u64>,
    },
    Read {
        target: ProcRef,
        since: Option<u64>,
        history_lines: usize,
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
    Stop {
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
    Schedule {
        request: crate::schedule::ScheduleRequest,
    },
    SearchEntries {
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
    ReviewApproval {
        ticket: String,
    },
    DecideApproval {
        ticket: String,
        approved: bool,
        review_digest: [u8; 32],
    },
    RequestApproval {
        target: ProcRef,
        approver: HostId,
        text: String,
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
    SpawnRemote(RemoteSpawnRequest),
    ReadWorktreeDiff {
        target: ProcRef,
    },
    WorkspaceRelocate {
        workspace: WorkspaceId,
        destination: PathBuf,
    },
    /// Request a mode from the live driver of one exact Proc instance.
    ConfigureExact {
        target: ProcInstance,
        work_mode: WorkMode,
        access_mode: AccessMode,
    },
    HostStatus,
    ReadArtifact {
        session: Option<SessionId>,
        host: Option<ProcHost>,
        digest: [u8; 32],
    },
    Peer {
        request: super::peer::PeerRequest,
    },
    Memory {
        request: super::memory::MemoryRequest,
    },
    Browser {
        request: super::browser::BrowserRequest,
    },
    Settings {
        request: super::settings::SettingsRequest,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostStatus {
    pub working: u32,
    pub peers: Vec<crate::HostProfile>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SyscallReply {
    Schedule(crate::schedule::ScheduleReply),
    Preferences(crate::Preferences),
    ApprovedConfig(Option<Vec<u8>>),

    HostStatus(HostStatus),
    ArtifactData(Vec<u8>),
    WorktreeDiff(WorktreeDiff),
    Workspace(WorkspaceRegistration),
    Spawned(ProcRecord),
    Processes(Vec<ProcRecord>),
    Process(ProcRecord),
    Sent(SendReceipt),
    Terminal(PtyRead),
    Pipe(PipeRead),
    Attached(TerminalAttachment),
    OwnerEpoch(u64),
    Stopped(Vec<ProcInstance>),
    Sessions(Vec<SessionRecord>),
    Session(SessionRecord),
    Profiles(Vec<AgentSummary>),
    Ack,
    Entries(EntryPage),
    EntryMatches(Vec<EntryMatch>),
    ToolValue { json: String },
    Approval(super::ApprovalTicket),
    ApprovalReview(super::ApprovalRequest),
    ScriptApprovalReview(super::ApprovalRequest),
    PtySnapshotPublished(PtySnapshotReceipt),
    PtySnapshots(PtySnapshotPage),
    Waited(ProcWait),
    Peer(super::peer::PeerReply),
    Memory(super::memory::MemoryReply),
    Browser(super::browser::BrowserReply),
    Settings(Box<super::settings::SettingsReply>),
}

pub type ProcFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub trait SyscallHandler {
    fn call(
        &self,
        principal: CallerPrincipal,
        syscall: Syscall,
    ) -> ProcFuture<'_, Result<SyscallReply, GateError>>;
}
