//! Thread-safe application handle over the runtime contract.

#[cfg(unix)]
use std::path::Path;
use std::{future::Future, path::PathBuf, pin::Pin, rc::Rc, sync::Arc};

use futures_util::Stream;
use octoii_core::{
    agent::{
        ApprovalIntent, InboxItem, QueuedMessage, QueuedMessageAction, QueuedMessageId,
        UserMessage, ViewVisibility, WatchControl, WatchDirective, WatchRecord, WatchTrigger,
    },
    catalog::{McpConfig, ThreadSummary, WorkspaceMarker, WorkspaceSpec},
    llm::{InputContent, ReasoningEffort},
    memory::MemoryEntry,
    permissions::Mode,
    secrets::Redacted,
    stream::LiveSubscription,
    view::ViewEvidence,
};
use siphon_db::NodeCache;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinSet, LocalSet},
};

use crate::{
    DeviceGrant, DeviceId, DeviceRequest, Error, ModelInfo, NewThread, PeerTunnelConfig, Result,
    RuntimeEvent, RuntimeOp, RuntimeReply, TurnOutcome,
    connection::{Connection, Job, Startup},
    ipc::{DaemonStatus, TurnOptions, VaultOp},
    reactive::ReactiveStore,
    workspace::{
        ARTIFACT_LIMIT, AttachmentData, AttachmentReply, DiffScope, WorkspaceAction, WorkspaceDiff,
        WorkspaceReply,
    },
};

const COMMAND_CAPACITY: usize = 64;

/// Execution and live events supplied by the process that owns the node.
#[async_trait::async_trait(?Send)]
pub trait Backend: 'static {
    async fn execute(&self, op: RuntimeOp) -> Result<RuntimeReply>;
    async fn write_vault(&self, _op: VaultOp, _value: Redacted<String>) -> Result<RuntimeReply> {
        Err(Error::InvalidService(
            "this backend does not provide a credential vault",
        ))
    }

    async fn subscribe_live(&self, thread: &str) -> Result<LiveSubscription>;

    async fn drain(&self, mut requests: JoinSet<()>) {
        requests.shutdown().await;
    }
}

pub struct BackendConnection {
    pub backend: Rc<dyn Backend>,
    pub events: Pin<Box<dyn Stream<Item = Result<RuntimeEvent>>>>,
    pub device: DeviceId,
    pub status: Option<DaemonStatus>,
    pub cache: Option<Arc<NodeCache>>,
}

#[derive(Clone)]
pub struct RuntimeHandle {
    jobs: mpsc::Sender<Job>,
    store: ReactiveStore,
    closed: watch::Receiver<()>,
    device: DeviceId,
    turn_options: TurnOptions,
    daemon: Option<Arc<DaemonStatus>>,
}

