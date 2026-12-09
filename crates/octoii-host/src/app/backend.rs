//! The application transport contract and portable subscription types.

use std::{future::Future, pin::Pin, sync::Arc};

use futures_util::Stream;
use octoii_core::{
    AccessMode, ArtifactPointer, Cascade, DispatchId, Preferences, ProcInstance, ProcRecord,
    ProcRef, PtySize, SendReceipt, SessionId, SessionRecord, SpawnRequest, TerminalKey, WorkMode,
    WorkspaceId,
};
use octoii_protocol::{
    approval::ApprovalRequest,
    attachments::ComposerAttachment,
    config_rpc::{ConfigEvent, ConfigSnapshot},
    interaction::InteractionReply,
    orchestration::ProcReadReply,
    overview::OverviewEvent,
    rpc::{EntryFrame, SessionHealthView},
    settings::{ModelInfo, ModelSelection, SettingsReply, SettingsRequest},
    synced_home::{SyncedHomeReply, SyncedHomeRequest},
    syscall::{EntryPage, WorktreeDiff},
    terminal::TerminalHistory,
};
// Share the observation type used by the application backend contract.
pub use tokio::sync::watch;

use crate::{Result, terminal::TerminalSnapshot};

pub type HostFuture<T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'static>>;
pub type HostStream<T> = Pin<Box<dyn Stream<Item = Result<T>> + Send + 'static>>;
pub type OverviewFeed = HostStream<OverviewEvent>;
pub type EntryStream = HostStream<EntryFrame>;
pub type ConfigStream = HostStream<ConfigEvent>;
pub type SessionHealthStream = HostStream<SessionHealthView>;
pub type TerminalObserverHandle = HostStream<TerminalSnapshot>;
pub type TerminalControlHandle = Arc<dyn TerminalControl>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectivityState {
    Live,
    SyncedOffline,
    Degraded { retry_in_ms: Option<u64> },
}

impl Default for ConnectivityState {
    fn default() -> Self {
        Self::Degraded { retry_in_ms: None }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SendOutcome {
    Live(SendReceipt),
    QueuedOffline { dispatch_id: DispatchId },
}

/// A separate, explicitly acquired terminal input seat.
pub trait TerminalControl: Send + Sync {
    fn is_connected(&self) -> bool;
    fn send_keys(&self, keys: Vec<TerminalKey>) -> HostFuture<SendReceipt>;
    fn resize(&self, size: PtySize) -> HostFuture<()>;
}

/// Dropping a feed ends its subscription. Dropping an operation cancels the
/// wait for its result. Accepted effects can still settle on the resident.
pub trait AppBackend: Send + Sync + 'static {
    fn connectivity(&self) -> watch::Receiver<ConnectivityState>;

    fn observe_overview(&self) -> HostFuture<OverviewFeed>;
    fn create_session(&self, workspace: WorkspaceId, title: String) -> HostFuture<SessionRecord>;
    fn spawn_proc(&self, session: SessionId, spec: SpawnRequest) -> HostFuture<ProcRecord>;
    fn stop_proc(&self, target: ProcRef, cascade: Cascade) -> HostFuture<Vec<ProcInstance>>;

    fn observe_entries(&self, target: ProcInstance, after: Option<u64>) -> HostFuture<EntryStream>;
    /// Return up to `limit` entries strictly before the cursor, in ascending order.
    fn read_entries_before(
        &self,
        target: ProcInstance,
        before_seq: u64,
        limit: u16,
    ) -> HostFuture<EntryPage>;
    fn send_message(
        &self,
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> HostFuture<SendOutcome>;
    /// Pending Detached Inbox dispatches available to this transport.
    fn pending_inputs(&self, _target: ProcInstance) -> HostFuture<Vec<DispatchId>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn cancel_turn(&self, target: ProcInstance, dispatch: DispatchId) -> HostFuture<()>;
    fn fork_session(
        &self,
        session: SessionId,
        title: String,
        spec: SpawnRequest,
    ) -> HostFuture<SessionRecord>;
    fn configure_proc(
        &self,
        target: ProcInstance,
        work: WorkMode,
        access: AccessMode,
    ) -> HostFuture<()>;
    fn proc_model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> HostFuture<Option<ModelInfo>>;

    fn review_approval(&self, ticket: String) -> HostFuture<ApprovalRequest>;
    fn decide_approval(
        &self,
        ticket: String,
        approved: bool,
        review_digest: [u8; 32],
    ) -> HostFuture<()>;
    fn respond_interaction(&self, request_id: String, response: InteractionReply)
    -> HostFuture<()>;
    fn observe_config(&self, workspace: Option<WorkspaceId>) -> HostFuture<ConfigStream>;
    fn approve_workspace_config(
        &self,
        workspace: WorkspaceId,
        digest: [u8; 32],
    ) -> HostFuture<ConfigSnapshot>;

    fn read_artifact(&self, session: SessionId, pointer: ArtifactPointer) -> HostFuture<Vec<u8>>;
    fn read_mailbox(
        &self,
        target: ProcInstance,
        include_mailbox: bool,
    ) -> HostFuture<ProcReadReply>;
    fn read_worktree_diff(&self, target: ProcRef) -> HostFuture<WorktreeDiff>;
    fn observe_session_health(&self, session: SessionId) -> HostFuture<SessionHealthStream>;
    fn recover_session_writer(&self, session: SessionId) -> HostFuture<SessionHealthView>;
    fn observe_terminal(&self, target: ProcInstance) -> HostFuture<TerminalObserverHandle>;
    fn control_terminal(&self, target: ProcInstance) -> HostFuture<TerminalControlHandle>;
    fn read_terminal_history(
        &self,
        session: SessionId,
        target: ProcInstance,
        before_line: u64,
        limit: u16,
    ) -> HostFuture<TerminalHistory>;

    fn settings_request(&self, request: SettingsRequest) -> HostFuture<SettingsReply>;
    fn preferences(&self) -> HostFuture<Preferences>;
    fn synced_home(&self, request: SyncedHomeRequest) -> HostFuture<SyncedHomeReply>;
}
