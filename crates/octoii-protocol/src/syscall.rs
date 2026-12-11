//! Authenticated Agent-OS operations and their typed replies.

use std::path::PathBuf;

use octoii_core::{
    AccessMode, AgentProfile, Cascade, DispatchId, DriverKind, HostId, MessageRole, PipeRead,
    ProcEntry, ProcHost, ProcId, ProcInstance, ProcIsolation, ProcRecord, ProcRef, ProcTarget,
    ProcWait, PtyRead, PtySize, PtySnapshotPage, PtySnapshotReceipt, SendReceipt, SessionId,
    SessionRecord, SpawnRequest, TerminalAttachment, TerminalAttachmentId, TerminalKey, WaitMode,
    WorkspaceId, WorkspaceRegistration,
};
use serde::{Deserialize, Serialize};

use crate::{
    attachments::ComposerAttachment,
    config_rpc::{ConfigRequest, ConfigSnapshot},
    interaction::InteractionReply,
    settings::{ModelInfo, ModelSelection},
    synced_home::{SyncedHomeReply, SyncedHomeRequest},
    terminal::TerminalHistory,
};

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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EntryPage {
    pub entries: Vec<(u64, ProcEntry)>,
    pub next_after: Option<u64>,
    pub cold_gap: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSearch {
    pub query: String,
    pub session_id: Option<SessionId>,
    pub workspace_id: Option<WorkspaceId>,
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionSearchReply {
    pub matches: Vec<SessionSearchMatch>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionSearchMatch {
    pub session_id: SessionId,
    pub proc_id: ProcId,
    pub seq: u64,
    pub role: MessageRole,
    pub timestamp_ms: Option<u64>,
    pub snippet: String,
}

/// Local callers share these authenticated operation envelopes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Syscall {
    Preferences,
    SetPreferences(octoii_core::Preferences),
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
    SendAttachments {
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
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
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
    },
    SetOwner {
        target: ProcInstance,
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
    },
    Keys {
        target: ProcInstance,
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
        owner_epoch: u64,
        keys: Vec<TerminalKey>,
    },
    Resize {
        target: ProcInstance,
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
        owner_epoch: u64,
        size: PtySize,
    },
    TerminalHistory {
        session: SessionId,
        target: ProcInstance,
        before_line: u64,
        limit: u16,
    },
    CancelTurn {
        target: ProcInstance,
        dispatch: DispatchId,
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
        request: octoii_core::schedule::ScheduleRequest,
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
        access_mode: AccessMode,
    },
    InspectModel {
        target: ProcInstance,
    },
    SelectModel {
        target: ProcInstance,
        selection: ModelSelection,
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
    Settings {
        request: super::settings::SettingsRequest,
    },
    Config(ConfigRequest),
    Tool(crate::tools::ToolRequest),
    MailboxSend(crate::orchestration::ProcSendRequest),
    MailboxRead(crate::orchestration::ProcReadRequest),
    OrchestrationSpawn {
        session: SessionId,
        request: Box<crate::orchestration::ProcSpawnRequest>,
    },
    OrchestrationStop(crate::orchestration::ProcStopRequest),
    SessionSearch(SessionSearch),
    WorkspaceList,
    SyncedHome(SyncedHomeRequest),
    RespondInteraction {
        request_id: String,
        response: InteractionReply,
    },
    /// Freeze the target local process group (`SIGSTOP`).
    ProcPause {
        target: ProcInstance,
    },
    /// Resume a frozen local process group (`SIGCONT`).
    ProcResume {
        target: ProcInstance,
    },
    /// Arbitrate PTY `Size Owner` decoupled from writable input.
    ProcClaimSize {
        target: ProcInstance,
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
        mode: octoii_core::ring0::SizeClaimMode,
        size: PtySize,
    },
    /// Release PTY `Size Owner` (or queued wait entry) and promote next eligible client.
    ProcReleaseSize {
        target: ProcInstance,
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
    },
    /// Bounded safe file read confined to a Session's `FsScope` (max 64 KiB / 500 lines).
    SessionFsRead {
        session: SessionId,
        path: PathBuf,
        start_line: u32,
        max_lines: u16,
    },
    /// Live Ring 0 host resource & pressure metrics.
    NodeMetrics,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostStatus {
    pub working: u32,
    pub peers: Vec<octoii_core::HostProfile>,
}

/// Bounded line slice returned by `Syscall::SessionFsRead` (e.g. `OSC 8` hover preview).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileSlice {
    pub path: PathBuf,
    pub content: String,
    pub start_line: u32,
    pub total_lines: u32,
    pub truncated: bool,
}

/// Live Ring 0 host health & pressure sample returned by `Syscall::NodeMetrics`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NodeMetrics {
    pub uptime_ms: u64,
    pub active_local_procs: u32,
    pub disk_available_percent: Option<u8>,
    pub disk_pressure: octoii_core::ring0::HostPressureLevel,
    pub memory_pressure: octoii_core::ring0::HostPressureLevel,
    pub cpu_io_pressure: octoii_core::ring0::HostPressureLevel,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SyscallReply {
    Schedule(octoii_core::schedule::ScheduleReply),
    Preferences(octoii_core::Preferences),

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
    TerminalHistory(TerminalHistory),
    Model(Option<Box<ModelInfo>>),
    OwnerEpoch(u64),
    Stopped(Vec<ProcInstance>),
    Sessions(Vec<SessionRecord>),
    Session(SessionRecord),
    Profiles(Vec<AgentSummary>),
    Ack,
    Entries(EntryPage),
    ToolValue { json: String },
    Approval(super::approval::ApprovalTicket),
    ApprovalReview(super::approval::ApprovalRequest),
    PtySnapshotPublished(PtySnapshotReceipt),
    PtySnapshots(PtySnapshotPage),
    Waited(ProcWait),
    Peer(super::peer::PeerReply),
    Settings(Box<super::settings::SettingsReply>),
    Config(Box<ConfigSnapshot>),
    Tool(crate::tools::ToolResponse),
    MailboxSent(crate::orchestration::ProcSendReply),
    MailboxRead(Box<crate::orchestration::ProcReadReply>),
    OrchestrationSpawned(crate::orchestration::ProcSpawnReply),
    OrchestrationStopped(crate::orchestration::ProcStopReply),
    SessionSearch(SessionSearchReply),
    Workspaces(Vec<WorkspaceRegistration>),
    SyncedHome(SyncedHomeReply),
    SizeOwner(octoii_core::ring0::SizeOwnerSnapshot),
    FileSlice(FileSlice),
    NodeMetrics(NodeMetrics),
}
