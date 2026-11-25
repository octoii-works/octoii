use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use bytes::Bytes;
use octoii_core::agent::{
    AgentMachine, AgentToolPolicy, ApprovalPolicy, InboxItem, LLM_EFFECT_KIND, LlmTurnInput,
    MessagePart, TOOL_EFFECT_PREFIX, ThreadEvent, ToolEffectInput, drain_inbox, read_timeline,
    submit_inbox,
};
use octoii_core::catalog::{
    DeviceCapability, ProviderConfig, ProviderProtocol, ThreadSummary, provider_key,
};
use octoii_core::llm::{
    AnthropicProvider, LlmMessage, LlmProvider, LlmRequest, OpenAiApi, OpenAiProvider,
};
use octoii_core::routing::{CapabilityRouter, DeviceSelector};
use octoii_core::schema::{Audience, META, ThreadMeta, decode, encode};
use octoii_core::stream::{LiveEvent, LiveEventBus};
use octoii_core::view::ViewEvidence;
use octoii_edge::EdgeSyncClient;
use octoii_tools::{ToolRuntime, declarations};
use siphon_durable::{
    Clock, DurableEngine, DurableError, EffectId, EffectRunner, RoutedSignal, SignalRouter, Step,
};
use siphon_store::{DeviceId, DynRefStore, PackStore, PersonalMembership, RefStore, ScopeId};
use siphon_tokio::{TokioClock, TokioWorkPool};
use tokio::task::{JoinSet, LocalSet};

use crate::{
    Error, LocalProfile, Result,
    coordination::ExecutionScope,
    membership::ScopeVerifier,
    observer::GitHubObserver,
    workspace_executor::{WorkspaceExecutor, WorkspaceTools},
};

pub struct NodeConfig {
    pub lease: NonZeroU64,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            lease: NonZeroU64::new(15_000).expect("positive lease time"),
        }
    }
}

pub enum ChatOutcome {
    Queued,
    Complete(Vec<(u64, ThreadEvent)>),
}

pub struct Node {
    profile: Rc<LocalProfile>,
    config: NodeConfig,
    live: LiveEventBus,
    hub: Option<EdgeSyncClient>,
}

impl Node {
    pub fn new(profile: LocalProfile, config: NodeConfig) -> Self {
        Self {
            profile: Rc::new(profile),
            config,
            hub: None,
            live: LiveEventBus::new(NonZeroUsize::new(256).expect("positive event capacity")),
        }
    }

    pub fn with_hub(mut self, hub: EdgeSyncClient) -> Self {
        self.hub = Some(hub);
        self
    }

    fn execution_scope(&self, scope: ScopeId) -> Result<ExecutionScope> {
        self.profile.execution_scope(scope, self.hub.as_ref())
    }

    pub fn profile(&self) -> &LocalProfile {
        &self.profile
    }

    pub fn live(&self) -> &LiveEventBus {
        &self.live
    }

    pub async fn open_chat(&self, thread: &str) -> Result<ChatThread> {
        let summary = self.profile.thread(thread).await?;
        let scope = self.execution_scope(summary.scope_id)?;
        Ok(ChatThread { scope, summary })
    }

    pub async fn chat_session<'a>(&'a self, thread: &'a ChatThread) -> Result<ChatSession<'a>> {
        let execution = ThreadExecution::new(self, &thread.scope, &thread.summary).await?;
        Ok(ChatSession {
            execution,
            signals: PendingSignals::default(),
        })
    }

    pub async fn chat(&self, thread: &str, item: InboxItem) -> Result<ChatOutcome> {
        let thread = self.open_chat(thread).await?;
        let mut session = self.chat_session(&thread).await?;
        session.submit(item).await
    }

    pub async fn queue(&self, thread: &str, item: InboxItem) -> Result<()> {
        let summary = self.profile.thread(thread).await?;
        if self.hub.is_some() {
            let scope = self.execution_scope(summary.scope_id)?;
            self.queue_on(&scope, item).await
        } else {
            let scope = self.profile.scope(summary.scope_id)?;
            self.queue_on(&scope, item).await
        }
    }

