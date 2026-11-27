//! Thread-safe application commands for embedded and daemon-backed runtimes.

use std::{collections::BTreeMap, path::PathBuf, rc::Rc, sync::Arc};

#[cfg(unix)]
use std::path::Path;

use octoii_ai::models::Models;
use octoii_core::{
    agent::{
        ApprovalResolution, InboxItem, UserMessage, ViewVisibility, WatchControl, WatchDirective,
        WatchRecord, WatchTrigger, submit_inbox,
    },
    catalog::{McpConfig, ThreadSummary, WorkspaceSpec},
    llm::{InputContent, ReasoningEffort},
    memory::MemoryEntry,
    permissions::Mode,
    stream::LiveSubscription,
    view::ViewEvidence,
};
use octoii_edge::EdgeSyncClient;
use siphon_store::DeviceId;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet, LocalSet},
};

use crate::{
    DeviceGrant, DeviceRequest, Error, ExecutionHost, LocalProfile, LocalScope, NewThread, Node,
    NodeConfig, PeerTunnelConfig, Result, TurnOutcome,
    ipc::{DaemonStatus, TurnOptions},
    reactive::ReactiveStore,
    session::{OpenThread, ThreadSession},
    workspace::{
        AttachmentData, AttachmentReply, DiffScope, ModelInfo, WorkspaceAction, WorkspaceDiff,
        WorkspaceReply,
    },
};

const COMMAND_CAPACITY: usize = 64;

pub struct RuntimeConfig {
    pub directory: PathBuf,
    pub node: NodeConfig,
    pub hub: Option<EdgeSyncClient>,
    pub models: Option<Arc<Models>>,
}

impl RuntimeConfig {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            node: NodeConfig::default(),
            hub: None,
            models: None,
        }
    }
}

#[derive(Clone)]
pub struct RuntimeHandle {
    commands: mpsc::Sender<Command>,
    store: ReactiveStore,
    closed: watch::Receiver<()>,
    device: DeviceId,
    turn_options: TurnOptions,
}

impl RuntimeHandle {
    /// Open an existing profile. The host factory runs on the worker thread.
    pub async fn start(
        config: RuntimeConfig,
        host: impl FnOnce() -> Box<dyn ExecutionHost> + Send + 'static,
    ) -> Result<Self> {
        Self::launch(move |receiver, store, ready| {
            start_worker(config, host, receiver, store, ready)
        })
        .await
    }

    #[cfg(unix)]
    pub async fn connect_daemon(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::connect(data_dir.as_ref().to_owned(), None).await
    }

    /// Start the daemon with the supplied executable if the socket is absent or stale.
    #[cfg(unix)]
    pub async fn connect_or_spawn_daemon(
        data_dir: impl AsRef<Path>,
        executable: impl AsRef<Path>,
    ) -> Result<Self> {
        Self::connect(
            data_dir.as_ref().to_owned(),
            Some(executable.as_ref().to_owned()),
        )
        .await
    }

    #[cfg(unix)]
    async fn connect(directory: PathBuf, executable: Option<PathBuf>) -> Result<Self> {
        Self::launch(move |receiver, store, ready| {
            crate::ipc::client::serve(directory, executable, receiver, store, ready)
        })
        .await
    }

    pub fn with_daemon_turn_options(mut self, options: TurnOptions) -> Self {
        self.turn_options = options;
        self
    }

