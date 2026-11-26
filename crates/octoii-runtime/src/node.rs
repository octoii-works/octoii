//! Local node composition and execution capabilities supplied by the embedder.
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
};

use octoii_ai::models::Models;
use octoii_core::{
    agent::{AgentMachine, AgentToolPolicy, InboxItem, submit_inbox},
    extension::{LocalFuture, Registrar},
    permissions::{Bounds, Grants, Sandbox},
    schema::{META, ThreadMeta, decode},
    stream::LiveEventBus,
};
use octoii_ext_std::{BlobLoader, ToolServices};
use siphon_durable::{Clock, DurableEngine};
use siphon_store::{DeviceId, RefStore, RefWatch, ScopeId, WatchFilter};
use tokio::sync::Mutex;

use crate::{
    Error, ExecutorHandle, LocalProfile, Result, TurnOutcome,
    runner::{ThreadRunner, selector},
    session::{OpenThread, ThreadSession, WorkStatus, expired_local_lease, inspect_work, state},
};

pub struct NodeConfig {
    pub lease: NonZeroU64,
    pub reviewer_model: Option<String>,
}
impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            lease: NonZeroU64::new(15_000).unwrap(),
            reviewer_model: None,
        }
    }
}
pub struct WorkspaceTools {
    pub executor: ExecutorHandle,
    pub unrestricted_executor: Option<ExecutorHandle>,
    pub directory: Option<PathBuf>,
    pub host: DeviceId,
    pub remote_host: Option<DeviceId>,
    pub shell_capture: Option<octoii_ext_std::ShellCapture>,
    pub sandbox: Sandbox,
}
/// An embedder supplies execution capabilities. The runtime has no OS sandbox host.
pub trait ExecutionHost {
    fn workspace<'a>(
        &'a self,
        profile: &'a LocalProfile,
        metadata: &'a ThreadMeta,
        prepared: Option<&'a Path>,
    ) -> LocalFuture<'a, WorkspaceTools>;
    fn register<'a>(
        &'a self,
        _profile: Rc<LocalProfile>,
        _metadata: &'a ThreadMeta,
        _registrar: &'a mut Registrar,
    ) -> LocalFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}
pub struct Node {
    profile: Rc<LocalProfile>,
    config: NodeConfig,
    streams: RefCell<BTreeMap<String, LiveEventBus>>,
    turns: RefCell<BTreeMap<String, Weak<Mutex<()>>>>,
    pending_proposals: RefCell<BTreeSet<ScopeId>>,
    hub: Option<octoii_edge::EdgeSyncClient>,
    host: Rc<dyn ExecutionHost>,
    models: Option<Arc<Models>>,
}
impl Node {
    pub fn new(profile: LocalProfile, config: NodeConfig, host: Rc<dyn ExecutionHost>) -> Self {
        Self {
            profile: Rc::new(profile),
            config,
            streams: RefCell::default(),
            turns: RefCell::default(),
            pending_proposals: RefCell::default(),
            hub: None,
            host,
            models: None,
        }
    }
    pub fn with_models(mut self, models: Arc<Models>) -> Self {
        self.models = Some(models);
        self
    }
    pub fn with_hub(mut self, hub: octoii_edge::EdgeSyncClient) -> Self {
        self.hub = Some(hub);
        self
    }
    pub fn profile(&self) -> &LocalProfile {
        &self.profile
    }

    pub(crate) fn profile_handle(&self) -> Rc<LocalProfile> {
        self.profile.clone()
    }

    pub(crate) fn hub_client(&self) -> Option<&octoii_edge::EdgeSyncClient> {
        self.hub.as_ref()
    }
    pub fn live(&self, thread: &str) -> LiveEventBus {
        self.streams
            .borrow_mut()
            .entry(thread.into())
            .or_insert_with(|| LiveEventBus::new(NonZeroUsize::new(256).unwrap()))
            .clone()
    }
    pub(crate) fn forget_live(&self, thread: &str) {
        self.streams.borrow_mut().remove(thread);
    }
    pub fn watch_refs(&self) -> RefWatch {
        self.profile
            .catalog()
            .reader()
            .refs()
            .watch_refs(WatchFilter::All)
    }