    async fn queue_on(&self, scope: &ExecutionScope<impl RefStore>, item: InboxItem) -> Result<()> {
        let snapshot = scope.snapshot().await?;
        if let Some(lease) = snapshot.head().and_then(|head| head.lease)
            && lease.owner == self.profile.device_id()
            && self.profile.timestamp() >= lease.expires_at
        {
            if self.hub.is_none() {
                self.profile.require_local_execution_authority(scope.id())?;
            }
            let mut engine = DurableEngine::new(
                scope,
                AgentMachine::default(),
                self.profile.clock(),
                QueueOnly,
                self.config.lease,
            );
            if engine.acquire().await?.is_none() {
                return Err(DurableError::LeaseUnavailable.into());
            }
        }
        submit_inbox(scope, self.profile.timestamp(), &item).await?;
        Ok(())
    }

    /// Run one worker per registered thread, each with its own Siphon engine.
    pub async fn run(self: Rc<Self>) -> Result<()> {
        LocalSet::new().run_until(self.serve(None)).await
    }

    pub async fn run_with_webhooks(self: Rc<Self>, inbox: crate::WebhookInbox) -> Result<()> {
        LocalSet::new().run_until(self.serve(Some(inbox))).await
    }

    async fn serve(self: Rc<Self>, mut webhooks: Option<crate::WebhookInbox>) -> Result<()> {
        let mut running = BTreeSet::new();
        let mut workers = JoinSet::new();
        let signals = Rc::new(PendingSignals::default());
        let mut refresh = tokio::time::interval(Duration::from_secs(1));
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = refresh.tick() => {
                    for summary in self.profile.threads().await? {
                        if summary.archived || !running.insert(summary.scope_id) {
                            continue;
                        }
                        let node = Rc::clone(&self);
                        let signals = Rc::clone(&signals);
                        workers.spawn_local(async move {
                            let result = node.work(&summary, &signals).await;
                            (summary.scope_id, result)
                        });
                    }
                }
                request = crate::webhook::next(&mut webhooks) => {
                    let Some(request) = request else {
                        webhooks = None;
                        continue;
                    };
                    let accepted = self.deliver_webhook(&signals, request.event).await;
                    if let Err(error) = &accepted {
                        tracing::warn!(%error, "webhook delivery failed");
                    }
                    let _ = request.accepted.send(accepted.is_ok());
                }
                Some(completed) = workers.join_next(), if !workers.is_empty() => {
                    let (id, result) = completed.map_err(std::io::Error::other)?;
                    running.remove(&id);
                    if let Err(error) = result {
                        tracing::warn!(scope = ?id, %error, "thread execution stopped");
                    }
                }
            }
        }
    }

    async fn deliver_webhook(
        &self,
        router: &PendingSignals,
        event: serde_json::Value,
    ) -> Result<()> {
        let mut pending = crate::webhook::matched_signals(&self.profile, event).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !pending.is_empty() {
            let mut retry = Vec::new();
            for signal in pending {
                match router.send(signal.clone()).await {
                    Ok(()) => {}
                    Err(DurableError::LeaseUnavailable) => retry.push(signal),
                    Err(error) => return Err(error.into()),
                }
            }
            pending = retry;
            if !pending.is_empty() {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    for signal in pending {
                        router.discard(&signal);
                    }
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "webhook destination did not acknowledge the Siphon signal",
                    )
                    .into());
                }
                tokio::time::sleep_until((now + Duration::from_secs(1)).min(deadline)).await;
            }
        }
        Ok(())
    }

    async fn work(&self, summary: &ThreadSummary, signals: &PendingSignals) -> Result<()> {
        let scope = self.execution_scope(summary.scope_id)?;
        let mut execution = ThreadExecution::new(self, &scope, summary).await?;
        match execution
            .runner
            .provider(&execution.runner.metadata.model)
            .await
        {
            Ok(_) => {}
            Err(Error::MissingProvider(_)) => return Ok(()),
            Err(error) => return Err(error),
        }
        if execution.engine.acquire().await?.is_none() {
            return Ok(());
        }
        let observer = GitHubObserver::new()?;
        let mut poll_at = tokio::time::Instant::now();
        loop {
            if execution.step(signals).await? == Step::Idle {
                if tokio::time::Instant::now() >= poll_at {
                    let budget = Duration::from_millis(self.config.lease.get() / 4);
                    match tokio::time::timeout(budget, observer.poll(&self.profile, &scope)).await {
                        Ok(Ok(ready)) => {
                            for signal in ready {
                                execution.engine.accept_signal(signal).await?;
                            }
                        }
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "watch observer stopped this pass")
                        }
                        Err(_) => tracing::warn!("watch observer reached its time budget"),
                    }
                    poll_at = tokio::time::Instant::now() + Duration::from_secs(30);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

pub struct ChatThread {
    scope: ExecutionScope,
    summary: ThreadSummary,
}

pub struct ChatSession<'a> {
    execution: ThreadExecution<'a>,
    signals: PendingSignals,
}

impl ChatSession<'_> {
    pub async fn submit(&mut self, item: InboxItem) -> Result<ChatOutcome> {
        let execution = &mut self.execution;
        let profile = &execution.node.profile;
        let scope = execution.scope;
        match execution
            .runner
            .provider(&execution.runner.metadata.model)
            .await
        {
            Ok(_) => {}
            Err(Error::MissingProvider(_)) => {
                execution.node.queue(execution.thread, item).await?;
                return Ok(ChatOutcome::Queued);
            }
            Err(error) => return Err(error),
        }
        let snapshot = scope.snapshot().await?;
        let previous = read_timeline(scope, &snapshot)
            .await?
            .last()
            .map(|(seq, _)| *seq);
        if execution.engine.acquire().await?.is_none() {
            let snapshot = scope.snapshot().await?;
            let Some(lease) = snapshot.head().and_then(|head| head.lease) else {
                return Err(DurableError::LeaseUnavailable.into());
            };
            if lease.owner != profile.device_id() {
                return Err(DurableError::LeaseUnavailable.into());
            }
            profile
                .clock()
                .sleep_until(lease.expires_at.physical_ms)
                .await;
            if execution.engine.acquire().await?.is_none() {
                return Err(DurableError::LeaseUnavailable.into());
            }
        }
        submit_inbox(scope, profile.timestamp(), &item).await?;
        while execution.step(&self.signals).await? != Step::Idle {}
        let later = read_timeline(scope, &scope.snapshot().await?)
            .await?
            .into_iter()
            .filter(|(seq, _)| previous.is_none_or(|last| *seq > last))
            .collect();
        Ok(ChatOutcome::Complete(later))
    }
}