    async fn launch<F>(
        worker: impl FnOnce(mpsc::Receiver<Command>, ReactiveStore, Reply<DeviceId>) -> F
        + Send
        + 'static,
    ) -> Result<Self>
    where
        F: Future<Output = ()> + 'static,
    {
        let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
        let (ready, started) = oneshot::channel();
        let (running, closed) = watch::channel(());
        let store = ReactiveStore::default();
        let projection = store.clone();
        std::thread::Builder::new()
            .name("octoii-runtime".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let local = LocalSet::new();
                        local.block_on(&runtime, worker(receiver, projection, ready));
                    }
                    Err(error) => reply(ready, Err(error.into())),
                }
                drop(running);
            })?;
        let device = started.await.map_err(|_| Error::RuntimeStopped)??;
        Ok(Self {
            commands,
            store,
            closed,
            device,
            turn_options: TurnOptions::default(),
        })
    }

    pub fn reactive(&self) -> ReactiveStore {
        self.store.clone()
    }

    pub fn device_id(&self) -> DeviceId {
        self.device
    }

    pub async fn create_thread(&self, thread: NewThread) -> Result<ThreadSummary> {
        self.request(|done| Command::Create(thread, done)).await
    }

    pub async fn create_thread_in_workspace(
        &self,
        title: String,
        model: String,
        workspace: String,
        mode: Mode,
    ) -> Result<ThreadSummary> {
        self.request(|done| Command::CreateInWorkspace {
            title,
            model,
            workspace,
            mode,
            done,
        })
        .await
    }

    pub async fn open_thread(&self, thread: &str) -> Result<ThreadSummary> {
        self.request(|done| Command::Open(thread.into(), done))
            .await
    }

    pub async fn delete_thread(&self, thread: &str) -> Result<()> {
        self.request(|done| Command::Delete(thread.into(), done))
            .await
    }

    pub async fn configure_thread(&self, thread: &str, model: String, mode: Mode) -> Result<()> {
        self.request(|done| Command::Configure(thread.into(), model, mode, done))
            .await
    }

    pub async fn set_archived(&self, thread: &str, archived: bool) -> Result<()> {
        self.request(|done| Command::Archive(thread.into(), archived, done))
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
        match self.workspace(thread, WorkspaceAction::Diff(scope)).await? {
            WorkspaceReply::Diff(diff) => Ok(diff),
            _ => Err(Error::DaemonProtocol("expected workspace diff")),
        }
    }

    pub async fn workspace_diff_revisions(
        &self,
        thread: &str,
        old: Option<String>,
        new: Option<String>,
    ) -> Result<WorkspaceDiff> {
        match self
            .workspace(thread, WorkspaceAction::Revisions { old, new })
            .await?
        {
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
        self.request(|done| Command::Workspace(thread.into(), action, done))
            .await
    }

    pub async fn artifact_file(&self, thread: &str, artifact: &str, path: &str) -> Result<Vec<u8>> {
        self.request(|done| Command::Artifact(thread.into(), artifact.into(), path.into(), done))
            .await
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
            .request(|done| Command::Attachment(thread.into(), attachment, done))
            .await?
        {
            AttachmentReply::Content(content) => Ok(content),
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
            .request(|done| {
                Command::Attachment(
                    thread.into(),
                    AttachmentData::Snapshot { media_type, bytes },
                    done,
                )
            })
            .await?
        {
            AttachmentReply::Evidence(evidence) => Ok(evidence),
            _ => Err(Error::DaemonProtocol("expected staged evidence")),
        }
    }

    pub async fn submit(&self, thread: &str, message: UserMessage) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::SubmitMessage(message)).await
    }

    pub async fn steer(&self, thread: &str, message: UserMessage) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::Steer(message)).await
    }

    pub async fn cancel(&self, thread: &str) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::Cancel).await
    }

    pub async fn resolve_approval(
        &self,
        thread: &str,
        resolution: ApprovalResolution,
    ) -> Result<TurnOutcome> {
        self.turn(thread, InboxItem::ResolveApproval(resolution))
            .await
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
            WatchControl::Update(WatchDirective::Register(WatchRecord {
                id: hex::encode(id),
                trigger: WatchTrigger::Timer { at },
                reason,
            })),
        )
        .await
    }

    async fn turn(&self, thread: &str, item: InboxItem) -> Result<TurnOutcome> {
        self.request(|done| Command::Turn(thread.into(), item, self.turn_options.clone(), done))
            .await
    }

    pub async fn queue(&self, thread: &str, item: InboxItem) -> Result<()> {
        self.request(|done| Command::Queue(thread.into(), item, done))
            .await
    }

    pub async fn focus_thread(&self, thread: Option<String>) -> Result<()> {
        self.request(|done| Command::FocusThread(thread, done))
            .await
    }

    pub async fn focus_view(&self, thread: &str, view: String) -> Result<()> {
        self.request(|done| Command::FocusView(thread.into(), view, done))
            .await
    }

    pub async fn search(&self, query: &str) -> Result<Vec<ThreadSummary>> {
        self.request(|done| Command::Search(query.into(), done))
            .await
    }

    /// Subscribe to a thread's live snapshot and subsequent events.
    pub async fn subscribe_live(&self, thread: &str) -> Result<LiveSubscription> {
        self.request(|done| Command::Live(thread.into(), done))
            .await
    }

    pub async fn sync_now(&self) -> Result<()> {
        self.request(|done| Command::Sync(None, done)).await
    }

    pub async fn sync_to(&self, endpoint: &str) -> Result<()> {
        self.request(|done| Command::Sync(Some(endpoint.into()), done))
            .await
    }

    pub async fn sync_peer(&self, device: DeviceId, config: PeerTunnelConfig) -> Result<()> {
        self.request(|done| Command::SyncPeer(device, config, done))
            .await
    }

    pub async fn daemon_status(&self) -> Result<DaemonStatus> {
        self.request(Command::DaemonStatus).await
    }

    pub async fn set_secret(&self, name: &str, value: String) -> Result<()> {
        self.request(|done| Command::SetSecret(name.into(), value, done))
            .await
    }

    pub async fn set_model_defaults(
        &self,
        model: String,
        reasoning: Option<ReasoningEffort>,
    ) -> Result<()> {
        self.request(|done| Command::SetModelDefaults(model, reasoning, done))
            .await
    }

    pub async fn set_mcp(&self, name: &str, config: &McpConfig) -> Result<()> {
        self.request(|done| Command::SetMcp(name.into(), config.clone(), done))
            .await
    }

    pub async fn remove_mcp(&self, name: &str) -> Result<()> {
        self.request(|done| Command::RemoveMcp(name.into(), done))
            .await
    }

    pub async fn mcp_tool_names(&self, name: &str) -> Result<Vec<String>> {
        self.request(|done| Command::McpTools(name.into(), done))
            .await
    }

    pub async fn skills(&self) -> Result<Vec<MemoryEntry>> {
        self.request(Command::Skills).await
    }

    pub async fn save_skill(&self, title: String, instructions: String) -> Result<()> {
        self.request(|done| Command::SaveSkill(title, instructions, done))
            .await
    }

    pub async fn register_workspace(&self, path: PathBuf) -> Result<WorkspaceSpec> {
        self.request(|done| Command::RegisterWorkspace(path, done))
            .await
    }

    pub async fn set_remote_workspace(
        &self,
        workspace: &str,
        config: PeerTunnelConfig,
    ) -> Result<()> {
        self.request(|done| Command::SetRemoteWorkspace(workspace.into(), config, done))
            .await
    }

    pub async fn add_device(&self, request: DeviceRequest) -> Result<DeviceGrant> {
        self.request(|done| Command::AddDevice(request, done)).await
    }

    pub async fn revoke_device(&self, device: DeviceId) -> Result<()> {
        self.request(|done| Command::RevokeDevice(device, done))
            .await
    }

    /// Close this runtime's bindings and profile. A connected daemon keeps running.
    pub async fn shutdown(&self) -> Result<()> {
        let _ = self.commands.send(Command::Shutdown).await;
        let _ = self.closed.clone().changed().await;
        Ok(())
    }

    async fn request<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Result<T> {
        let (done, answer) = oneshot::channel();
        self.commands
            .send(command(done))
            .await
            .map_err(|_| Error::RuntimeStopped)?;
        answer.await.map_err(|_| Error::RuntimeStopped)?
    }
}