impl RuntimeHandle {
    /// Construct a backend and its reader on this handle's worker thread.
    pub async fn launch<F>(
        directory: PathBuf,
        connect: impl FnOnce(ReactiveStore) -> F + Send + 'static,
    ) -> Result<Self>
    where
        F: Future<Output = Result<BackendConnection>> + 'static,
    {
        let (jobs, receiver) = mpsc::channel(COMMAND_CAPACITY);
        let (ready, startup) = oneshot::channel();
        let (running, closed) = watch::channel(());
        let store = ReactiveStore::default();
        let projection = store.clone();
        std::thread::Builder::new()
            .name("octoii-client".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => LocalSet::new().block_on(&runtime, async move {
                        let backend = connect(projection.clone()).await;
                        crate::connection::serve(directory, backend, projection, receiver, ready)
                            .await;
                    }),
                    Err(error) => {
                        let _ = ready.send(Err(error.into()));
                    }
                }
                drop(running);
            })?;
        let Startup { device, status } = startup.await.map_err(|_| Error::RuntimeStopped)??;
        Ok(Self {
            jobs,
            store,
            closed,
            device,
            turn_options: TurnOptions::default(),
            daemon: status.map(Arc::new),
        })
    }

    #[cfg(unix)]
    pub async fn connect_daemon(directory: impl AsRef<Path>) -> Result<Self> {
        Self::connect(directory.as_ref().to_owned(), None, TurnOptions::default()).await
    }

    #[cfg(unix)]
    pub async fn connect_or_spawn_daemon(
        directory: impl AsRef<Path>,
        executable: impl AsRef<Path>,
    ) -> Result<Self> {
        Self::connect_or_spawn_daemon_with_options(directory, executable, TurnOptions::default())
            .await
    }

    /// Turn options also supply the daemon's hub when this call has to start it.
    #[cfg(unix)]
    pub async fn connect_or_spawn_daemon_with_options(
        directory: impl AsRef<Path>,
        executable: impl AsRef<Path>,
        options: TurnOptions,
    ) -> Result<Self> {
        Self::connect(
            directory.as_ref().to_owned(),
            Some(executable.as_ref().to_owned()),
            options,
        )
        .await
    }

    #[cfg(unix)]
    async fn connect(
        directory: PathBuf,
        executable: Option<PathBuf>,
        options: TurnOptions,
    ) -> Result<Self> {
        let profile = directory.clone();
        let hub = options.hub.clone();
        let handle = Self::launch(directory, move |_| async move {
            crate::ipc::client::connect(&profile, executable.as_deref(), hub.as_deref()).await
        })
        .await?;
        Ok(handle.with_turn_options(options))
    }

    pub fn uses_resident_daemon(&self) -> bool {
        self.daemon.is_some()
    }

    pub fn with_turn_options(mut self, options: TurnOptions) -> Self {
        self.turn_options = options;
        self
    }

    /// Window-local selection over the same verified projections and resident writer.
    pub fn for_window(&self) -> Self {
        Self {
            store: self.store.for_window(),
            ..self.clone()
        }
    }

    pub fn reactive(&self) -> ReactiveStore {
        self.store.clone()
    }

    pub fn device_id(&self) -> DeviceId {
        self.device
    }

    pub async fn create_thread(&self, thread: NewThread) -> Result<ThreadSummary> {
        self.thread_reply(RuntimeOp::CreateThread(thread)).await
    }

    pub async fn create_harness_thread(
        &self,
        thread: crate::ipc::NewHarnessThread,
    ) -> Result<ThreadSummary> {
        self.thread_reply(RuntimeOp::CreateHarnessThread(thread))
            .await
    }

    pub async fn create_thread_in_workspace(
        &self,
        title: String,
        model: String,
        workspace: String,
        mode: Mode,
    ) -> Result<ThreadSummary> {
        self.thread_reply(RuntimeOp::CreateThreadInWorkspace {
            title,
            model,
            workspace,
            mode,
        })
        .await
    }

    async fn thread_reply(&self, op: RuntimeOp) -> Result<ThreadSummary> {
        self.invoke(move |connection| async move { connection.thread_reply(op).await })
            .await
    }

    pub async fn open_thread(&self, thread: &str) -> Result<ThreadSummary> {
        let thread = thread.to_owned();
        self.invoke(move |connection| async move { connection.open_thread(&thread).await })
            .await
    }

    /// Loads a page before the projected history cursor for an open thread.
    pub async fn load_older_history(&self, thread: &str, before: u64) -> Result<()> {
        let thread = thread.to_owned();
        let window = self.store.window_id();
        self.invoke(move |connection| async move {
            connection
                .load_history(
                    window,
                    &thread,
                    crate::connection::HistoryQuery::Before(before),
                )
                .await
        })
        .await
    }

    /// Reads the bounded interval surrounding a saved durable event sequence.
    pub async fn restore_history(&self, thread: &str, sequence: u64) -> Result<()> {
        let thread = thread.to_owned();
        let window = self.store.window_id();
        self.invoke(move |connection| async move {
            connection
                .load_history(
                    window,
                    &thread,
                    crate::connection::HistoryQuery::Around(sequence),
                )
                .await
        })
        .await
    }

    pub async fn load_newer_history(&self, thread: &str, after: u64) -> Result<()> {
        let thread = thread.to_owned();
        let window = self.store.window_id();
        self.invoke(move |connection| async move {
            connection
                .load_history(
                    window,
                    &thread,
                    crate::connection::HistoryQuery::After(after),
                )
                .await
        })
        .await
    }

    /// Releases older projected events after the reader returns to the live end.
    pub async fn trim_history(&self, thread: &str) -> Result<()> {
        let thread = thread.to_owned();
        let window = self.store.window_id();
        self.invoke(move |connection| async move { connection.trim_history(window, &thread).await })
            .await
    }

    pub async fn delete_thread(&self, thread: &str) -> Result<()> {
        let thread = thread.to_owned();
        self.invoke(move |connection| async move { connection.delete_thread(&thread).await })
            .await
    }

    /// Restore the content and model context from before the selected turn.
    pub async fn revert_thread_checkpoint(&self, thread: &str, turn_id: u64) -> Result<()> {
        self.ack(RuntimeOp::RevertThreadCheckpoint {
            thread: thread.into(),
            turn_id,
        })
        .await
    }

    /// Fork an independent peer thread from `source_thread` at `at_seq` (or current head).
    pub async fn fork_thread(&self, source_thread: &str, at_seq: Option<u64>) -> Result<String> {
        match self
            .execute(RuntimeOp::ForkThread {
                source_thread: source_thread.into(),
                at_seq,
            })
            .await?
        {
            RuntimeReply::Thread(id) => Ok(id),
            _ => Err(Error::DaemonProtocol("expected thread id")),
        }
    }

    /// Rewind to `turn_id` and re-dispatch that turn's user message cleanly.
    pub async fn retry_turn(&self, thread: &str, turn_id: u64) -> Result<()> {
        self.ack(RuntimeOp::RetryTurn {
            thread: thread.into(),
            turn_id,
        })
        .await
    }

    pub async fn configure_thread(&self, thread: &str, model: String, mode: Mode) -> Result<()> {
        self.ack(RuntimeOp::ConfigureThread {
            thread: thread.into(),
            model,
            mode,
        })
        .await
    }

    pub async fn set_archived(&self, thread: &str, archived: bool) -> Result<()> {
        self.ack(RuntimeOp::ArchiveThread {
            thread: thread.into(),
            archived,
        })
        .await
    }

    pub fn models() -> Vec<ModelInfo> {
        static MODELS: std::sync::OnceLock<Vec<ModelInfo>> = std::sync::OnceLock::new();
        MODELS
            .get_or_init(|| {
                octoii_ai::catalogue::bundled()
                    .into_iter()
                    .map(|model| ModelInfo {
                        id: model.reference(),
                        context_length: model.context_length,
                    })
                    .collect()
            })
            .clone()
    }

    pub async fn workspace_diff(&self, thread: &str, scope: DiffScope) -> Result<WorkspaceDiff> {
        self.diff(thread, WorkspaceAction::Diff(scope)).await
    }

    pub async fn workspace_diff_revisions(
        &self,
        thread: &str,
        old: Option<String>,
        new: Option<String>,
    ) -> Result<WorkspaceDiff> {
        self.diff(thread, WorkspaceAction::Revisions { old, new })
            .await
    }

    async fn diff(&self, thread: &str, action: WorkspaceAction) -> Result<WorkspaceDiff> {
        match self.workspace(thread, action).await? {
            WorkspaceReply::Diff(diff) => Ok(diff),
            _ => Err(Error::DaemonProtocol("expected workspace diff")),
        }
    }

    pub async fn workspace_files(&self, thread: &str) -> Result<Vec<String>> {
        match self.workspace(thread, WorkspaceAction::Files).await? {
            WorkspaceReply::Files(files) => Ok(files),
            _ => Err(Error::DaemonProtocol("expected workspace file paths")),
        }
    }

    pub async fn workspace_file(&self, thread: &str, path: &str) -> Result<Vec<u8>> {
        match self
            .workspace(thread, WorkspaceAction::Read(path.into()))
            .await?
        {
            WorkspaceReply::Bytes(data) => Ok(data),
            _ => Err(Error::DaemonProtocol("expected workspace file bytes")),
        }
    }

    pub async fn workspace_revert(&self, thread: &str, path: &str) -> Result<()> {
        self.workspace_edit(thread, WorkspaceAction::Revert(path.into()))
            .await
    }

    pub async fn workspace_commit(&self, thread: &str, message: &str) -> Result<()> {
        self.workspace_edit(thread, WorkspaceAction::Commit(message.into()))
            .await
    }

    async fn workspace_edit(&self, thread: &str, action: WorkspaceAction) -> Result<()> {
        match self.workspace(thread, action).await? {
            WorkspaceReply::Ack => Ok(()),
            _ => Err(Error::DaemonProtocol(
                "expected workspace edit acknowledgment",
            )),
        }
    }

    async fn workspace(&self, thread: &str, action: WorkspaceAction) -> Result<WorkspaceReply> {
        match self
            .execute(RuntimeOp::WorkspaceAction {
                thread: thread.into(),
                action,
            })
            .await?
        {
            RuntimeReply::WorkspaceData(data) => Ok(data),
            _ => Err(Error::DaemonProtocol("expected workspace data")),
        }
    }

    pub async fn workspace_branches(&self, thread: &str) -> Result<Vec<String>> {
        match self.workspace(thread, WorkspaceAction::Branches).await? {
            WorkspaceReply::Branches(branches) => Ok(branches),
            _ => Err(Error::DaemonProtocol("expected workspace branches")),
        }
    }

    pub async fn switch_workspace_branch(&self, thread: &str, branch: String) -> Result<()> {
        match self
            .workspace(thread, WorkspaceAction::SwitchBranch(branch))
            .await?
        {
            WorkspaceReply::Ack => Ok(()),
            _ => Err(Error::DaemonProtocol("expected acknowledgment")),
        }
    }

    pub async fn artifact_file(&self, thread: &str, artifact: &str, path: &str) -> Result<Vec<u8>> {
        self.artifact_range(thread, artifact, path, (0, ARTIFACT_LIMIT), None)
            .await
    }

    pub async fn artifact_file_from_hub(
        &self,
        thread: &str,
        artifact: &str,
        path: &str,
        range: (u64, usize),
        endpoint: &str,
    ) -> Result<Vec<u8>> {
        self.artifact_range(thread, artifact, path, range, Some(endpoint))
            .await
    }

    async fn artifact_range(
        &self,
        thread: &str,
        artifact: &str,
        path: &str,
        (mut offset, limit): (u64, usize),
        endpoint: Option<&str>,
    ) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        loop {
            let length = (limit - bytes.len()).min(ARTIFACT_LIMIT);
            let RuntimeReply::Bytes(chunk) = self
                .execute(RuntimeOp::ReadArtifact {
                    thread: thread.into(),
                    artifact: artifact.into(),
                    path: path.into(),
                    range: (offset, length),
                    endpoint: endpoint.map(str::to_owned),
                })
                .await?
            else {
                return Err(Error::DaemonProtocol("expected artifact bytes"));
            };
            let read = chunk.len();
            if read > length {
                return Err(Error::DaemonProtocol(
                    "artifact reply exceeds requested range",
                ));
            }
            bytes.extend(chunk);
            if read < length || bytes.len() == limit {
                return Ok(bytes);
            }
            offset = offset
                .checked_add(read as u64)
                .ok_or(Error::InvalidService("artifact range overflow"))?;
        }
    }

    pub async fn attach_path(&self, thread: &str, path: PathBuf) -> Result<InputContent> {
        self.attach(thread, AttachmentData::Path(path)).await
    }

    pub async fn attach_file(
        &self,
        thread: &str,
        name: String,
        media_type: String,
        bytes: Vec<u8>,
    ) -> Result<InputContent> {
        self.attach(
            thread,
            AttachmentData::File {
                name,
                media_type,
                bytes,
            },
        )
        .await
    }

    async fn attach(&self, thread: &str, attachment: AttachmentData) -> Result<InputContent> {
        match self
            .execute(RuntimeOp::Attach {
                thread: thread.into(),
                attachment,
            })
            .await?
        {
            RuntimeReply::Attachment(AttachmentReply::Content(content)) => Ok(content),
            _ => Err(Error::DaemonProtocol("expected staged attachment")),
        }
    }

    pub async fn stage_evidence(
        &self,
        thread: &str,
        bytes: Vec<u8>,
        media_type: String,
    ) -> Result<ViewEvidence> {
        match self
            .execute(RuntimeOp::Attach {
                thread: thread.into(),
                attachment: AttachmentData::Snapshot { media_type, bytes },
            })
            .await?
        {
            RuntimeReply::Attachment(AttachmentReply::Evidence(evidence)) => Ok(evidence),
            _ => Err(Error::DaemonProtocol("expected staged evidence")),
        }
    }

    pub async fn submit(&self, thread: &str, message: UserMessage) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::SubmitMessage(message)).await
    }

    pub async fn steer(&self, thread: &str, message: UserMessage) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::Steer(message)).await
    }

    pub async fn queue_message(
        &self,
        thread: &str,
        message: UserMessage,
    ) -> Result<QueuedMessageId> {
        let id = QueuedMessageId(rand::random());
        self.queued_message_action(
            thread,
            QueuedMessageAction::Add(QueuedMessage { id, message }),
        )
        .await?;
        Ok(id)
    }

    pub async fn edit_queued_message(
        &self,
        thread: &str,
        id: QueuedMessageId,
        text: String,
    ) -> Result<()> {
        self.queued_message_action(thread, QueuedMessageAction::Edit { id, text })
            .await
    }

    pub async fn promote_queued_message(&self, thread: &str, id: QueuedMessageId) -> Result<()> {
        self.queued_message_action(thread, QueuedMessageAction::Promote(id))
            .await
    }

    pub async fn cancel_queued_message(&self, thread: &str, id: QueuedMessageId) -> Result<()> {
        self.queued_message_action(thread, QueuedMessageAction::Cancel(id))
            .await
    }

    async fn queued_message_action(&self, thread: &str, action: QueuedMessageAction) -> Result<()> {
        self.queue(thread, InboxItem::QueuedMessage(action)).await
    }

    pub async fn cancel(&self, thread: &str) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::Cancel).await
    }

    pub async fn compact(&self, thread: &str) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::CompactContext).await
    }

    pub async fn resolve_approval(
        &self,
        thread: &str,
        intent: ApprovalIntent,
    ) -> Result<TurnOutcome> {
        let thread = thread.to_owned();
        let op = RuntimeOp::ResolveApproval {
            thread: thread.clone(),
            intent,
            options: self.turn_options.clone(),
        };
        self.invoke_cancellable(move |connection| async move { connection.turn(&thread, op).await })
            .await
    }

    pub async fn collect_secret(
        &self,
        thread: &str,
        intent: ApprovalIntent,
        value: Redacted<String>,
    ) -> Result<TurnOutcome> {
        let thread = thread.to_owned();
        let op = VaultOp::Collect {
            thread: thread.clone(),
            intent,
            options: self.turn_options.clone(),
        };
        self.invoke_cancellable(move |connection| async move {
            let scope = connection.open_thread(&thread).await?.scope_id;
            let reply = connection.backend.write_vault(op, value).await?;
            connection.turn_outcome(scope, reply).await
        })
        .await
    }

    pub async fn queue_approval(&self, thread: &str, intent: ApprovalIntent) -> Result<()> {
        let thread = thread.to_owned();
        let op = RuntimeOp::QueueApproval {
            thread: thread.clone(),
            intent,
        };
        self.invoke_cancellable(
            move |connection| async move { connection.turn(&thread, op).await },
        )
        .await?;
        Ok(())
    }

    pub async fn set_view_visibility(
        &self,
        thread: &str,
        id: String,
        visibility: ViewVisibility,
    ) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::SetViewVisibility { id, visibility })
            .await
    }

    pub async fn control_watch(&self, thread: &str, control: WatchControl) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::Watch(control)).await
    }

    pub async fn schedule_watch(
        &self,
        thread: &str,
        delay: std::time::Duration,
        reason: String,
    ) -> Result<TurnOutcome> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(std::io::Error::other)?;
        let at =
            u64::try_from(now.saturating_add(delay).as_millis()).map_err(std::io::Error::other)?;
        if delay.is_zero() || reason.trim().is_empty() {
            return Err(Error::InvalidService("give the timer a delay and a reason"));
        }
        let id: [u8; 16] = rand::random();
        self.control_watch(
            thread,
            WatchControl::Update(WatchDirective::Register(WatchRecord::new(
                hex::encode(id),
                WatchTrigger::Timer { at },
                reason,
            ))),
        )
        .await
    }

    pub async fn schedule_automation(
        &self,
        thread: &str,
        name: String,
        instructions: String,
        trigger: WatchTrigger,
    ) -> Result<TurnOutcome> {
        let name = name.trim();
        let instructions = instructions.trim();
        if name.is_empty()
            || name.len() > 200
            || instructions.is_empty()
            || instructions.len() > 64 * 1024
        {
            return Err(Error::Rejected(
                "Provide a name and up to 64 KiB of instructions".into(),
            ));
        }
        let id: [u8; 16] = rand::random();
        self.control_watch(
            thread,
            WatchControl::Update(WatchDirective::Register(WatchRecord::automation(
                hex::encode(id),
                trigger,
                name.to_owned(),
                instructions.to_owned(),
            ))),
        )
        .await
    }

    pub async fn watched_threads(&self) -> Result<Vec<crate::ThreadWatches>> {
        self.invoke(|connection| async move { connection.watched_threads().await })
            .await
    }

    async fn turn(&self, thread: &str, item: InboxItem) -> Result<TurnOutcome> {
        let thread = thread.to_owned();
        let op = RuntimeOp::Turn {
            thread: thread.clone(),
            item,
            options: self.turn_options.clone(),
        };
        self.invoke(move |connection| async move { connection.turn(&thread, op).await })
            .await
    }

    pub async fn queue(&self, thread: &str, item: InboxItem) -> Result<()> {
        let thread = thread.to_owned();
        self.invoke(move |connection| async move { connection.queue(thread, item).await })
            .await
    }

    pub async fn keep_catalog_advisory(&self, id: String) -> Result<()> {
        self.ack(RuntimeOp::KeepCatalogAdvisory { id }).await
    }

    pub async fn focus_thread(&self, thread: Option<String>) -> Result<()> {
        let window = self.store.clone();
        self.invoke(move |connection| async move { connection.focus_thread(window, thread).await })
            .await
    }

    pub async fn focus_view(&self, thread: &str, view: String) -> Result<()> {
        let thread = thread.to_owned();
        let window = self.store.clone();
        self.invoke(move |connection| async move {
            connection.open_thread(&thread).await?;
            window.focus_view(thread, view)
        })
        .await
    }

    pub async fn search(&self, query: &str) -> Result<Vec<ThreadSummary>> {
        self.store.search(query)
    }

    pub async fn subscribe_live(&self, thread: &str) -> Result<LiveSubscription> {
        let thread = thread.to_owned();
        self.invoke_cancellable(move |connection| async move {
            connection.backend.subscribe_live(&thread).await
        })
        .await
    }

    pub async fn sync_now(&self) -> Result<()> {
        self.ack(RuntimeOp::SyncNow { endpoint: None }).await
    }

    pub async fn sync_to(&self, endpoint: &str) -> Result<()> {
        self.ack(RuntimeOp::SyncNow {
            endpoint: Some(endpoint.into()),
        })
        .await
    }

    pub async fn sync_peer(&self, device: DeviceId, config: PeerTunnelConfig) -> Result<()> {
        self.ack(RuntimeOp::SyncPeer { device, config }).await
    }

    /// The authenticated daemon identity reported when this connection opened.
    pub fn daemon_status(&self) -> Result<DaemonStatus> {
        self.daemon
            .as_deref()
            .cloned()
            .ok_or(Error::NotDaemonRuntime)
    }

    pub async fn set_secret(&self, name: &str, value: Redacted<String>) -> Result<()> {
        let op = VaultOp::Set { name: name.into() };
        self.invoke(move |connection| async move {
            connection.backend.write_vault(op, value).await?.ack()
        })
        .await
    }

    pub async fn set_model_defaults(
        &self,
        model: String,
        reasoning: Option<ReasoningEffort>,
    ) -> Result<()> {
        self.ack(RuntimeOp::SetModelDefaults { model, reasoning })
            .await
    }

    pub async fn set_mcp(&self, name: &str, config: &McpConfig) -> Result<()> {
        self.ack(RuntimeOp::SetMcp {
            name: name.into(),
            config: config.clone(),
        })
        .await
    }

    pub async fn remove_mcp(&self, name: &str) -> Result<()> {
        self.ack(RuntimeOp::RemoveMcp(name.into())).await
    }

    pub async fn mcp_tool_names(&self, name: &str) -> Result<Vec<String>> {
        match self.execute(RuntimeOp::McpTools(name.into())).await? {
            RuntimeReply::ToolNames(names) => Ok(names),
            _ => Err(Error::DaemonProtocol("expected MCP tool names")),
        }
    }

    pub async fn skills(&self) -> Result<Vec<MemoryEntry>> {
        self.invoke(|connection| async move { connection.skills().await })
            .await
    }

    pub async fn save_skill(&self, title: String, instructions: String) -> Result<()> {
        self.ack(RuntimeOp::SaveSkill {
            title,
            body: instructions,
        })
        .await
    }

    pub async fn edit_skill(&self, id: String, title: String, instructions: String) -> Result<()> {
        self.ack(RuntimeOp::EditSkill {
            id,
            title,
            body: instructions,
        })
        .await
    }

    pub async fn delete_skill(&self, id: String) -> Result<()> {
        self.ack(RuntimeOp::DeleteSkill(id)).await
    }

    pub async fn register_workspace(&self, path: PathBuf) -> Result<WorkspaceSpec> {
        self.invoke(move |connection| async move { connection.register_workspace(path).await })
            .await
    }

    pub async fn set_workspace_marker(
        &self,
        workspace: &str,
        marker: WorkspaceMarker,
    ) -> Result<()> {
        self.ack(RuntimeOp::SetWorkspaceMarker {
            workspace: workspace.into(),
            marker,
        })
        .await
    }

    pub async fn set_remote_workspace(
        &self,
        workspace: &str,
        config: PeerTunnelConfig,
    ) -> Result<()> {
        self.ack(RuntimeOp::SetRemoteWorkspace {
            workspace: workspace.into(),
            config,
        })
        .await
    }

    pub async fn add_device(&self, request: DeviceRequest) -> Result<DeviceGrant> {
        self.device_grant(RuntimeOp::AddDevice(request)).await
    }

    pub async fn export_device(&self, device: DeviceId) -> Result<DeviceGrant> {
        self.device_grant(RuntimeOp::ExportDevice(device)).await
    }

    async fn device_grant(&self, op: RuntimeOp) -> Result<DeviceGrant> {
        match self.execute(op).await? {
            RuntimeReply::Grant(grant) => Ok(grant),
            _ => Err(Error::DaemonProtocol("expected device grant")),
        }
    }

    pub async fn revoke_device(&self, device: DeviceId) -> Result<()> {
        self.ack(RuntimeOp::RevokeDevice(device)).await
    }

    pub async fn publish_rosters(&self, endpoint: &str) -> Result<()> {
        self.ack(RuntimeOp::PublishRosters(endpoint.into())).await
    }

    pub async fn shutdown(&self) -> Result<()> {
        let _ = self.jobs.send(Job::Shutdown).await;
        let _ = self.closed.clone().changed().await;
        Ok(())
    }

    async fn ack(&self, op: RuntimeOp) -> Result<()> {
        self.execute(op).await?.ack()
    }

    async fn execute(&self, op: RuntimeOp) -> Result<RuntimeReply> {
        self.invoke(move |connection| async move { connection.backend.execute(op).await })
            .await
    }

    async fn invoke<T, F>(
        &self,
        work: impl FnOnce(Rc<Connection>) -> F + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + 'static,
    {
        let (answer, result) = oneshot::channel();
        self.send(Job::Run(Box::new(move |connection| {
            Box::pin(async move {
                let _ = answer.send(work(connection).await);
            })
        })))
        .await?;
        result.await.map_err(|_| Error::RuntimeStopped)?
    }

    async fn invoke_cancellable<T, F>(
        &self,
        work: impl FnOnce(Rc<Connection>) -> F + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + 'static,
    {
        let (mut answer, result) = oneshot::channel();
        self.send(Job::Run(Box::new(move |connection| {
            Box::pin(async move {
                tokio::select! {
                    biased;
                    _ = answer.closed() => {}
                    result = work(connection) => { let _ = answer.send(result); }
                }
            })
        })))
        .await?;
        result.await.map_err(|_| Error::RuntimeStopped)?
    }

    async fn send(&self, job: Job) -> Result<()> {
        self.jobs.send(job).await.map_err(|_| Error::RuntimeStopped)
    }
}