type Engine<'a> = DurableEngine<
    'a,
    std::sync::Arc<PackStore>,
    DynRefStore,
    ScopeVerifier,
    PersonalMembership,
    TokioWorkPool,
    AgentMachine,
    TokioClock,
    ThreadRunner<'a>,
>;

struct ThreadExecution<'a> {
    node: &'a Node,
    scope: &'a ExecutionScope,
    thread: &'a str,
    engine: Engine<'a>,
    runner: ThreadRunner<'a>,
}

impl<'a> ThreadExecution<'a> {
    async fn new(
        node: &'a Node,
        scope: &'a ExecutionScope,
        summary: &'a ThreadSummary,
    ) -> Result<Self> {
        let snapshot = scope.snapshot().await?;
        let metadata: ThreadMeta = decode(
            scope
                .get(&snapshot, META)
                .await?
                .ok_or_else(|| Error::UnknownThread(summary.id.clone()))?
                .as_ref(),
        )?;
        let workspace =
            WorkspaceTools::resolve(&node.profile, metadata.workspace_id.as_deref()).await?;
        let tools = ToolRuntime::new(workspace.executor, workspace.directory.clone());
        let tools = match workspace.shell_capture {
            Some(capture) => tools.with_shell_capture(capture)?,
            None => tools,
        };
        let tools = match metadata.audience {
            Audience::Explorer => tools,
            Audience::Root | Audience::Working => {
                crate::services::configure_tools(&node.profile, tools).await?
            }
        }
        .with_thread_host(Rc::new(crate::threads::ProfileThreads::new(
            Rc::clone(&node.profile),
            scope.id(),
            metadata.clone(),
        )));
        let policies = declarations()
            .into_iter()
            .map(|tool| {
                let policy = tool_policy(&tool.name, metadata.workspace_id.as_deref());
                (tool.name, policy)
            })
            .collect();
        let runner = ThreadRunner {
            node,
            scope,
            metadata,
            tools: Rc::new(tools),
            workspace_host: workspace.host,
            workspace_root: workspace.directory,
            remote_host: workspace.remote_host,
        };
        let engine = DurableEngine::new(
            scope,
            AgentMachine::new(policies),
            node.profile.clock(),
            runner.clone(),
            node.config.lease,
        );
        Ok(Self {
            node,
            scope,
            thread: &summary.id,
            engine,
            runner,
        })
    }