pub(crate) type Reply<T> = oneshot::Sender<Result<T>>;

pub(crate) enum Command {
    Create(NewThread, Reply<ThreadSummary>),
    CreateInWorkspace {
        title: String,
        model: String,
        workspace: String,
        mode: Mode,
        done: Reply<ThreadSummary>,
    },
    Open(String, Reply<ThreadSummary>),
    Delete(String, Reply<()>),
    Configure(String, String, Mode, Reply<()>),
    Archive(String, bool, Reply<()>),
    Workspace(String, WorkspaceAction, Reply<WorkspaceReply>),
    Artifact(String, String, String, Reply<Vec<u8>>),
    Attachment(String, AttachmentData, Reply<AttachmentReply>),
    Turn(String, InboxItem, TurnOptions, Reply<TurnOutcome>),
    Queue(String, InboxItem, Reply<()>),
    FocusThread(Option<String>, Reply<()>),
    FocusView(String, String, Reply<()>),
    Search(String, Reply<Vec<ThreadSummary>>),
    Live(String, Reply<LiveSubscription>),
    Sync(Option<String>, Reply<()>),
    SyncPeer(DeviceId, PeerTunnelConfig, Reply<()>),
    DaemonStatus(Reply<DaemonStatus>),
    SetSecret(String, String, Reply<()>),
    SetModelDefaults(String, Option<ReasoningEffort>, Reply<()>),
    SetMcp(String, McpConfig, Reply<()>),
    RemoveMcp(String, Reply<()>),
    McpTools(String, Reply<Vec<String>>),
    Skills(Reply<Vec<MemoryEntry>>),
    SaveSkill(String, String, Reply<()>),
    RegisterWorkspace(PathBuf, Reply<WorkspaceSpec>),
    SetRemoteWorkspace(String, PeerTunnelConfig, Reply<()>),
    AddDevice(DeviceRequest, Reply<DeviceGrant>),
    RevokeDevice(DeviceId, Reply<()>),
    Shutdown,
}

enum ThreadCommand {
    Turn(InboxItem, Reply<TurnOutcome>),
    Queue(InboxItem, Reply<()>),
    Delete(Reply<()>),
}

pub(crate) fn reply<T>(done: Reply<T>, result: Result<T>) {
    let _ = done.send(result);
}