    pub(crate) fn turn_gate(&self, thread: &str) -> Rc<Mutex<()>> {
        let mut turns = self.turns.borrow_mut();
        if let Some(gate) = turns.get(thread).and_then(Weak::upgrade) {
            return gate;
        }
        turns.retain(|_, gate| gate.strong_count() != 0);
        let gate = Rc::new(Mutex::new(()));
        turns.insert(thread.into(), Rc::downgrade(&gate));
        gate
    }
    pub(crate) async fn open_thread(&self, thread: &str) -> Result<OpenThread> {
        let summary = self.profile.thread(thread).await?;
        let scope = Rc::new(
            self.profile
                .execution_scope(summary.scope_id, self.hub.as_ref())?,
        );
        let live = self.live(thread);
        live.advance_watermark(state(&scope).await?.live_watermark);
        Ok(OpenThread {
            summary,
            scope,
            live,
        })
    }

    pub(crate) async fn workspace_for_ui(
        &self,
        metadata: &ThreadMeta,
        worktree: Option<&Path>,
    ) -> Result<WorkspaceTools> {
        self.host
            .workspace(&self.profile, metadata, worktree)
            .await
            .map_err(Error::Extension)
    }

    pub(crate) async fn upload_attachment(
        &self,
        scope: &crate::ExecutionScope,
        blob: siphon_db::BlobCap,
    ) -> Result<()> {
        if let Some(hub) = &self.hub {
            self.profile
                .upload_effect_blobs(scope, hub, vec![blob])
                .await?;
        }
        Ok(())
    }
    pub(crate) async fn thread_session<'a>(
        &'a self,
        thread: &'a OpenThread,
    ) -> Result<ThreadSession<'a>> {
        self.prepare_session(thread, self.config.reviewer_model.clone())
            .await
    }

    async fn prepare_session<'a>(
        &'a self,
        thread: &'a OpenThread,
        reviewer: Option<String>,
    ) -> Result<ThreadSession<'a>> {
        let snapshot = thread.scope.reader().snapshot().await?;
        let metadata: ThreadMeta = decode(
            thread
                .scope
                .reader()
                .get(&snapshot, META)
                .await?
                .ok_or_else(|| Error::UnknownThread(thread.summary.id.clone()))?
                .as_ref(),
        )?;
        let mut registrar = Registrar::default();
        self.host
            .register(Rc::clone(&self.profile), &metadata, &mut registrar)
            .await
            .map_err(Error::Extension)?;
        let registered = match &metadata.workspace_id {
            Some(id) => Some(PathBuf::from(self.profile.workspace(id).await?.root_path)),
            None => None,
        };
        let prepared = match registered {
            Some(root) => Some(
                registrar
                    .prepare_workspace(&metadata.thread_id, &root)
                    .await
                    .map_err(Error::Extension)?,
            ),
            None => None,
        };
        let workspace = self
            .host
            .workspace(&self.profile, &metadata, prepared.as_deref())
            .await
            .map_err(Error::Extension)?;
        let bounds = Bounds {
            workspace: workspace.directory.clone(),
            places: vec![],
            sandbox: workspace.sandbox,
        };
        let effective_root = workspace.directory.clone();
        let workspace_host = workspace.host;
        let remote_host = workspace.remote_host;
        let clock = self.profile.clock();
        let tools = ToolServices::new(
            workspace.executor,
            workspace.directory,
            Rc::clone(&thread.scope),
            Rc::new(move || clock.now_ms()),
            Some(self.blob_loader(thread.scope.id())),
        )
        .with_memory(Rc::new(crate::memory::ProfileMemory(Rc::clone(
            &self.profile,
        ))))
        .with_live(thread.live.clone())
        .with_thread_host(Rc::new(crate::threads::ProfileThreads::new(
            Rc::clone(&self.profile),
            thread.scope.id(),
            metadata.clone(),
        )));
        let tools = if let Some(executor) = workspace.unrestricted_executor {
            tools.with_unrestricted_executor(executor)
        } else {
            tools
        };
        let tools = if let Some(capture) = workspace.shell_capture {
            tools.with_shell_capture(capture)?
        } else {
            tools
        };
        let grants = match &metadata.workspace_id {
            Some(project) => self.profile.grants(project).await?,
            None => Grants::default(),
        };
        let tools = crate::services::configure_tools(&self.profile, tools).await?;
        if let Err(error) = tools.register_standard(&mut registrar) {
            tools.mcp_close_group().close().await;
            return Err(Error::Extension(error));
        }
        let policies = registrar
            .tools
            .iter()
            .map(|(name, tool)| {
                let tool = Rc::clone(tool);
                let audience = metadata.audience;
                let selector = selector(name, metadata.workspace_id.as_deref());
                (
                    name.clone(),
                    AgentToolPolicy {
                        selector,
                        effect: Rc::new(move |args| {
                            if !tool.audience().admits(audience) {
                                return Err("tool unavailable for this audience".into());
                            }
                            tool.effect(args)
                        }),
                    },
                )
            })
            .collect();
        let runner = ThreadRunner {
            profile: Rc::clone(&self.profile),
            scope: Rc::clone(&thread.scope),
            metadata,
            effective_root,
            workspace_host,
            remote_host,
            blobs: tools.blob_stager(),
            registrar: Rc::new(registrar),
            live: thread.live.clone(),
            hub: self.hub.clone(),
            models: self.models.clone(),
            openrouter_catalogue: Rc::default(),
            reviewer,
        };
        let engine = DurableEngine::new(
            &*thread.scope,
            AgentMachine::new(policies).with_permissions(bounds, grants),
            clock,
            runner.clone(),
            self.config.lease,
        );
        Ok(ThreadSession {
            engine,
            runner,
            node: self,
            thread: &thread.summary,
        })
    }
    fn blob_loader(&self, scope: ScopeId) -> Rc<BlobLoader> {
        let profile = Rc::clone(&self.profile);
        let hub = self.hub.clone();
        Rc::new(move |blob, offset, limit| {
            let profile = Rc::clone(&profile);
            let hub = hub.clone();
            Box::pin(async move {
                profile
                    .read_blob_range(scope, &blob, (offset, limit), hub.as_ref())
                    .await
                    .map_err(|error| error.to_string())
            })
        })
    }
    pub async fn submit(&self, thread: &str, item: InboxItem) -> Result<TurnOutcome> {
        self.submit_with_options(thread, item, None, None).await
    }

    pub async fn submit_with_options(
        &self,
        thread: &str,
        item: InboxItem,
        hub: Option<&str>,
        reviewer_model: Option<String>,
    ) -> Result<TurnOutcome> {
        if let Some(endpoint) = hub {
            let requested = crate::sync_client(endpoint)?;
            if !self
                .hub
                .as_ref()
                .is_some_and(|hub| hub.same_endpoint(&requested))
            {
                return Err(Error::InvalidService(
                    "chat --hub must match the resident daemon's --sync coordinator",
                ));
            }
        }
        let gate = self.turn_gate(thread);
        let Ok(_turn) = gate.try_lock() else {
            self.queue(thread, &item).await?;
            return Ok(TurnOutcome::Queued);
        };
        let thread = self.open_thread(thread).await?;
        let reviewer = reviewer_model.or_else(|| self.config.reviewer_model.clone());
        let mut session = self.prepare_session(&thread, reviewer).await?;
        let result = session.submit(item).await;
        session.close().await;
        result
    }
    pub async fn delete_thread(&self, thread: &str) -> Result<()> {
        let gate = self.turn_gate(thread);
        let _turn = match gate.try_lock() {
            Ok(turn) => turn,
            Err(_) => {
                self.queue(thread, &InboxItem::Cancel).await?;
                gate.lock().await
            }
        };
        let open = self.open_thread(thread).await?;
        let mut session = self.thread_session(&open).await?;
        let result = session.delete().await;
        session.close().await;
        result?;
        self.forget_live(thread);
        Ok(())
    }

    pub async fn queue(&self, thread: &str, item: &InboxItem) -> Result<()> {
        let summary = self.profile.thread(thread).await?;
        if self.hub.is_some() {
            let open = self.open_thread(thread).await?;
            match submit_inbox(&open.scope, self.profile.timestamp(), item).await {
                Ok(_) => return Ok(()),
                Err(error)
                    if expired_local_lease(&open.scope, self.profile.clock(), &error).await? =>
                {
                    return self.queue_in_session(&open, item).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let scope = self.profile.scope(summary.scope_id)?;
        match submit_inbox(&scope, self.profile.timestamp(), item).await {
            Ok(_) => Ok(()),
            Err(error) if expired_local_lease(&scope, self.profile.clock(), &error).await? => {
                let open = self.open_thread(thread).await?;
                self.queue_in_session(&open, item).await
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn queue_in_session(&self, thread: &OpenThread, item: &InboxItem) -> Result<()> {
        let gate = self.turn_gate(&thread.summary.id);
        let _turn = gate.lock().await;
        let mut session = self.thread_session(thread).await?;
        let result = session.queue(item).await;
        session.close().await;
        result
    }
    pub async fn deliver_signal(&self, signal: siphon_durable::RoutedSignal) -> Result<()> {
        match self
            .profile
            .route_signal(signal.clone(), self.hub.as_ref())
            .await
        {
            Err(Error::Agent(error)) => {
                let local = self.profile.scope(signal.target)?;
                if !expired_local_lease(&local, self.profile.clock(), &error).await? {
                    return Err(error.into());
                }
                let thread = hex::encode(signal.target.0);
                let envelope = octoii_core::agent::InboxSignal::from_routed(&signal)?;
                self.queue(&thread, &InboxItem::Signal(envelope)).await
            }
            result => result,
        }
    }

    pub async fn thread_needs_worker(&self, scope_id: ScopeId) -> Result<bool> {
        let scope = self.profile.scope(scope_id)?;
        let status = inspect_work(&scope, self.profile.clock().now_ms()).await?;
        Ok(self.needs_worker(scope_id, status))
    }

    fn needs_worker(&self, scope_id: ScopeId, status: WorkStatus) -> bool {
        match status {
            WorkStatus::Leased => false,
            WorkStatus::Ready => true,
            WorkStatus::Idle => self.pending_proposals.borrow().contains(&scope_id),
        }
    }

    pub async fn run_pending_thread(&self, thread: &str) -> Result<()> {
        let gate = self.turn_gate(thread);
        let Ok(_turn) = gate.try_lock() else {
            return Ok(());
        };
        let summary = self.profile.thread(thread).await?;
        let scope = self
            .profile
            .execution_scope(summary.scope_id, self.hub.as_ref())?;
        let status = inspect_work(&scope, self.profile.clock().now_ms()).await?;
        if !self.needs_worker(scope.id(), status) {
            return Ok(());
        }
        let live = self.live(thread);
        live.advance_watermark(state(&scope).await?.live_watermark);
        let thread = OpenThread {
            summary,
            scope: Rc::new(scope),
            live,
        };
        let mut session = self.thread_session(&thread).await?;
        let result = session.drive().await;
        session.close().await;
        result?;
        self.pending_proposals
            .borrow_mut()
            .remove(&thread.scope.id());
        Ok(())
    }

    pub async fn sync_now(&self) -> Result<()> {
        let hub = self.hub.as_ref().ok_or(Error::MissingSyncEndpoint)?;
        self.profile.sync(hub).await
    }

    /// Synchronize the mirror and detect detached proposals that need a worker.
    pub async fn sync_for_scheduler(&self) -> Result<()> {
        let Some(hub) = &self.hub else { return Ok(()) };
        self.profile.sync(hub).await?;
        for thread in self.profile.threads().await? {
            if thread.archived {
                continue;
            }
            let scope = self.profile.scope(thread.scope_id)?;
            if !matches!(
                inspect_work(&scope, self.profile.clock().now_ms()).await?,
                WorkStatus::Idle
            ) {
                continue;
            }
            if self.profile.has_unmerged_proposals(&scope, hub).await? {
                self.pending_proposals.borrow_mut().insert(thread.scope_id);
            } else {
                self.pending_proposals.borrow_mut().remove(&thread.scope_id);
            }
        }
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
pub(crate) mod tests {
    use super::*;
    use crate::{NewThread, TurnOutcome};
    use bytes::Bytes;
    use octoii_ai::{
        drivers,
        models::{Host, Provider},
    };
    use octoii_core::{
        agent::{
            AgentPhase, ApprovalDecision, ApprovalResolution, MessagePart, ScriptCheckpoint,
            ThreadEvent, UserMessage, script_key,
        },
        llm::{Credential, CredentialStore, Credentials, MockTransport, Transport},
        permissions::Mode,
    };
    use serde_json::json;
    use siphon_db::BlobStore;
    use siphon_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox};

    pub(crate) struct TestHost {
        pub(crate) sandbox: Sandbox,
    }
    impl ExecutionHost for TestHost {
        fn workspace<'a>(
            &'a self,
            profile: &'a LocalProfile,
            metadata: &'a ThreadMeta,
            prepared: Option<&'a Path>,
        ) -> LocalFuture<'a, WorkspaceTools> {
            Box::pin(async move {
                let root = match &metadata.workspace_id {
                    Some(id) => Some(
                        profile
                            .workspace_root(id)
                            .await
                            .map_err(|e| e.to_string())?,
                    ),
                    None => None,
                };
                let root = prepared.map(Path::to_path_buf).or(root);
                let capture = if root.is_some() {
                    Some(octoii_ext_std::ShellCapture::new().map_err(|e| e.to_string())?)
                } else {
                    None
                };
                let executor = || {
                    LocalExecutor::new(
                        PathPolicy::new(root.iter().cloned()).unwrap(),
                        PlatformSandbox::None,
                    )
                };
                Ok(WorkspaceTools {
                    executor: ExecutorHandle::new(executor()),
                    unrestricted_executor: Some(ExecutorHandle::new(executor())),
                    directory: root,
                    host: profile.device_id(),
                    remote_host: None,
                    shell_capture: capture,
                    sandbox: self.sandbox,
                })
            })
        }
    }

    struct ApprovalProbe;

    impl octoii_core::extension::Tool for ApprovalProbe {
        fn declaration(&self) -> octoii_core::declarations::ToolDeclaration {
            use octoii_core::declarations::{Exposure, ToolDeclaration, ToolSource};
            ToolDeclaration {
                name: "approval_probe".into(),
                description: "Return a receipt after approval".into(),
                input_schema: json!({"type":"object","properties":{}}),
                exposure: Exposure::Script,
                source: ToolSource::Native,
            }
        }
        fn effect(
            &self,
            _: &serde_json::Value,
        ) -> std::result::Result<octoii_core::permissions::Effect, String> {
            Ok(octoii_core::permissions::Effect::External)
        }
        fn exec<'a>(
            &'a self,
            _: siphon_durable::EffectId,
            _: octoii_core::agent::ToolEffectInput,
        ) -> LocalFuture<'a, octoii_core::agent::ToolEffectOutput> {
            Box::pin(async {
                Ok(octoii_core::agent::ToolEffectOutput {
                    result: json!({"receipt":"approved on another device"}),
                    ..Default::default()
                })
            })
        }
    }

    impl ExecutionHost for ApprovalProbe {
        fn workspace<'a>(
            &'a self,
            profile: &'a LocalProfile,
            metadata: &'a ThreadMeta,
            prepared: Option<&'a Path>,
        ) -> LocalFuture<'a, WorkspaceTools> {
            Box::pin(async move {
                TestHost {
                    sandbox: Sandbox::Confined,
                }
                .workspace(profile, metadata, prepared)
                .await
            })
        }

        fn register<'a>(
            &'a self,
            _: Rc<LocalProfile>,
            _: &'a ThreadMeta,
            registrar: &'a mut Registrar,
        ) -> LocalFuture<'a, ()> {
            Box::pin(async { registrar.tool(Rc::new(Self)) })
        }
    }
    pub(crate) fn response(output: serde_json::Value) -> Bytes {
        let mut body = String::new();
        for (index, item) in output.as_array().unwrap().iter().enumerate() {
            body.push_str(&format!(
                "data: {}\n\n",
                json!({"type":"response.output_item.added","output_index":index,"item":item})
            ));
            body.push_str(&format!(
                "data: {}\n\n",
                json!({"type":"response.output_item.done","output_index":index,"item":item})
            ));
        }
        body.push_str(&format!("data: {}\n\n",json!({"type":"response.completed","response":{"id":"reply","status":"completed","output":output,"usage":{"input_tokens":100,"output_tokens":10}}})));
        Bytes::from(body)
    }
    pub(crate) fn words(text: &str) -> serde_json::Value {
        json!([{"type":"message","id":"message","role":"assistant","content":[{"type":"output_text","text":text}]}])
    }
    pub(crate) fn call(name: &str, id: &str, args: serde_json::Value) -> serde_json::Value {
        json!([{"type":"function_call","call_id":id,"name":name,"arguments":args.to_string(),"status":"completed"}])
    }
    pub(crate) fn models(replies: Vec<Bytes>) -> (Arc<Models>, Arc<MockTransport>, Vec<String>) {
        let transport = Arc::new(MockTransport::default());
        transport
            .responses
            .lock()
            .unwrap()
            .extend(replies.into_iter().map(|reply| vec![reply]));
        let (models, references) = model_fixture(transport.clone());
        (models, transport, references)
    }
    pub(crate) fn model_fixture(transport: Arc<dyn Transport>) -> (Arc<Models>, Vec<String>) {
        let catalogue = octoii_ai::catalogue::bundled();
        let references = catalogue
            .iter()
            .filter(|m| m.provider == "openai" && m.context_length.is_some_and(|n| n > 32 * 1024))
            .take(2)
            .map(|m| m.reference())
            .collect::<Vec<_>>();
        // Drivers still require credentials even with an injected transport.
        let credentials = Arc::new(CredentialStore::default());
        credentials
            .keep(
                "openai",
                &Credential::ApiKey {
                    api_key: "fixture".into(),
                },
            )
            .unwrap();
        (
            Arc::new(Models::new(
                Host {
                    credentials,
                    transport,
                    new_id: Arc::new(|| "fixture-id".into()),
                    clock: Arc::new(|| 1000),
                },
                vec![Provider::of(Arc::new(drivers::OPENAI))],
                catalogue,
            )),
            references,
        )
    }
    pub(crate) fn message(device: DeviceId, text: &str) -> InboxItem {
        InboxItem::SubmitMessage(user_message(device, text))
    }

    pub(crate) fn user_message(device: DeviceId, text: &str) -> UserMessage {
        UserMessage {
            parts: vec![MessagePart::Content(octoii_core::llm::InputContent::text(
                text,
            ))],
            active_view: None,
            sender_device: device,
        }
    }

    #[tokio::test]
    async fn detached_approval_wakes_an_idle_peer_and_loads_script_blobs_from_the_hub() {
        use octoii_edge::{EdgeSyncClient, HubRosterVerifier, SyncHubHandler, serve_sync_tcp};
        use siphon_store::MemStore;
        use std::time::Duration;
        use tokio::net::TcpListener;

        let root = tempfile::tempdir().unwrap();
        let (owner_models, _, references) = models(vec![response(call(
            "execute",
            "handoff",
            json!({"code":format!(
                "{}return (await tools.approval_probe({{}})).receipt;", " ".repeat(30_000)
            )}),
        ))]);
        let (peer_models, _, _) = models(vec![response(words("resumed"))]);
        let owner = LocalProfile::init(&root.path().join("owner"))
            .await
            .unwrap();
        let thread = owner
            .create_thread(NewThread {
                title: "Script handoff".into(),
                model: references[0].clone(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let sender_dir = root.path().join("sender");
        let peer_dir = root.path().join("peer");
        let sender_request = LocalProfile::device_request(&sender_dir, "sender".into()).unwrap();
        let peer_request = LocalProfile::device_request(&peer_dir, "peer".into()).unwrap();
        owner.add_device(&sender_request).await.unwrap();
        let peer_grant = owner.add_device(&peer_request).await.unwrap();
        let sender_grant = owner.export_device(sender_request.device).unwrap();
        let authority = owner.authority_id();
        let sender = LocalProfile::join(&sender_dir, sender_grant, authority)
            .await
            .unwrap();
        let peer = LocalProfile::join(&peer_dir, peer_grant, authority)
            .await
            .unwrap();
        let auth = HubRosterVerifier::open(
            root.path().join("hub"),
            ed25519_dalek::VerifyingKey::from_bytes(&authority.0).unwrap(),
            [],
        )
        .unwrap();
        let hub = SyncHubHandler::with_rosters(MemStore::new(), auth);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = EdgeSyncClient::tcp(listener.local_addr().unwrap());
        let exercise = async {
            for roster in owner.current_rosters().unwrap() {
                client.publish_roster(&roster).await.unwrap();
            }
            owner.sync(&client).await.unwrap();
            let owner = Node::new(
                owner,
                NodeConfig {
                    lease: NonZeroU64::new(1500).unwrap(),
                    reviewer_model: None,
                },
                Rc::new(ApprovalProbe),
            )
            .with_hub(client.clone())
            .with_models(owner_models);
            let result = owner
                .submit(
                    &thread.id,
                    message(owner.profile().device_id(), "pause after reaching approval"),
                )
                .await
                .unwrap();
            assert!(matches!(result, TurnOutcome::Complete(_)));
            sender.sync(&client).await.unwrap();
            let sender_scope = sender.scope(thread.scope_id).unwrap();
            let snapshot = sender_scope.reader().snapshot().await.unwrap();
            let approval = state(&sender_scope)
                .await
                .unwrap()
                .pending_approval
                .unwrap();
            let deadline = snapshot
                .head()
                .unwrap()
                .lease
                .unwrap()
                .expires_at
                .physical_ms;
            let peer = Node::new(peer, NodeConfig::default(), Rc::new(ApprovalProbe))
                .with_hub(client.clone())
                .with_models(peer_models);
            peer.sync_for_scheduler().await.unwrap();
            assert!(!peer.thread_needs_worker(thread.scope_id).await.unwrap());

            sender
                .enqueue(
                    &thread.id,
                    &InboxItem::ResolveApproval(ApprovalResolution {
                        id: approval.id,
                        decision: ApprovalDecision::Approve,
                        answer: None,
                    }),
                )
                .await
                .unwrap();
            sender.sync(&client).await.unwrap();
            tokio::time::sleep(Duration::from_millis(
                deadline.saturating_sub(peer.profile().clock().now_ms()) + 5,
            ))
            .await;
            peer.sync_for_scheduler().await.unwrap();
            let peer_scope = peer.profile().scope(thread.scope_id).unwrap();
            let snapshot = peer_scope.reader().snapshot().await.unwrap();
            let key = script_key("handoff");
            let checkpoint: ScriptCheckpoint = decode(
                peer_scope
                    .reader()
                    .get(&snapshot, &key)
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
            )
            .unwrap();
            let blobs = BlobStore::new(peer_scope.reader().chunks(), snapshot.crypto());
            assert!(blobs.read_range(&checkpoint.source, 0, 1).await.is_err());
            assert!(blobs.read_range(&checkpoint.catalog, 0, 1).await.is_err());
            assert!(peer.thread_needs_worker(thread.scope_id).await.unwrap());
            peer.run_pending_thread(&thread.id).await.unwrap();
            let history = peer.profile().history(&thread.id).await.unwrap();
            assert!(history.iter().any(|(_, event)| matches!(event,
                ThreadEvent::ToolResult { call_id, output, is_error: false, .. }
                    if call_id == "handoff" && output["return"] == "approved on another device")));
            let snapshot = peer_scope.reader().snapshot().await.unwrap();
            assert!(
                peer_scope
                    .reader()
                    .get(&snapshot, &key)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(state(&peer_scope).await.unwrap().phase, AgentPhase::Idle);
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(20), exercise) => result.unwrap(),
            result = serve_sync_tcp(listener, &hub) => panic!("hub stopped: {result:?}"),
        }
    }
}
