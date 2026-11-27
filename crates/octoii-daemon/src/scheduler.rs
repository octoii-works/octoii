//! Multi-thread leases and always-on observers belong to the host.
use crate::{
    HostExecution, LocalProfile, Result, TunnelServeConfig, WebhookInbox, ipc::IpcServer,
    observer::GitHubObserver,
};
use octoii_ai::models::Models;
use octoii_core::{catalog::ThreadSummary, stream::LiveEventBus};
use octoii_edge::EdgeSyncClient;
use octoii_runtime::{NodeConfig, hosting::Node, reactive::ReactiveStore};
use std::{collections::BTreeSet, future, rc::Rc, sync::Arc, time::Duration};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
    task::{JoinSet, LocalSet},
};

pub struct Daemon {
    node: Rc<Node>,
    peer_paths: ReactiveStore,
}

type Workers = JoinSet<(String, Result<()>)>;

impl Daemon {
    pub fn new(mut profile: LocalProfile, hub: Option<EdgeSyncClient>) -> Self {
        let peer_paths = ReactiveStore::default();
        profile.observe_peer_paths(peer_paths.clone());
        let mut node = Node::new(profile, NodeConfig::default(), Rc::new(HostExecution));
        if let Some(hub) = hub {
            node = node.with_hub(hub);
        }
        Self {
            node: Rc::new(node),
            peer_paths,
        }
    }

    pub fn with_models(self, models: Arc<Models>) -> Self {
        let node = Rc::into_inner(self.node).expect("daemon owns its node outside a run");
        Self {
            node: Rc::new(node.with_models(models)),
            peer_paths: self.peer_paths,
        }
    }

    pub fn profile(&self) -> &LocalProfile {
        self.node.profile()
    }

    pub fn live(&self, thread: &str) -> LiveEventBus {
        self.node.live(thread)
    }

    pub async fn run(
        &self,
        tunnel: TunnelServeConfig,
        webhooks: Option<WebhookInbox>,
    ) -> Result<()> {
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        self.run_until(tunnel, webhooks, async {
            tokio::select! {
                _ = interrupt.recv() => {},
                _ = terminate.recv() => {},
            }
        })
        .await
    }