async fn start_worker(
    config: RuntimeConfig,
    host: impl FnOnce() -> Box<dyn ExecutionHost>,
    commands: mpsc::Receiver<Command>,
    store: ReactiveStore,
    ready: Reply<DeviceId>,
) {
    let mut profile = match LocalProfile::open(&config.directory).await {
        Ok(profile) => profile,
        Err(error) => return reply(ready, Err(error)),
    };
    profile.observe_peer_paths(store.clone());
    let device = profile.device_id();
    let mut node = Node::new(profile, config.node, Rc::from(host()));
    if let Some(hub) = config.hub {
        node = node.with_hub(hub);
    }
    if let Some(models) = config.models {
        node = node.with_models(models);
    }
    let node = Rc::new(node);
    let catalog = match bind_catalog(node.profile().catalog(), store.clone()).await {
        Ok(binding) => binding,
        Err(error) => return reply(ready, Err(error)),
    };
    reply(ready, Ok(device));
    Worker {
        node,
        store,
        catalog: Some(catalog),
        bindings: BTreeMap::new(),
        sessions: BTreeMap::new(),
        tasks: JoinSet::new(),
    }
    .serve(commands)
    .await;
}

async fn bind_catalog(catalog: Rc<LocalScope>, store: ReactiveStore) -> Result<JoinHandle<()>> {
    let (catalog_ready, initialized) = oneshot::channel();
    let binding = tokio::task::spawn_local(async move {
        match store.prepare_catalog_binding(catalog.reader()).await {
            Ok(binding) => {
                reply(catalog_ready, Ok(()));
                if let Err(error) = binding.await {
                    tracing::warn!(%error, "catalog projection stopped");
                }
            }
            Err(error) => reply(catalog_ready, Err(error)),
        }
    });
    initialized.await.map_err(|_| Error::RuntimeStopped)??;
    Ok(binding)
}

struct Worker {
    node: Rc<Node>,
    store: ReactiveStore,
    catalog: Option<JoinHandle<()>>,
    bindings: BTreeMap<String, JoinHandle<()>>,
    sessions: BTreeMap<String, mpsc::Sender<ThreadCommand>>,
    tasks: JoinSet<()>,
}

impl Worker {
    async fn serve(mut self, mut commands: mpsc::Receiver<Command>) {
        while let Some(command) = commands.recv().await {
            while let Some(result) = self.tasks.try_join_next() {
                log_task_result(result);
            }
            match command {
                Command::Create(thread, done) => {
                    reply(done, self.node.profile().create_thread(thread).await);
                }
                Command::CreateInWorkspace {
                    title,
                    model,
                    workspace,
                    mode,
                    done,
                } => {
                    reply(
                        done,
                        self.node
                            .profile()
                            .create_thread_in_workspace(title, model, &workspace, mode)
                            .await,
                    );
                }
                Command::Open(thread, done) => reply(done, self.open(&thread).await),
                Command::Delete(thread, done) => reply(done, self.delete(&thread).await),
                Command::Configure(thread, model, mode, done) => {
                    reply(done, self.node.configure_thread(&thread, model, mode).await)
                }
                Command::Archive(thread, archived, done) => reply(
                    done,
                    self.node.profile().set_archived(&thread, archived).await,
                ),
                Command::Workspace(thread, action, done) => {
                    reply(done, self.node.workspace_action(&thread, action).await)
                }
                Command::Artifact(thread, artifact, path, done) => reply(
                    done,
                    self.node.artifact_file(&thread, &artifact, &path).await,
                ),
                Command::Attachment(thread, attachment, done) => {
                    reply(done, self.node.attachment(&thread, attachment).await)
                }
                Command::Turn(thread, item, _options, done) => {
                    self.dispatch(&thread, ThreadCommand::Turn(item, done))
                        .await;
                }
                Command::Queue(thread, item, done) => {
                    if self.sessions.contains_key(&thread) {
                        self.dispatch(&thread, ThreadCommand::Queue(item, done))
                            .await;
                    } else {
                        reply(done, self.node.queue(&thread, &item).await);
                    }
                }
                Command::FocusThread(thread, done) => {
                    let result = match &thread {
                        Some(id) => self.open(id).await.map(|_| ()),
                        None => Ok(()),
                    };
                    reply(done, result.and_then(|()| self.store.focus_thread(thread)));
                }
                Command::FocusView(thread, view, done) => {
                    let result = self.open(&thread).await;
                    reply(
                        done,
                        result.and_then(|_| self.store.focus_view(thread, view)),
                    );
                }
                Command::Search(query, done) => {
                    reply(done, self.node.profile().search(&query).await)
                }
                Command::Live(thread, done) => {
                    let summary = self.node.profile().thread(&thread).await;
                    reply(
                        done,
                        summary.map(|_| self.node.live(&thread).subscribe_with_snapshot()),
                    );
                }
                Command::Sync(endpoint, done) => {
                    let node = Rc::clone(&self.node);
                    self.tasks.spawn_local(async move {
                        let result = match endpoint {
                            Some(endpoint) => match crate::sync_client(&endpoint) {
                                Ok(client) => node.profile().sync(&client).await,
                                Err(error) => Err(error),
                            },
                            None => node.sync_now().await,
                        };
                        reply(done, result);
                    });
                }
                Command::SyncPeer(device, config, done) => {
                    let node = Rc::clone(&self.node);
                    self.tasks.spawn_local(async move {
                        reply(done, node.profile().sync_peer(device, config).await);
                    });
                }
                Command::DaemonStatus(done) => reply(done, Err(Error::NotDaemonRuntime)),
                Command::SetSecret(name, value, done) => {
                    reply(done, self.node.profile().set_secret(&name, value).await);
                }
                Command::SetModelDefaults(model, reasoning, done) => {
                    reply(
                        done,
                        self.node
                            .profile()
                            .set_model_defaults(model, reasoning)
                            .await,
                    );
                }
                Command::SetMcp(name, config, done) => {
                    reply(done, self.node.profile().set_mcp(&name, &config).await);
                }
                Command::RemoveMcp(name, done) => {
                    reply(done, self.node.profile().remove_mcp(&name).await);
                }
                Command::McpTools(name, done) => {
                    reply(done, self.node.profile().mcp_tool_names(&name).await)
                }
                Command::Skills(done) => reply(done, self.node.profile().skills().await),
                Command::SaveSkill(title, body, done) => {
                    reply(done, self.node.save_skill(title, body).await)
                }
                Command::RegisterWorkspace(path, done) => {
                    reply(done, self.node.profile().register_workspace(path).await);
                }
                Command::SetRemoteWorkspace(workspace, config, done) => {
                    reply(
                        done,
                        self.node
                            .profile()
                            .set_remote_workspace(&workspace, config)
                            .await,
                    );
                }
                Command::AddDevice(request, done) => {
                    let catalog = self.node.profile().catalog();
                    let result = self.node.profile().add_device(&request).await;
                    self.refresh_catalog_binding(catalog).await;
                    reply(done, result);
                }
                Command::RevokeDevice(device, done) => {
                    let catalog = self.node.profile().catalog();
                    let result = self.node.profile().revoke_device(device).await;
                    self.refresh_catalog_binding(catalog).await;
                    reply(done, result);
                }
                Command::Shutdown => commands.close(),
            }
        }
        self.sessions.clear();
        while let Some(result) = self.tasks.join_next().await {
            log_task_result(result);
        }
        for binding in self.bindings.values() {
            binding.abort();
        }
        for binding in self.bindings.into_values() {
            let _ = binding.await;
        }
        if let Some(catalog) = self.catalog {
            catalog.abort();
            let _ = catalog.await;
        }
    }

