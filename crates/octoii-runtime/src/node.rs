//! Local node composition and execution capabilities supplied by the embedder.
mod sessions;
pub use sessions::NearTimer;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Weak},
};

use crate::tool_storage::{BlobLoader, ToolScope};
use octoii_ai::models::Models;
use octoii_client::PeerTunnelConfig;
use octoii_core::{
    agent::{AgentMachine, AgentToolPolicy, ContextReadMode, TurnInterceptor},
    catalog::{
        HarnessInstanceDescriptor, ThreadSummary, harness_instance_key, mcp_key, workspace_key,
    },
    driver::DriverBinding,
    extension::{LocalFuture, Registrar},
    permissions::{Bounds, Grants, Sandbox},
    schema::ThreadMeta,
    stream::LiveEventBus,
};
use octoii_ext_std::ToolServices;
use siphon::kernel::NoopMetrics;
use siphon_node::{AlarmRecord, ScopeSlot};
use siphon_store::{DeviceId, RefStore, RefWatch, ScopeId, WatchFilter};
use tokio::sync::Mutex;

use crate::{
    Error, ExecutorHandle, LocalProfile, Result,
    harness::{ExternalDriver, HarnessHost},
    runner::ThreadRunner,
    secret_service::{ProfileSecrets, SecretGrants},
    session::{OpenThread, WorkInspection, inspect_work, state},
    spi::{
        GracefulDrain, ObservedMetrics, OctoiiNative, ProcessSupervisor, RemoteCommandPolicy,
        RuntimeObserver, StepDriver,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadWork {
    Idle,
    Ready,
    /// Reinspect at this Unix-epoch millisecond.
    WakeAt(u64),
}

pub struct ThreadInspection {
    pub work: ThreadWork,
    pub alarm: Option<AlarmRecord>,
}

pub struct ScheduleChanges {
    pub added: Vec<ScopeId>,
    pub removed: Vec<ScopeSlot>,
}

pub struct NodeConfig {
    pub lease: NonZeroU64,
    pub reviewer_model: Option<String>,
    /// Selects the history read strategy for the native model window.
    pub context_read_mode: ContextReadMode,
}
impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            lease: NonZeroU64::new(15_000).unwrap(),
            reviewer_model: None,
            context_read_mode: ContextReadMode::default(),
        }
    }
}
pub struct WorkspaceTools {
    pub executor: ExecutorHandle,
    pub unrestricted_executor: Option<ExecutorHandle>,
    pub directory: Option<PathBuf>,
    pub host: DeviceId,
    pub remote_host: Option<DeviceId>,
    pub sandbox: Sandbox,
}

/// A host's blocking copy from one checkout into an empty staging directory.
/// The runtime verifies the copied tree before publishing a relocation intent.
pub type WorkspaceCopier = fn(&Path, &Path) -> Result<()>;