    /// Stop accepting work at shutdown and let active turns reach quiescence.
    pub async fn run_until(
        &self,
        tunnel: TunnelServeConfig,
        webhooks: Option<WebhookInbox>,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()> {
        LocalSet::new()
            .run_until(Box::pin(self.serve(tunnel, webhooks, shutdown)))
            .await
    }
    async fn serve(
        &self,
        tunnel: TunnelServeConfig,
        webhooks: Option<WebhookInbox>,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()> {
        let ipc = IpcServer::bind(self.profile().directory()).await?;
        let tunnel = tunnel.bind(self.profile()).await?;
        let (stop, stopping) = watch::channel(());
        let local = async {
            tokio::try_join!(
                ipc.serve(
                    Rc::clone(&self.node),
                    self.peer_paths.clone(),
                    stopping.clone()
                ),
                self.schedule(webhooks, stopping),
            )?;
            Ok(())
        };
        let stop_on_shutdown = async move {
            shutdown.await;
            drop(stop);
            // Keep the tunnel and sync services available as local work drains.
            future::pending::<Result<()>>().await
        };
        let result = tokio::select! {
            result = local => result,
            result = tunnel.serve(self.profile()) => result,
            () = self.sync() => Ok(()),
            result = stop_on_shutdown => result,
        };
        self.node.close_sessions().await;
        result
    }

    async fn sync(&self) {
        loop {
            if let Err(error) = self.node.sync_for_scheduler().await {
                tracing::warn!(%error, "daemon sync attempt failed");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn schedule(
        &self,
        mut webhooks: Option<WebhookInbox>,
        mut stopping: watch::Receiver<()>,
    ) -> Result<()> {
        let mut running = BTreeSet::new();
        let mut workers = JoinSet::new();
        let mut pollers = JoinSet::new();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let observer = GitHubObserver::new()?;
        let mut poll = tokio::time::interval(Duration::from_secs(30));
        loop {
            tokio::select! {
                _ = stopping.changed() => break,
                _ = tick.tick() => {
                    self.activate_ready_threads(&mut running, &mut workers).await?;
                },
                _ = poll.tick(), if pollers.is_empty() => {
                    pollers.spawn_local(poll_watches(Rc::clone(&self.node), observer.clone()));
                },
                Some(result) = pollers.join_next() => match result {
                    Ok(Ok(())) => {},
                    Ok(Err(error)) => tracing::warn!(%error, "watch observer stopped this pass"),
                    Err(error) => tracing::warn!(%error, "watch observer task failed"),
                },
                request = crate::webhook::next(&mut webhooks) => {
                    let Some(request) = request else { webhooks = None; continue };
                    let accepted = self.webhook(request.event).await;
                    let _ = request.accepted.send(accepted.is_ok());
                },
                Some(result) = workers.join_next() => {
                    running.remove(&report_worker(result)?);
                }
            }
        }
        pollers.shutdown().await;
        while let Some(result) = workers.join_next().await {
            report_worker(result)?;
        }
        Ok(())
    }

    async fn activate_ready_threads(
        &self,
        running: &mut BTreeSet<String>,
        workers: &mut Workers,
    ) -> Result<()> {
        for summary in self.node.profile().threads().await? {
            if summary.archived || running.contains(&summary.id) {
                continue;
            }
            match self.node.thread_needs_worker(summary.scope_id).await {
                Ok(true) => {
                    running.insert(summary.id.clone());
                    self.activate(summary, workers);
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(thread = %summary.id, %error, "thread inspection failed")
                }
            }
        }
        Ok(())
    }

    fn activate(&self, summary: ThreadSummary, workers: &mut Workers) {
        let node = Rc::clone(&self.node);
        workers.spawn_local(async move {
            let result = node.run_pending_thread(&summary.id).await;
            (summary.id, result)
        });
    }

    async fn webhook(&self, event: serde_json::Value) -> Result<()> {
        for signal in crate::webhook::matched_signals(self.node.profile(), event).await? {
            self.node.deliver_signal(signal).await?;
        }
        Ok(())
    }
}

fn report_worker(
    result: std::result::Result<(String, Result<()>), tokio::task::JoinError>,
) -> Result<String> {
    let (id, result) = result.map_err(std::io::Error::other)?;
    if let Err(error) = result {
        tracing::warn!(thread = %id, %error, "thread worker stopped");
    }
    Ok(id)
}

async fn poll_watches(node: Rc<Node>, observer: GitHubObserver) -> Result<()> {
    for summary in node.profile().threads().await? {
        if summary.archived {
            continue;
        }
        let scope = node.profile().scope(summary.scope_id)?;
        for signal in observer.poll(node.profile(), &scope).await? {
            node.deliver_signal(signal).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        num::NonZeroU64,
        path::{Path, PathBuf},
    };

    use bytes::Bytes;
    use octoii_core::{
        agent::{
            AgentMachine, AgentToolPolicy, InboxItem, LLM_EFFECT_KIND, ThreadEvent,
            ToolEffectOutput, ToolWait, UserMessage, WatchDirective, WatchRecord, WatchTrigger,
            drain_inbox,
        },
        extension::LocalFuture,
        llm::{LlmResponse, ToolCall},
        permissions::{Effect, Mode},
        routing::DeviceSelector,
        schema::{ThreadMeta, encode},
    };
    use octoii_runtime::{ExecutionHost, NewThread, WorkspaceTools};
    use siphon_durable::{Clock, DurableEngine, EffectId, EffectRunner, Step};
    use siphon_store::ScopeId;

    use super::*;

    #[derive(Default)]
    struct CountingHost {
        captures: RefCell<Vec<PathBuf>>,
    }
    impl ExecutionHost for CountingHost {
        fn workspace<'a>(
            &'a self,
            profile: &'a LocalProfile,
            metadata: &'a ThreadMeta,
            prepared: Option<&'a Path>,
        ) -> LocalFuture<'a, WorkspaceTools> {
            Box::pin(async move {
                let tools = HostExecution.workspace(profile, metadata, prepared).await?;
                self.captures
                    .borrow_mut()
                    .push(tools.shell_capture.as_ref().unwrap().root().into());
                Ok(tools)
            })
        }
    }

    struct ArmTimer(u64);
    impl EffectRunner for ArmTimer {
        async fn run(
            &self,
            _: ScopeId,
            _: EffectId,
            kind: Bytes,
            _: Bytes,
        ) -> std::result::Result<Bytes, Bytes> {
            Ok(match kind.as_ref() {
                LLM_EFFECT_KIND => encode(&LlmResponse {
                    tool_calls: vec![ToolCall {
                        id: "timer".into(),
                        name: "watch".into(),
                        arguments: serde_json::Value::Null,
                    }],
                    ..LlmResponse::default()
                })
                .unwrap(),
                b"tool.watch" => encode(&ToolEffectOutput {
                    watches: vec![WatchDirective::Register(WatchRecord {
                        id: "wake".into(),
                        trigger: WatchTrigger::Timer { at: self.0 },
                        reason: "scheduled continuation".into(),
                    })],
                    wait: Some(ToolWait::Dormant),
                    ..ToolEffectOutput::default()
                })
                .unwrap(),
                kind => panic!("unexpected timer registration effect {kind:?}"),
            })
        }
    }

    async fn next_worker(running: &mut BTreeSet<String>, workers: &mut Workers) -> String {
        let (id, result) = tokio::time::timeout(Duration::from_secs(5), workers.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        result.unwrap();
        assert!(running.remove(&id));
        id
    }

    #[tokio::test]
    async fn starts_sessions_only_for_inbox_or_due_alarm_and_evicts_idle_resources() {
        LocalSet::new()
            .run_until(async {
                let home = tempfile::tempdir().unwrap();
                let workspace = home.path().join("workspace");
                std::fs::create_dir(&workspace).unwrap();
                let profile = LocalProfile::init(&home.path().join("profile"))
                    .await
                    .unwrap();
                let (idle, queued, timer) = (
                    new_thread(&profile, &workspace, "historical").await,
                    new_thread(&profile, &workspace, "new inbox").await,
                    new_thread(&profile, &workspace, "sleeping alarm").await,
                );
                let host = Rc::new(CountingHost::default());
                let lease = NonZeroU64::new(350).unwrap();
                let node = Rc::new(Node::new(
                    profile,
                    NodeConfig {
                        lease,
                        reviewer_model: None,
                    },
                    host.clone(),
                ));
                let daemon = Daemon {
                    node: node.clone(),
                    peer_paths: ReactiveStore::default(),
                };
                let profile = node.profile();
                let idle_scope = profile.scope(idle.scope_id).unwrap();
                let timer_scope = profile.scope(timer.scope_id).unwrap();
                let queued_scope = profile.scope(queued.scope_id).unwrap();
                let clock = profile.clock();
                let at = clock.now_ms() + 1500;
                profile
                    .enqueue(
                        &timer.id,
                        &InboxItem::SubmitMessage(UserMessage {
                            sender_device: profile.device_id(),
                            parts: vec![],
                            active_view: None,
                        }),
                    )
                    .await
                    .unwrap();
                let policy = AgentToolPolicy {
                    selector: DeviceSelector::Local,
                    effect: Rc::new(|_| Ok(Effect::Reads)),
                };
                let machine = AgentMachine::new([("watch".into(), policy)].into());
                let mut engine =
                    DurableEngine::new(&timer_scope, machine, clock, ArmTimer(at), lease);
                assert!(engine.acquire().await.unwrap().is_some());
                drain_inbox(&timer_scope, &mut engine, &clock)
                    .await
                    .unwrap();
                assert_eq!(engine.step().await.unwrap(), Step::Signal);
                assert_eq!(engine.step().await.unwrap(), Step::Effect);
                assert_eq!(engine.step().await.unwrap(), Step::Effect);
                assert_eq!(engine.step().await.unwrap(), Step::Idle);
                drop(engine);

                let mut workers = JoinSet::new();
                let mut running = BTreeSet::new();
                daemon
                    .activate_ready_threads(&mut running, &mut workers)
                    .await
                    .unwrap();
                assert!(workers.is_empty());
                assert!(host.captures.borrow().is_empty());
                assert!(
                    idle_scope
                        .reader()
                        .snapshot()
                        .await
                        .unwrap()
                        .head()
                        .unwrap()
                        .lease
                        .is_none()
                );

                profile
                    .enqueue(&queued.id, &InboxItem::Cancel)
                    .await
                    .unwrap();
                daemon
                    .activate_ready_threads(&mut running, &mut workers)
                    .await
                    .unwrap();
                assert_eq!(running, [queued.id.clone()].into());
                assert_eq!(next_worker(&mut running, &mut workers).await, queued.id);
                assert_eq!(host.captures.borrow().len(), 1);
                assert!(
                    host.captures.borrow()[0].exists(),
                    "quiescent session should stay warm until the idle deadline"
                );
                assert!(
                    profile
                        .history(&queued.id)
                        .await
                        .unwrap()
                        .iter()
                        .any(|(_, event)| matches!(event, ThreadEvent::TurnCancelled))
                );
                let deadline = queued_scope
                    .reader()
                    .snapshot()
                    .await
                    .unwrap()
                    .head()
                    .unwrap()
                    .lease
                    .unwrap()
                    .expires_at;

                tokio::time::sleep(Duration::from_millis(at.saturating_sub(clock.now_ms()) + 5))
                    .await;
                assert!(
                    clock.now_ms() >= deadline.physical_ms,
                    "lease outlived its original activation"
                );
                assert!(!host.captures.borrow()[0].exists());
                assert_eq!(
                    queued_scope
                        .reader()
                        .snapshot()
                        .await
                        .unwrap()
                        .head()
                        .unwrap()
                        .lease
                        .unwrap()
                        .expires_at,
                    deadline
                );
                daemon
                    .activate_ready_threads(&mut running, &mut workers)
                    .await
                    .unwrap();
                assert_eq!(running, [timer.id.clone()].into());
                assert_eq!(next_worker(&mut running, &mut workers).await, timer.id);
                assert!(profile.history(&timer.id).await.unwrap().iter().any(|(_, event)|
                matches!(event, ThreadEvent::WatchTriggered { id, .. } if id == "wake")));
                assert_eq!(host.captures.borrow().len(), 2);
                node.close_sessions().await;
                assert!(host.captures.borrow().iter().all(|path| !path.exists()));
                daemon
                    .activate_ready_threads(&mut running, &mut workers)
                    .await
                    .unwrap();
                assert!(workers.is_empty());
                assert!(
                    idle_scope
                        .reader()
                        .snapshot()
                        .await
                        .unwrap()
                        .head()
                        .unwrap()
                        .lease
                        .is_none()
                );
            })
            .await;
    }

    async fn new_thread(profile: &LocalProfile, workspace: &Path, title: &str) -> ThreadSummary {
        profile
            .create_thread(NewThread {
                title: title.into(),
                model: "fixture/unconfigured".into(),
                workspace: Some(workspace.into()),
                mode: Mode::Default,
            })
            .await
            .unwrap()
    }
}