    async fn refresh_catalog_binding(&mut self, old: Rc<LocalScope>) {
        let catalog = self.node.profile().catalog();
        if Rc::ptr_eq(&old, &catalog)
            && self
                .catalog
                .as_ref()
                .is_some_and(|binding| !binding.is_finished())
        {
            return;
        }
        if let Some(binding) = self.catalog.take() {
            binding.abort();
            let _ = binding.await;
        }
        match bind_catalog(catalog, self.store.clone()).await {
            Ok(binding) => self.catalog = Some(binding),
            Err(error) => tracing::warn!(%error, "could not refresh catalog projection"),
        }
    }

    async fn open(&mut self, thread: &str) -> Result<ThreadSummary> {
        let summary = self.node.profile().thread(thread).await?;
        if self
            .bindings
            .get(thread)
            .is_some_and(|binding| !binding.is_finished())
        {
            return Ok(summary);
        }
        let scope = self.node.profile().scope(summary.scope_id)?;
        let store = self.store.clone();
        let thread = thread.to_owned();
        let (ready, initialized) = oneshot::channel();
        let binding = tokio::task::spawn_local({
            let thread = thread.clone();
            async move {
                match store.prepare_thread_binding(&thread, scope.reader()).await {
                    Ok(binding) => {
                        reply(ready, Ok(()));
                        if let Err(error) = binding.await {
                            tracing::warn!(%thread, %error, "thread projection stopped");
                        }
                    }
                    Err(error) => reply(ready, Err(error)),
                }
            }
        });
        initialized.await.map_err(|_| Error::RuntimeStopped)??;
        self.bindings.insert(thread, binding);
        Ok(summary)
    }

    async fn dispatch(&mut self, thread: &str, command: ThreadCommand) {
        let result = self.open(thread).await;
        if let Err(error) = result {
            command.fail(error);
            return;
        }
        if self
            .sessions
            .get(thread)
            .is_none_or(mpsc::Sender::is_closed)
        {
            let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
            self.sessions.insert(thread.into(), commands);
            self.tasks
                .spawn_local(serve_thread(Rc::clone(&self.node), thread.into(), receiver));
        }
        if let Err(error) = self.sessions[thread].send(command).await {
            error.0.fail(Error::RuntimeStopped);
        }
    }