    async fn step(&mut self, signals: &PendingSignals) -> Result<Step> {
        let snapshot = self.scope.snapshot().await?;
        let Some(lease) = snapshot.head().and_then(|head| head.lease) else {
            return Err(DurableError::LeaseUnavailable.into());
        };
        let renew_at = lease
            .expires_at
            .physical_ms
            .saturating_sub(self.node.config.lease.get() / 2);
        if self.node.profile.clock().now_ms() >= renew_at {
            self.engine.renew().await?;
        }
        let incoming = signals.for_scope(self.scope.id());
        for signal in incoming {
            let id = signal.id.0;
            self.engine.accept_signal(signal).await?;
            signals.delivered(self.scope.id(), id);
        }
        match self.engine.flush_signals(signals).await {
            Ok(_) | Err(DurableError::LeaseUnavailable) => {}
            Err(error) => return Err(error.into()),
        }
        drain_inbox(self.scope, &mut self.engine).await?;
        let step = self.engine.step().await?;
        if step == Step::Effect {
            self.runner.tools.release_published_blobs();
        }
        if step != Step::Idle {
            self.node
                .profile
                .refresh_summary(self.thread, self.scope)
                .await?;
        }
        Ok(step)
    }
}

#[derive(Clone)]
struct ThreadRunner<'a> {
    node: &'a Node,
    scope: &'a ExecutionScope,
    metadata: ThreadMeta,
    tools: Rc<ToolRuntime<WorkspaceExecutor>>,
    workspace_host: DeviceId,
    workspace_root: Option<PathBuf>,
    remote_host: Option<DeviceId>,
}