/// An embedder supplies execution capabilities. The runtime has no OS sandbox host.
pub trait ExecutionHost {
    fn workspace<'a>(
        &'a self,
        profile: &'a LocalProfile,
        metadata: &'a ThreadMeta,
        prepared: Option<&'a Path>,
    ) -> LocalFuture<'a, WorkspaceTools>;

    fn workspace_copier(&self) -> Option<WorkspaceCopier> {
        None
    }

    fn register<'a>(
        &'a self,
        _profile: Rc<LocalProfile>,
        _metadata: &'a ThreadMeta,
        _registrar: &'a mut Registrar,
    ) -> LocalFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn turn_interceptor(&self) -> Option<Box<dyn TurnInterceptor>> {
        None
    }

    fn supports_external_harnesses(&self) -> bool {
        false
    }

    fn harness<'a>(
        &'a self,
        _profile: &'a LocalProfile,
        _metadata: &'a ThreadMeta,
        _descriptor: &'a HarnessInstanceDescriptor,
    ) -> LocalFuture<'a, Rc<dyn HarnessHost>> {
        Box::pin(async { Err("this host cannot run the bound driver".into()) })
    }
}
pub struct Node {
    profile: Rc<LocalProfile>,
    config: NodeConfig,
    streams: RefCell<BTreeMap<String, LiveEventBus>>,
    turns: RefCell<BTreeMap<String, Weak<Mutex<()>>>>,
    sessions: sessions::Sessions,
    pending_proposals: RefCell<BTreeSet<ScopeId>>,
    secret_grants: Rc<SecretGrants>,
    hub: Option<crate::HubClient>,
    host: Rc<dyn ExecutionHost>,
    models: Option<Arc<Models>>,
    builtin_catalogue: tokio::sync::OnceCell<Vec<octoii_ai::catalogue::Model>>,
    supervisor: Rc<dyn ProcessSupervisor>,
    metrics: Option<ObservedMetrics>,
}
impl Node {
    pub fn new(profile: LocalProfile, config: NodeConfig, host: Rc<dyn ExecutionHost>) -> Self {
        let sessions = sessions::Sessions::new(profile.clock().now_ms());
        Self {
            profile: Rc::new(profile),
            config,
            streams: RefCell::default(),
            turns: RefCell::default(),
            sessions,
            pending_proposals: RefCell::default(),
            secret_grants: Rc::default(),
            hub: None,
            host,
            models: None,
            builtin_catalogue: tokio::sync::OnceCell::new(),
            supervisor: Rc::new(GracefulDrain::default()),
            metrics: None,
        }
    }
    pub fn with_process_supervisor(mut self, supervisor: Rc<dyn ProcessSupervisor>) -> Self {
        self.supervisor = supervisor;
        self
    }

    pub fn with_observer(mut self, observer: &impl RuntimeObserver) -> Self {
        self.metrics = Some(ObservedMetrics(observer.metrics()));
        self
    }
    pub fn with_models(mut self, models: Arc<Models>) -> Self {
        self.models = Some(models);
        self
    }
    pub fn with_hub(mut self, hub: crate::HubClient) -> Self {
        self.hub = Some(hub);
        self
    }
    pub fn profile(&self) -> &LocalProfile {
        &self.profile
    }

    pub async fn open_builtin_model(&self) -> Result<crate::BuiltinModel> {
        crate::BuiltinModel::open(&self.profile, self.models.as_ref(), &self.builtin_catalogue)
            .await
    }

    pub(crate) fn profile_handle(&self) -> Rc<LocalProfile> {
        self.profile.clone()
    }