    async fn delete(&mut self, thread: &str) -> Result<()> {
        let (done, answer) = oneshot::channel();
        self.dispatch(thread, ThreadCommand::Delete(done)).await;
        let result = answer.await.map_err(|_| Error::RuntimeStopped)?;
        self.sessions.remove(thread);
        result?;
        if let Some(binding) = self.bindings.remove(thread) {
            binding.abort();
            let _ = binding.await;
        }
        self.node.forget_live(thread);
        self.store.remove_thread(thread)
    }
}

fn log_task_result(result: std::result::Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        tracing::warn!(%error, "runtime task stopped");
    }
}

impl ThreadCommand {
    fn fail(self, error: Error) {
        match self {
            Self::Turn(_, done) => reply(done, Err(error)),
            Self::Queue(_, done) | Self::Delete(done) => reply(done, Err(error)),
        }
    }
}

async fn serve_thread(node: Rc<Node>, thread: String, mut commands: mpsc::Receiver<ThreadCommand>) {
    let Some(first) = commands.recv().await else {
        return;
    };
    let open = match node.open_thread(&thread).await {
        Ok(open) => open,
        Err(error) => return first.fail(error),
    };
    let mut session = match node.thread_session(&open).await {
        Ok(session) => session,
        Err(error) => return first.fail(error),
    };
    let mut command = first;
    loop {
        match command {
            ThreadCommand::Turn(item, done) => {
                if let Some(delete) =
                    run_turn(&node, &open, &mut session, &mut commands, item, done).await
                {
                    command = ThreadCommand::Delete(delete);
                    continue;
                }
            }
            ThreadCommand::Queue(item, done) => reply(done, session.queue(&item).await),
            ThreadCommand::Delete(done) => {
                let result = session.delete().await;
                session.close().await;
                reply(done, result);
                return;
            }
        }
        let Some(next) = commands.recv().await else {
            session.close().await;
            return;
        };
        command = next;
    }
}