impl ThreadRunner<'_> {
    async fn provider(&self, model: &str) -> Result<(Box<dyn LlmProvider>, String)> {
        let (name, model) = model.split_once(':').unwrap_or_else(|| {
            if model.starts_with("claude-") {
                ("anthropic", model)
            } else {
                ("openai", model)
            }
        });
        let profile = &self.node.profile;
        let config: ProviderConfig = match profile.catalog_value(provider_key(name)).await? {
            Some(config) => config,
            None if name == "openai" => ProviderConfig {
                endpoint: "https://api.openai.com/v1/responses".into(),
                secret: name.into(),
                protocol: ProviderProtocol::OpenAi(OpenAiApi::Responses),
            },
            None if name == "anthropic" => ProviderConfig {
                endpoint: "https://api.anthropic.com/v1/messages".into(),
                secret: name.into(),
                protocol: ProviderProtocol::Anthropic,
            },
            None => return Err(Error::MissingProvider(name.into())),
        };
        let record = profile
            .secret(&config.secret)
            .await?
            .ok_or_else(|| Error::MissingProvider(config.secret.clone()))?;
        let endpoint = reqwest::Url::parse(&config.endpoint).map_err(std::io::Error::other)?;
        let provider: Box<dyn LlmProvider> = match config.protocol {
            ProviderProtocol::OpenAi(api) => {
                Box::new(OpenAiProvider::new(endpoint, record.value, api)?)
            }
            ProviderProtocol::Anthropic => {
                Box::new(AnthropicProvider::new(endpoint, record.value)?)
            }
        };
        Ok((provider, model.into()))
    }

    async fn llm_effect(&self, payload: &[u8]) -> Result<Bytes> {
        let input: LlmTurnInput = decode(payload)?;
        let snapshot = self.scope.snapshot().await?;
        let timeline = read_timeline(self.scope, &snapshot).await?;
        let messages = provider_history(
            timeline
                .into_iter()
                .take_while(|(seq, _)| *seq <= input.through_seq)
                .map(|(_, event)| event),
        );
        let tools: Vec<_> = declarations()
            .into_iter()
            .filter(|tool| {
                input.audience != Audience::Explorer
                    || tool_policy(&tool.name, input.workspace_id.as_deref()).allowed_in_explorer
            })
            .chain(self.tools.mcp_declarations().iter().cloned())
            .collect();
        let (provider, model) = self.provider(&input.model).await?;
        self.node.live.publish(LiveEvent::TurnStateChanged {
            phase: "running_llm".into(),
        });
        let response = provider
            .complete_turn(
                LlmRequest {
                    model,
                    system: "You are Octoii, a local-first personal assistant.".into(),
                    messages,
                    tools,
                    max_output_tokens: 4_096,
                },
                &self.node.live,
            )
            .await;
        let phase = if response.is_ok() {
            "llm_finished"
        } else {
            "llm_failed"
        };
        self.node.live.publish(LiveEvent::TurnStateChanged {
            phase: phase.into(),
        });
        Ok(encode(&response?)?)
    }

    async fn tool_effect(&self, id: EffectId, payload: &[u8]) -> Result<Bytes> {
        let input: ToolEffectInput = decode(payload)?;
        self.require_tool_route(&input).await?;
        self.node.live.publish(LiveEvent::ToolProgress {
            call_id: input.call.id.clone(),
            message: input.call.name.clone(),
        });
        let output = self
            .tools
            .run(self.scope, id, input, self.node.profile.clock().now_ms())
            .await;
        if let Some(hub) = &self.node.hub {
            self.node
                .profile
                .upload_effect_blobs(self.scope, hub, self.tools.staged_blobs())
                .await?;
        }
        Ok(encode(&output)?)
    }

    async fn require_tool_route(&self, input: &ToolEffectInput) -> Result<()> {
        let profile = &self.node.profile;
        let local = profile.device_id();
        if input.workspace_id != self.metadata.workspace_id {
            return Err(Error::UnsupportedTarget);
        }
        let mut workspaces = BTreeMap::new();
        if let Some(workspace_id) = &self.metadata.workspace_id {
            let workspace = profile.workspace(workspace_id).await?;
            if workspace.host_device_id != self.workspace_host
                || Some(Path::new(&workspace.root_path)) != self.workspace_root.as_deref()
            {
                return Err(Error::WorkspaceBindingChanged(workspace.id));
            }
            if workspace.host_device_id != local {
                profile.require_workspace_host(&workspace)?;
            }
            workspaces.insert(workspace.id.clone(), workspace);
        }
        match input.selector {
            DeviceSelector::Local => return Ok(()),
            DeviceSelector::WorkspaceHost(_) => {}
            DeviceSelector::Capability(
                DeviceCapability::Sandbox | DeviceCapability::LinuxSandbox,
            ) => {}
            _ => return Err(Error::UnsupportedTarget),
        }
        let router = CapabilityRouter {
            local,
            online: self.remote_host.into_iter().collect(),
            devices: profile
                .devices()
                .await?
                .into_iter()
                .map(|device| (device.id, device))
                .collect(),
            workspaces,
        };
        if router.resolve(&input.selector)? != self.workspace_host {
            return Err(Error::UnsupportedTarget);
        }
        Ok(())
    }
}

struct QueueOnly;

impl EffectRunner for QueueOnly {
    async fn run(
        &self,
        _scope: ScopeId,
        _id: EffectId,
        _kind: Bytes,
        _payload: Bytes,
    ) -> std::result::Result<Bytes, Bytes> {
        Err(Bytes::from_static(
            b"queued inputs require an active execution session",
        ))
    }
}

impl EffectRunner for ThreadRunner<'_> {
    async fn run(
        &self,
        _scope: ScopeId,
        id: EffectId,
        kind: Bytes,
        payload: Bytes,
    ) -> std::result::Result<Bytes, Bytes> {
        let result = if kind.as_ref() == LLM_EFFECT_KIND {
            self.llm_effect(&payload).await
        } else if kind.starts_with(TOOL_EFFECT_PREFIX.as_bytes()) {
            self.tool_effect(id, &payload).await
        } else {
            Err(Error::UnsupportedTarget)
        };
        result.map_err(|error| Bytes::from(error.to_string()))
    }
}