    pub(crate) fn hub_client(&self) -> Option<&crate::HubClient> {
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

    pub(crate) fn turn_gate(&self, thread: &str) -> Arc<Mutex<()>> {
        let mut turns = self.turns.borrow_mut();
        if let Some(gate) = turns.get(thread).and_then(Weak::upgrade) {
            return gate;
        }
        turns.retain(|_, gate| gate.strong_count() != 0);
        let gate = Arc::new(Mutex::new(()));
        turns.insert(thread.into(), Arc::downgrade(&gate));
        gate
    }
    pub(crate) async fn open_thread(&self, thread: &str) -> Result<OpenThread> {
        self.open_summary(self.profile.thread(thread).await?).await
    }

    async fn open_summary(&self, summary: ThreadSummary) -> Result<OpenThread> {
        let scope = Rc::new(
            self.profile
                .execution_scope(summary.scope_id, self.hub.as_ref())?,
        );
        let live = self.live(&summary.id);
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
                .upload_effect_blobs(scope, hub, vec![blob.0])
                .await?;
        }
        Ok(())
    }
    #[cfg(test)]
    pub(crate) async fn thread_session<'a>(
        &self,
        thread: &'a OpenThread,
    ) -> Result<crate::session::ThreadSession<'a>> {
        let mut session =
            crate::session::ThreadSession::new(thread, self.profile.clock(), self.config.lease);
        session
            .prepare(self, self.config.reviewer_model.clone())
            .await?;
        Ok(session)
    }

    pub(crate) async fn prepare_resources(
        &self,
        thread: &OpenThread,
        metadata: ThreadMeta,
        reviewer: Option<String>,
    ) -> Result<(AgentMachine, ThreadRunner)> {
        let driver: Rc<dyn StepDriver> = match &metadata.driver_binding {
            DriverBinding::OctoiiNative => Rc::new(OctoiiNative),
            DriverBinding::External { instance, .. } => {
                if instance.host != self.profile.device_id() || metadata.workspace_id.is_none() {
                    return Err(Error::InvalidService(
                        "external execution requires its owning host and registered workspace",
                    ));
                }
                let descriptor: HarnessInstanceDescriptor = self
                    .profile
                    .catalog_value(harness_instance_key(instance))
                    .await?
                    .filter(|descriptor: &HarnessInstanceDescriptor| {
                        descriptor.identity == *instance
                    })
                    .ok_or(Error::InvalidService(
                        "external account instance is unavailable",
                    ))?;
                Rc::new(ExternalDriver::new(
                    self.host
                        .harness(&self.profile, &metadata, &descriptor)
                        .await
                        .map_err(Error::Extension)?,
                    &descriptor,
                ))
            }
        };
        let mut registrar = Registrar::default();
        self.host
            .register(Rc::clone(&self.profile), &metadata, &mut registrar)
            .await
            .map_err(Error::Extension)?;
        let binding = match &metadata.workspace_id {
            Some(id) => Some(self.profile.workspace_checkout(id).await?),
            None => None,
        };
        let prepared = if let (Some(id), Some((host, _))) = (&metadata.workspace_id, &binding)
            && *host == self.profile.device_id()
        {
            let root = self.profile.workspace_root(id).await?;
            Some(
                registrar
                    .prepare_workspace(&metadata.thread_id, &root)
                    .await
                    .map_err(Error::Extension)?,
            )
        } else {
            None
        };
        let workspace = self
            .host
            .workspace(&self.profile, &metadata, prepared.as_deref())
            .await
            .map_err(Error::Extension)?;
        if let (Some(id), Some((host, _))) = (&metadata.workspace_id, &binding)
            && *host != workspace.host
        {
            return Err(Error::WorkspaceBindingChanged(id.clone()));
        }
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
            Rc::new(ToolScope {
                scope: Rc::clone(&thread.scope),
                load: Some(self.blob_loader(thread.scope.id())),
            }),
            Rc::new(move || clock.now_ms()),
        )
        .with_memory(Rc::new(crate::memory::ProfileMemory(Rc::clone(
            &self.profile,
        ))))
        .with_live(thread.live.clone())
        .with_thread_host(Rc::new(crate::threads::ProfileThreads::new(
            Rc::clone(&self.profile),
            thread.scope.id(),
            metadata.clone(),
            Some(Rc::clone(&self.host)),
        )))
        .with_workspace_host(Rc::new(crate::workspace_tools::ProfileWorkspaces::new(
            Rc::clone(&self.profile),
            metadata.workspace_id.clone(),
            self.host.workspace_copier(),
        )))
        .with_secret_host(Rc::new(ProfileSecrets::new(
            Rc::clone(&self.profile),
            Rc::clone(&self.secret_grants),
            thread.scope.id(),
            &metadata.driver_binding,
            self.hub.clone(),
        )));
        let tools = if let Some(executor) = workspace.unrestricted_executor {
            tools.with_unrestricted_executor(executor)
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
            .tools()
            .map(|tool| {
                let tool = Rc::clone(tool);
                let declaration = tool.declaration();
                let selector = tool.placement().selector(metadata.workspace_id.as_deref());
                (
                    declaration.name.clone(),
                    AgentToolPolicy {
                        selector,
                        access: tool.access(),
                        invocation: declaration.invocation,
                        exposure: declaration.exposure,
                        effect: Rc::new(move |args| tool.effect(args)),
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
            workspace_checkout: binding.map(|(_, checkout)| checkout),
            remote_host,
            blobs: tools.blob_stager(),
            script_residency: tools.script_residency(),
            registrar: Rc::new(registrar),
            live: thread.live.clone(),
            hub: self.hub.clone(),
            models: self.models.clone(),
            openrouter_catalogue: Rc::default(),
            reviewer,
            context_read_mode: self.config.context_read_mode,
            driver,
        };
        let approvals_profile = Rc::clone(&self.profile);
        let scope = thread.scope.id();
        let host_policy = self.host.turn_interceptor();
        let policy = if remote_host.is_some() {
            Some(Box::new(RemoteCommandPolicy(host_policy)) as Box<dyn TurnInterceptor>)
        } else {
            host_policy
        };
        Ok((
            AgentMachine::new(scope, self.profile.clock(), policies)
                .with_permissions(bounds, grants)
                .with_turn_interceptor(policy)
                .with_approval_authorizer(move |signer| {
                    crate::approval::authorize_signer(&approvals_profile, scope, signer)
                }),
            runner,
        ))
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
    pub async fn inspect_scheduled_thread(&self, scope: ScopeId) -> Result<ThreadInspection> {
        let inspection = self.inspect_thread_work(scope).await?;
        let now = self.profile.clock().now_ms();
        let ready_at = self.ready_at(scope, &inspection, now);
        let work = if ready_at.is_some_and(|at| at <= now)
            && inspection
                .lease
                .is_some_and(|lease| lease.owner == self.profile.device_id())
            && self
                .turns
                .borrow()
                .get(&hex::encode(scope.0))
                .and_then(Weak::upgrade)
                .is_some_and(|gate| gate.try_lock().is_err())
        {
            // Queue a recheck behind the turn, which may still be publishing its epoch.
            ThreadWork::Ready
        } else {
            self.worker_demand(scope, &inspection, self.sessions.epoch(scope))
        };
        Ok(ThreadInspection {
            work,
            alarm: inspection.alarm,
        })
    }

    async fn inspect_thread_work(&self, scope: ScopeId) -> Result<WorkInspection> {
        let scope = self.profile.scope(scope)?;
        let now = self.profile.clock().now_ms();
        match &self.metrics {
            Some(metrics) => inspect_work(&scope, now, metrics).await,
            None => inspect_work(&scope, now, &NoopMetrics).await,
        }
    }

    fn ready_at(&self, scope: ScopeId, work: &WorkInspection, now: u64) -> Option<u64> {
        if self.pending_proposals.borrow().contains(&scope) {
            Some(now)
        } else {
            work.ready_at
        }
    }

    fn worker_demand(
        &self,
        scope: ScopeId,
        work: &WorkInspection,
        held_epoch: Option<u64>,
    ) -> ThreadWork {
        let now = self.profile.clock().now_ms();
        let Some(at) = self.ready_at(scope, work, now) else {
            return ThreadWork::Idle;
        };
        let at = match work.lease {
            Some(lease)
                if lease.owner != self.profile.device_id() || Some(lease.epoch) != held_epoch =>
            {
                at.max(lease.expires_at.physical_ms)
            }
            _ => at,
        };
        if at <= now {
            ThreadWork::Ready
        } else {
            ThreadWork::WakeAt(at)
        }
    }

    pub async fn sync_now(&self) -> Result<()> {
        let hub = self.hub.as_ref().ok_or(Error::MissingSyncEndpoint)?;
        self.sync_with(hub).await
    }

    pub async fn sync_with(&self, client: &crate::HubClient) -> Result<()> {
        self.sync_configuration(self.profile.sync(client)).await
    }

    pub async fn run_hub_gc_maintenance(&self) {
        match &self.hub {
            Some(hub) => crate::hub::run_maintenance(&self.profile, hub).await,
            None => std::future::pending().await,
        }
    }

    pub async fn sync_peer(&self, device: DeviceId, config: PeerTunnelConfig) -> Result<()> {
        self.sync_configuration(self.profile.sync_peer(device, config))
            .await
    }

    async fn sync_configuration(&self, sync: impl Future<Output = Result<()>>) -> Result<()> {
        let before = self.profile.catalog().reader().snapshot().await?;
        let secrets_before = self
            .profile
            .secrets()?
            .reader()
            .snapshot()
            .await?
            .ref_hash();
        let synced = sync.await;
        let refreshed = async {
            let secrets = self.profile.secrets()?;
            if secrets_before != secrets.reader().snapshot().await?.ref_hash() {
                self.sessions.invalidate(None);
                return Ok(());
            }
            let catalog = self.profile.catalog();
            let after = catalog.reader().snapshot().await?;
            let mcp = mcp_key("");
            let workspaces = workspace_key("");
            for change in catalog.reader().diff(&before, &after).await? {
                let key = change.key();
                if key.starts_with(&mcp) {
                    self.sessions.invalidate(None);
                    break;
                }
                if let Some(id) = key.strip_prefix(workspaces.as_ref())
                    && let Ok(id) = std::str::from_utf8(id)
                {
                    self.sessions.invalidate(Some(id));
                }
            }
            Ok(())
        }
        .await;
        synced.and(refreshed)
    }

    /// Synchronize the mirror and return scopes whose detached proposal status changed.
    /// `None` indicates that no hub is configured.
    pub async fn sync_for_scheduler(&self) -> Result<Option<BTreeSet<ScopeId>>> {
        let Some(hub) = &self.hub else {
            return Ok(None);
        };
        let mut pending = BTreeSet::new();
        self.sync_with(hub).await?;
        for thread in self.profile.threads().await? {
            if thread.archived {
                continue;
            }
            let scope = self.profile.scope(thread.scope_id)?;
            if self.profile.has_unmerged_proposals(&scope, hub).await? {
                pending.insert(thread.scope_id);
            }
        }
        let mut known = self.pending_proposals.borrow_mut();
        let changed = known.symmetric_difference(&pending).copied().collect();
        *known = pending;
        Ok(Some(changed))
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
pub(crate) mod tests {
    use super::*;
    use bytes::Bytes;
    use octoii_ai::{
        drivers,
        models::{Host, Provider},
    };
    use octoii_client::{NewThread, TurnOutcome};
    use octoii_core::{
        agent::{
            AgentPhase, ApprovalDecision, InboxItem, MessagePart, ScriptCheckpoint, ThreadEvent,
            UserMessage, script_key,
        },
        llm::{Credential, CredentialStore, Credentials, MockTransport, Transport},
        permissions::Mode,
        schema::decode,
    };
    use octoii_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox};
    use serde_json::json;
    use siphon_db::BlobStore;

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
                    sandbox: self.sandbox,
                })
            })
        }
    }

    struct ApprovalProbe;

    impl octoii_core::extension::Extension for ApprovalProbe {
        fn name(&self) -> &str {
            "approval_probe"
        }

        fn title(&self) -> &str {
            "Approval probe"
        }

        fn description(&self) -> &str {
            "Return a receipt after approval"
        }

        fn build(
            self: Box<Self>,
            registrar: &mut octoii_core::extension::ExtensionRegistrar<'_>,
        ) -> std::result::Result<(), String> {
            registrar.tool(Rc::<Self>::from(self))
        }
    }

    impl octoii_core::extension::Tool for ApprovalProbe {
        fn placement(&self) -> octoii_core::extension::ToolPlacement {
            octoii_core::extension::ToolPlacement::Local
        }

        fn declaration(&self) -> octoii_core::declarations::ToolDeclaration {
            use octoii_core::declarations::{
                ToolDeclaration, ToolExposure, ToolInvocation, ToolSource,
            };
            ToolDeclaration {
                name: "approval_probe.receipt".into(),
                description: "Return a receipt after approval".into(),
                input_schema: json!({"type":"object","properties":{}}),
                output_schema: json!({"type":"object","properties":{"receipt":{"type":"string"}}}),
                exposure: ToolExposure::Platform,
                invocation: ToolInvocation::Script,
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
            _: octoii_core::proc_kernel::DispatchId,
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
            Box::pin(async { registrar.extension(Box::new(Self)) })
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
    async fn detached_approval_wakes_a_peer_and_requires_fresh_approval_after_lease_handoff() {
        use crate::hub::tests::{TestHub, serve_sync_tcp};
        use octoii_core::agent::ApprovalIntent;
        use std::time::Duration;
        use tokio::net::TcpListener;

        let root = tempfile::tempdir().unwrap();
        let (owner_models, _, references) = models(vec![response(call(
            "execute",
            "handoff",
            json!({"code":format!(
                "{}return (await tools.approval_probe.receipt({{}})).receipt;", " ".repeat(30_000)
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
        let hub = TestHub::provision(&owner).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = crate::HubClient::tcp(listener.local_addr().unwrap());
        let exercise = async {
            owner.sync(&client).await.unwrap();
            let owner = Rc::new(
                Node::new(
                    owner,
                    NodeConfig {
                        lease: NonZeroU64::new(10_000).unwrap(),
                        reviewer_model: None,
                        ..NodeConfig::default()
                    },
                    Rc::new(ApprovalProbe),
                )
                .with_hub(client.clone())
                .with_models(owner_models),
            );
            let result = Box::pin(owner.submit(
                &thread.id,
                message(owner.profile().device_id(), "pause after reaching approval"),
            ))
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
            let peer = Rc::new(
                Node::new(peer, NodeConfig::default(), Rc::new(ApprovalProbe))
                    .with_hub(client.clone())
                    .with_models(peer_models),
            );
            Box::pin(peer.sync_for_scheduler()).await.unwrap();
            assert_eq!(
                peer.inspect_scheduled_thread(thread.scope_id)
                    .await
                    .unwrap()
                    .work,
                ThreadWork::Idle
            );

            let intent =
                ApprovalIntent::respond(&approval, ApprovalDecision::Approve, None).unwrap();
            let sender = Rc::new(Node::new(
                sender,
                NodeConfig::default(),
                Rc::new(ApprovalProbe),
            ));
            assert!(matches!(
                Box::pin(sender.resolve_approval(&thread.id, intent.clone(), None, None))
                    .await
                    .unwrap(),
                TurnOutcome::Queued
            ));
            sender.profile().sync(&client).await.unwrap();
            tokio::time::pause();
            tokio::time::advance(Duration::from_millis(
                deadline.saturating_sub(peer.profile().clock().now_ms()) + 5,
            ))
            .await;
            tokio::time::resume();
            Box::pin(peer.sync_for_scheduler()).await.unwrap();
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
            assert!(
                blobs
                    .read_range(&siphon_db::BlobCap(checkpoint.source.clone()), 0, 1)
                    .await
                    .is_err()
            );
            assert!(
                blobs
                    .read_range(&siphon_db::BlobCap(checkpoint.catalog.clone()), 0, 1)
                    .await
                    .is_err()
            );
            assert_eq!(
                peer.inspect_scheduled_thread(thread.scope_id)
                    .await
                    .unwrap()
                    .work,
                ThreadWork::Ready
            );
            Box::pin(peer.run_pending_thread(&thread.id)).await.unwrap();
            assert_eq!(
                state(&peer_scope)
                    .await
                    .unwrap()
                    .pending_approval
                    .unwrap()
                    .id,
                approval.id
            );
            Box::pin(peer.resolve_approval(&thread.id, intent, None, None))
                .await
                .unwrap();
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
            peer.close_sessions().await;
            owner.close_sessions().await;
        };
        tokio::task::LocalSet::new().run_until(Box::pin(async {
            tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(20), exercise) => result.unwrap(),
                result = serve_sync_tcp(listener, &hub) => panic!("hub stopped: {result:?}"),
            }
        })).await;
    }
}