async fn run_turn(
    node: &Node,
    thread: &OpenThread,
    session: &mut ThreadSession<'_>,
    commands: &mut mpsc::Receiver<ThreadCommand>,
    item: InboxItem,
    done: Reply<TurnOutcome>,
) -> Option<Reply<()>> {
    let before = match session.begin_turn(&item).await {
        Ok(Some(before)) => before,
        Ok(None) => {
            reply(done, Ok(TurnOutcome::Queued));
            return None;
        }
        Err(error) => {
            reply(done, Err(error));
            return None;
        }
    };
    let mut completion = std::pin::pin!(session.finish_turn(before));
    let mut delete = None;
    let outcome = loop {
        tokio::select! {
            biased;
            result = &mut completion => break result,
            command = commands.recv() => {
                let Some(command) = command else { break completion.await };
                let enqueue = |item| submit_inbox(&thread.scope, node.profile().timestamp(), item);
                match command {
                    ThreadCommand::Turn(item, done) => {
                        reply(done, enqueue(&item).await.map(|_| TurnOutcome::Queued).map_err(Error::from));
                    }
                    ThreadCommand::Queue(item, done) => {
                        reply(done, enqueue(&item).await.map(|_| ()).map_err(Error::from));
                    }
                    ThreadCommand::Delete(done) => {
                        match enqueue(&InboxItem::Cancel).await {
                            Ok(_) => delete = Some(done),
                            Err(error) => reply(done, Err(error.into())),
                        }
                        if delete.is_some() {
                            break completion.await;
                        }
                    }
                }
            }
        }
    };
    reply(done, outcome);
    delete
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::node::tests::{TestHost, call, model_fixture, response, user_message, words};
    use bytes::Bytes;
    use octoii_core::{
        agent::{AgentPhase, ApprovalDecision, ThreadEvent},
        llm::{MockTransport, Transport},
        permissions::Sandbox,
    };
    use serde_json::json;

    #[tokio::test]
    async fn shutdown_closes_a_configured_mcp_session_with_no_tools() {
        use octoii_core::catalog::{McpConfig, McpTransport};
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for expected in [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "DELETE",
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let method = line.split_whitespace().next().unwrap().to_owned();
                let mut headers = BTreeMap::new();
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
                }
                assert_eq!(headers["authorization"], "Bearer fixture-token");
                if expected != "initialize" {
                    assert_eq!(headers["mcp-session-id"], "runtime-session");
                    assert_eq!(headers["mcp-protocol-version"], "2025-06-18");
                }
                let length = headers
                    .get("content-length")
                    .map_or(0, |len| len.parse().unwrap());
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let (status, extra, body) = if expected == "DELETE" {
                    assert_eq!(method, "DELETE");
                    ("204 No Content", "", String::new())
                } else {
                    assert_eq!(method, "POST");
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(request["method"], expected);
                    match expected {
                        "initialize" => (
                            "200 OK",
                            "Mcp-Session-Id: runtime-session\r\n",
                            json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                "protocolVersion":"2025-06-18","capabilities":{"tools":{}},
                                "serverInfo":{"name":"fixture","version":"1"}
                            }})
                            .to_string(),
                        ),
                        "tools/list" => (
                            "200 OK",
                            "",
                            json!({"jsonrpc":"2.0","id":request["id"],"result":{"tools":[]}})
                                .to_string(),
                        ),
                        _ => ("202 Accepted", "", String::new()),
                    }
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let mut stream = stream.into_inner();
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        profile
            .set_secret("mcp-fixture", "fixture-token".into())
            .await
            .unwrap();
        profile
            .set_mcp(
                "fixture",
                &McpConfig {
                    transport: McpTransport::Http {
                        endpoint,
                        bearer_secret: Some("mcp-fixture".into()),
                    },
                },
            )
            .await
            .unwrap();
        drop(profile);
        let runtime = RuntimeHandle::start(RuntimeConfig::new(directory.path().into()), || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let thread = runtime
            .create_thread(NewThread {
                title: "MCP shutdown".into(),
                model: "fixture/not-configured".into(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(matches!(
                runtime.cancel(&thread.id).await.unwrap(),
                TurnOutcome::Complete(_)
            ));
            runtime.shutdown().await.unwrap();
            server.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_handle_submits_approves_streams_and_shuts_down_across_threads() {
        use futures_util::StreamExt;
        use octoii_core::{
            llm::{Body, TransportError},
            stream::LiveEvent,
        };
        use std::{sync::Mutex, time::Duration};
        use tokio::sync::oneshot;

        struct GatedReply {
            transport: MockTransport,
            finish: Mutex<Option<oneshot::Receiver<()>>>,
        }
        impl Transport for GatedReply {
            fn send(
                &self,
                request: http::Request<Bytes>,
            ) -> futures_util::future::BoxFuture<
                'static,
                std::result::Result<http::Response<Body>, TransportError>,
            > {
                let next = self.transport.send(request);
                let finish = if self.transport.requests.lock().unwrap().len() == 2 {
                    self.finish.lock().unwrap().take()
                } else {
                    None
                };
                Box::pin(async move {
                    let response = next.await?;
                    let Some(finish) = finish else {
                        return Ok(response);
                    };
                    let (parts, body) = response.into_parts();
                    let prefix = Bytes::from_static(b"data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"streamed result\"}\n\n");
                    let stream = futures_util::stream::iter([Ok(prefix)]).chain(
                        futures_util::stream::once(async move {
                            let _ = finish.await;
                            body
                        })
                        .flatten(),
                    );
                    Ok(http::Response::from_parts(parts, Box::pin(stream) as Body))
                })
            }
        }

        fn send_sync<T: Clone + Send + Sync>() {}
        send_sync::<RuntimeHandle>();
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let device = profile.device_id();
        drop(profile);
        let (allow_completion, finish) = oneshot::channel();
        let fixture = GatedReply {
            transport: MockTransport::default(),
            finish: Mutex::new(Some(finish)),
        };
        fixture.transport.responses.lock().unwrap().extend([
            vec![response(call(
                "question",
                "question",
                json!({"prompt":"Continue?"}),
            ))],
            vec![response(words("streamed result"))],
        ]);
        let (models, references) = model_fixture(Arc::new(fixture));
        let mut config = RuntimeConfig::new(directory.path().to_owned());
        config.models = Some(models);
        let runtime = RuntimeHandle::start(config, || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let thread = runtime
            .create_thread(NewThread {
                title: "Cross-thread commands".into(),
                model: references[0].clone(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let LiveSubscription {
            snapshot,
            mut receiver,
        } = runtime.subscribe_live(&thread.id).await.unwrap();
        assert!(snapshot.text.is_empty());
        assert!(
            !runtime
                .reactive()
                .snapshot()
                .threads
                .contains_key(&thread.id)
        );
        runtime.open_thread(&thread.id).await.unwrap();
        runtime.focus_thread(Some(thread.id.clone())).await.unwrap();
        runtime.focus_view(&thread.id, "main".into()).await.unwrap();
        let store = runtime.reactive();
        let initial = store.snapshot();
        assert_eq!(initial.foreground.as_deref(), Some(thread.id.as_str()));
        assert_eq!(initial.focused_views[&thread.id], "main");
        assert_eq!(
            initial.threads[&thread.id].meta.as_ref().unwrap().title,
            thread.title
        );
        assert_eq!(
            runtime.search("cross-thread").await.unwrap()[0].id,
            thread.id
        );
        let mut projection = store.subscribe();

        let submit = tokio::spawn({
            let runtime = runtime.clone();
            let thread = thread.id.clone();
            async move {
                runtime
                    .submit(&thread, user_message(device, "ask before continuing"))
                    .await
            }
        });
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), submit)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            TurnOutcome::Complete(_)
        ));
        let approval = {
            let waiting = tokio::time::timeout(
                Duration::from_secs(5),
                projection.wait_for(|p| {
                    p.threads
                        .get(&thread.id)
                        .is_some_and(|thread| thread.phase == AgentPhase::WaitingApproval)
                }),
            )
            .await
            .unwrap()
            .unwrap();
            waiting.threads[&thread.id]
                .pending_approval
                .as_ref()
                .unwrap()
                .id
                .clone()
        };
        let resolve = tokio::spawn({
            let runtime = runtime.clone();
            let thread = thread.id.clone();
            async move {
                runtime
                    .resolve_approval(
                        &thread,
                        ApprovalResolution {
                            id: approval,
                            decision: ApprovalDecision::Approve,
                            answer: Some("yes".into()),
                        },
                    )
                    .await
            }
        });
        let prefix = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let envelope = receiver.recv_envelope().await.unwrap();
                if matches!(&envelope.event, LiveEvent::TokenDelta(text) if text == "streamed result") {
                    break envelope;
                }
            }
        })
        .await
        .unwrap();
        let late = runtime.subscribe_live(&thread.id).await.unwrap();
        assert_eq!(late.snapshot.text, "streamed result");
        assert!(prefix.generation.is_some());
        assert_eq!(late.snapshot.generation, prefix.generation);
        assert!(late.snapshot.sequence >= prefix.sequence);
        allow_completion.send(()).unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), resolve)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let TurnOutcome::Complete(events) = completed else {
            panic!("approval was queued")
        };
        assert!(
            events
                .iter()
                .any(|(_, event)| matches!(event, ThreadEvent::ApprovalResolved(_)))
        );
        assert!(events.iter().any(|(_, event)| matches!(event, ThreadEvent::AssistantTurn(reply) if reply.text == "streamed result")));
        runtime.delete_thread(&thread.id).await.unwrap();
        assert!(!store.snapshot().threads.contains_key(&thread.id));
        assert!(store.snapshot().foreground.is_none());
        assert!(!store.snapshot().focused_views.contains_key(&thread.id));
        runtime.shutdown().await.unwrap();
        assert!(matches!(
            runtime.open_thread(&thread.id).await,
            Err(Error::RuntimeStopped)
        ));
        assert!(LocalProfile::open(directory.path()).await.is_ok());
    }

    #[tokio::test]
    async fn stop_cancels_an_inflight_model_without_waiting_for_provider_timeouts() {
        use octoii_core::llm::{Body, TransportError};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::{
            pin::Pin,
            task::{Context as TaskContext, Poll},
        };
        struct PendingBody(Arc<AtomicBool>);
        impl futures_util::Stream for PendingBody {
            type Item = std::result::Result<Bytes, TransportError>;
            fn poll_next(
                self: Pin<&mut Self>,
                _: &mut TaskContext<'_>,
            ) -> Poll<Option<Self::Item>> {
                Poll::Pending
            }
        }
        impl Drop for PendingBody {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        struct PendingTransport {
            started: Arc<AtomicUsize>,
            dropped: Arc<AtomicBool>,
        }
        impl Transport for PendingTransport {
            fn send(
                &self,
                _: http::Request<Bytes>,
            ) -> futures_util::future::BoxFuture<
                'static,
                std::result::Result<http::Response<Body>, TransportError>,
            > {
                self.started.fetch_add(1, Ordering::AcqRel);
                let body: Body = Box::pin(PendingBody(Arc::clone(&self.dropped)));
                Box::pin(async move {
                    Ok(http::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(body)
                        .unwrap())
                })
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let device = profile.device_id();
        let started = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));

        drop(profile);
        let (models, references) = model_fixture(Arc::new(PendingTransport {
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        }));
        let mut config = RuntimeConfig::new(directory.path().to_owned());
        config.models = Some(models);
        let runtime = RuntimeHandle::start(config, || {
            Box::new(TestHost {
                sandbox: Sandbox::Confined,
            })
        })
        .await
        .unwrap();
        let thread = runtime
            .create_thread(NewThread {
                title: "stop".into(),
                model: references[0].clone(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let work = async {
            let cancelling = async {
                while started.load(Ordering::Acquire) == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                }
                assert!(matches!(
                    runtime.cancel(&thread.id).await.unwrap(),
                    TurnOutcome::Queued
                ));
            };
            let (result, ()) = tokio::join!(
                runtime.submit(&thread.id, user_message(device, "wait for the model")),
                cancelling
            );
            result.unwrap()
        };
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), work)
            .await
            .unwrap();
        assert!(dropped.load(Ordering::Acquire));
        let TurnOutcome::Complete(events) = outcome else {
            panic!("turn was queued")
        };
        assert!(
            events
                .iter()
                .any(|(_, event)| matches!(event, ThreadEvent::TurnCancelled))
        );
        runtime.shutdown().await.unwrap();
    }
}