fn tool_policy(name: &str, workspace: Option<&str>) -> AgentToolPolicy {
    let allowed_in_explorer = matches!(name, "read" | "glob" | "grep" | "web_fetch" | "view");
    let approval = if matches!(
        name,
        "write" | "edit" | "shell" | "terminal" | "execute" | "browser" | "mcp"
    ) {
        ApprovalPolicy::Required
    } else {
        ApprovalPolicy::Automatic
    };
    let selector = if matches!(
        name,
        "read" | "write" | "edit" | "glob" | "grep" | "shell" | "terminal"
    ) {
        workspace.map_or(DeviceSelector::Local, |id| {
            DeviceSelector::WorkspaceHost(id.into())
        })
    } else {
        DeviceSelector::Local
    };
    AgentToolPolicy {
        selector,
        approval,
        allowed_in_explorer,
    }
}

fn provider_message(event: ThreadEvent) -> Option<LlmMessage> {
    match event {
        ThreadEvent::UserMessage {
            parts, active_view, ..
        } => {
            let mut input = parts
                .into_iter()
                .map(|part| match part {
                    MessagePart::Text(text) => text,
                    MessagePart::ViewRef(reference) => {
                        let evidence = match reference.evidence {
                            ViewEvidence::Text { snippet } => snippet,
                            ViewEvidence::Snapshot { media_type, .. } => {
                                format!("Snapshot ({media_type})")
                            }
                        };
                        format!(
                            "View {} at {:?}\n{}\n{}",
                            reference.view_id,
                            reference.anchor,
                            evidence,
                            reference.note.unwrap_or_default()
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(active) = active_view {
                input.push_str(&format!("\nActive view {}", serde_json::json!(active)));
            }
            Some(LlmMessage::User(input))
        }
        ThreadEvent::AssistantTurn(response) => Some(LlmMessage::Assistant {
            text: response.text,
            tool_calls: response.tool_calls,
        }),
        ThreadEvent::ToolResult {
            call_id, output, ..
        } => Some(LlmMessage::Tool {
            call_id,
            output: output.to_string(),
        }),
        ThreadEvent::WatchTriggered {
            reason, payload, ..
        } => Some(LlmMessage::User(payload.map_or_else(
            || reason.clone(),
            |value| format!("{reason}\n{value}"),
        ))),
        ThreadEvent::ThreadSignal(payload) => Some(LlmMessage::User(payload.to_string())),
        ThreadEvent::InterruptNotice { summary, .. } => Some(LlmMessage::User(summary)),
        ThreadEvent::CompactionCheckpoint { summary, .. } => Some(LlmMessage::User(summary)),
        _ => None,
    }
}

fn provider_history(events: impl IntoIterator<Item = ThreadEvent>) -> Vec<LlmMessage> {
    let mut messages = Vec::new();
    let mut deferred = Vec::new();
    let mut pending = BTreeSet::new();
    for message in events.into_iter().filter_map(provider_message) {
        match &message {
            LlmMessage::Assistant { tool_calls, .. } => {
                pending.extend(tool_calls.iter().map(|call| call.id.clone()));
            }
            LlmMessage::Tool { call_id, .. } => {
                pending.remove(call_id);
            }
            LlmMessage::User(_) if !pending.is_empty() => {
                deferred.push(message);
                continue;
            }
            LlmMessage::User(_) => {}
        }
        messages.push(message);
        if pending.is_empty() {
            messages.append(&mut deferred);
        }
    }
    messages
}

#[derive(Default)]
struct PendingSignals {
    pending: RefCell<BTreeMap<(ScopeId, [u8; 16]), RoutedSignal>>,
    acknowledged: RefCell<BTreeSet<(ScopeId, [u8; 16])>>,
}

impl PendingSignals {
    fn for_scope(&self, scope: ScopeId) -> Vec<RoutedSignal> {
        self.pending
            .borrow()
            .values()
            .filter(|signal| signal.target == scope)
            .cloned()
            .collect()
    }

    fn delivered(&self, scope: ScopeId, id: [u8; 16]) {
        let key = (scope, id);
        if self.pending.borrow_mut().remove(&key).is_some() {
            self.acknowledged.borrow_mut().insert(key);
        }
    }

    fn discard(&self, signal: &RoutedSignal) {
        let key = (signal.target, signal.id.0);
        self.pending.borrow_mut().remove(&key);
        self.acknowledged.borrow_mut().remove(&key);
    }
}

impl SignalRouter for PendingSignals {
    async fn send(&self, signal: RoutedSignal) -> siphon_durable::Result<()> {
        let key = (signal.target, signal.id.0);
        if self.acknowledged.borrow_mut().remove(&key) {
            return Ok(());
        }
        self.pending.borrow_mut().entry(key).or_insert(signal);
        Err(DurableError::LeaseUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use octoii_core::agent::UserMessage;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn explorer_tool_exposure_excludes_execute() {
        assert!(!tool_policy("execute", None).allowed_in_explorer);
        assert!(tool_policy("read", None).allowed_in_explorer);
        assert_eq!(
            tool_policy("write", Some("work")).selector,
            DeviceSelector::WorkspaceHost("work".into())
        );
    }

    #[tokio::test]
    async fn live_chat_reuses_its_lease_and_persists_provider_answers() {
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        profile
            .set_provider(
                "mock",
                &ProviderConfig {
                    endpoint,
                    secret: "mock-token".into(),
                    protocol: ProviderProtocol::OpenAi(OpenAiApi::Responses),
                },
            )
            .await
            .unwrap();
        profile
            .set_secret("mock-token", "test-auth".into())
            .await
            .unwrap();
        profile
            .set_secret("unrelated-token", "never-send-me".into())
            .await
            .unwrap();
        let thread = profile
            .create_thread(crate::NewThread {
                title: "online chat".into(),
                model: "mock:test-model".into(),
                workspace: None,
            })
            .await
            .unwrap();
        let device = profile.device_id();
        let request = |text: &str| {
            InboxItem::SubmitMessage(UserMessage {
                parts: vec![MessagePart::Text(text.into())],
                active_view: None,
                sender_device: device,
            })
        };
        let server = tokio::spawn(async move {
            for expected in ["queued prompt", "follow-up"] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut content_length = 0;
                let mut authorization = false;
                loop {
                    let mut line = String::new();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    let normalized = line.trim().to_ascii_lowercase();
                    if normalized.is_empty() {
                        break;
                    }
                    if let Some(length) = normalized.strip_prefix("content-length: ") {
                        content_length = length.parse::<usize>().unwrap();
                    }
                    authorization |= normalized == "authorization: bearer test-auth";
                }
                let mut body = vec![0; content_length];
                socket.read_exact(&mut body).await.unwrap();
                let body = String::from_utf8(body).unwrap();
                assert!(authorization);
                assert!(body.contains("queued prompt"));
                assert!(body.contains(expected));
                assert!(body.contains("test-model"));
                assert!(!body.contains("never-send-me"));
                let response = concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"local answer\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
                );
                socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}", response.len()).as_bytes())
                .await.unwrap();
            }
        });
        let node = Node::new(profile, NodeConfig::default());
        let mut live = node.live().subscribe();
        let thread_scope = node.open_chat(&thread.id).await.unwrap();
        let mut session = Box::pin(node.chat_session(&thread_scope)).await.unwrap();
        let mut epoch = None;
        for prompt in ["queued prompt", "follow-up"] {
            let ChatOutcome::Complete(events) =
                Box::pin(session.submit(request(prompt))).await.unwrap()
            else {
                panic!("configured provider did not run");
            };
            let current = session.execution.engine.epoch().unwrap();
            assert_eq!(*epoch.get_or_insert(current), current);
            assert!(events.iter().any(|(_, event)| matches!(event, ThreadEvent::AssistantTurn(answer) if answer.text == "local answer")));
        }
        server.await.unwrap();
        assert_eq!(
            std::iter::from_fn(|| live.try_recv().ok())
                .filter(|event| *event == LiveEvent::TokenDelta("local answer".into()))
                .count(),
            2
        );
        drop(session);
        drop(thread_scope);
        drop(node);

        let profile = LocalProfile::open(directory.path()).unwrap();
        let history = profile.history(&thread.id).await.unwrap();
        assert!(
            matches!(&history.last().unwrap().1, ThreadEvent::AssistantTurn(answer) if answer.text == "local answer")
        );
    }

    #[tokio::test]
    async fn two_daemon_profiles_start_one_effect_through_the_shared_hub() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use octoii_core::memory::memory_scope_id;
        use octoii_edge::{SyncHubHandler, serve_sync_tcp};
        use siphon_store::{MemStore, PersonalVerifier};

        let owner_dir = tempfile::tempdir().unwrap();
        let member_dir = tempfile::tempdir().unwrap();
        let mut owner = LocalProfile::init(owner_dir.path()).await.unwrap();
        let authority = owner.authority_id();
        let authority_key = ed25519_dalek::VerifyingKey::from_bytes(&authority.0).unwrap();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        owner
            .set_provider(
                "lease-test",
                &ProviderConfig {
                    endpoint: format!("http://{}/responses", provider.local_addr().unwrap()),
                    secret: "lease-token".into(),
                    protocol: ProviderProtocol::OpenAi(OpenAiApi::Responses),
                },
            )
            .await
            .unwrap();
        owner
            .set_secret("lease-token", "fixture".into())
            .await
            .unwrap();
        let thread = owner
            .create_thread(crate::NewThread {
                title: "contended execution".into(),
                model: "lease-test:model".into(),
                workspace: None,
            })
            .await
            .unwrap();
        let request = LocalProfile::device_request(member_dir.path(), "member".into()).unwrap();
        let grant = owner.add_device(&request).await.unwrap();
        let member = LocalProfile::join(member_dir.path(), grant, authority)
            .await
            .unwrap();
        assert_ne!(owner.device_id(), member.device_id());
        let input = InboxItem::SubmitMessage(UserMessage {
            parts: vec![MessagePart::Text("Run once".into())],
            active_view: None,
            sender_device: owner.device_id(),
        });
        owner.enqueue(&thread.id, &input).await.unwrap();

        let mut verifier = PersonalVerifier::new(authority_key);
        for scope in [
            owner.catalog().id(),
            memory_scope_id(authority),
            thread.scope_id,
        ] {
            verifier
                .install_roster(owner.roster(scope).unwrap())
                .unwrap();
        }
        let hub = SyncHubHandler::new(MemStore::new(), verifier);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = EdgeSyncClient::tcp(listener.local_addr().unwrap());

        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let provider_task = tokio::spawn(async move {
            loop {
                let (socket, _) = provider.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    let field = line.trim().to_ascii_lowercase();
                    if field.is_empty() {
                        break;
                    }
                    if let Some(value) = field.strip_prefix("content-length: ") {
                        length = value.parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                assert!(str::from_utf8(&body).unwrap().contains("Run once"));
                counter.fetch_add(1, Ordering::SeqCst);
                let body = concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"only one\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
                );
                socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });

        let exercise = async {
            owner.sync(&client).await.unwrap();
            member.sync(&client).await.unwrap();
            let owner = Node::new(owner, NodeConfig::default()).with_hub(client.clone());
            let member = Node::new(member, NodeConfig::default()).with_hub(client);
            let left = owner.open_chat(&thread.id).await.unwrap();
            let right = member.open_chat(&thread.id).await.unwrap();
            let mut left = Box::pin(owner.chat_session(&left)).await.unwrap();
            let mut right = Box::pin(member.chat_session(&right)).await.unwrap();
            let (first, second) = tokio::join!(
                left.execution.engine.acquire(),
                right.execution.engine.acquire()
            );
            let (winner, loser) = match (first.unwrap(), second.unwrap()) {
                (Some(_), None) => (&mut left, &mut right),
                (None, Some(_)) => (&mut right, &mut left),
                outcome => panic!("expected exactly one lease holder, got {outcome:?}"),
            };
            while winner.execution.step(&winner.signals).await.unwrap() != Step::Idle {}
            assert!(matches!(
                loser.execution.step(&loser.signals).await,
                Err(Error::Durable(
                    DurableError::LeaseUnavailable | DurableError::EpochFenced
                ))
            ));
            let durable = winner.execution.scope.snapshot().await.unwrap();
            let timeline = read_timeline(winner.execution.scope, &durable)
                .await
                .unwrap();
            assert_eq!(
                timeline
                    .iter()
                    .filter(|(_, event)| matches!(event,
                        ThreadEvent::AssistantTurn(answer) if answer.text == "only one"
                    ))
                    .count(),
                1
            );
            assert_eq!(requests.load(Ordering::SeqCst), 1);
        };

        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(30), Box::pin(exercise)) => result.unwrap(),
            failure = Box::pin(serve_sync_tcp(listener, &hub)) => panic!("hub stopped: {failure:?}"),
        }
        provider_task.abort();
    }
}
