//! Resident host services and the Tokio adapter for Siphon's scope scheduler.
use crate::{
    Error, HostExecution, LocalProfile, Result, TunnelServeConfig, WebhookInbox,
    approval_presence::ApprovalPresence, ipc::IpcServer, observer::GitHubObserver,
};
use futures_util::FutureExt;
use octoii_ai::models::Models;
use octoii_client::reactive::ReactiveStore;
use octoii_core::stream::LiveEventBus;
use octoii_runtime::HubClient;
use octoii_runtime::{
    NodeConfig,
    hosting::{Node, ThreadWork},
};
use siphon::durable::Clock;
use siphon::kernel::timing_wheel::TimerId;
use siphon_node::{
    NEAR_TIMER_HORIZON_MS, NearTimerKind, NearTimerPrecision, Notification, ScopeSlot,
};
use siphon_store::{RefWatchUpdate, ScopeId};
use siphon_tokio::TokioClock;
use std::{
    collections::{BTreeSet, HashMap},
    future,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{mpsc, watch},
    task::{JoinSet, LocalSet},
};

pub struct Daemon {
    node: Rc<Node>,
    peer_paths: ReactiveStore,
    approval_presence: Rc<ApprovalPresence>,
    code_mode: Rc<crate::codemode::CodemodeTokens>,
}

type Workers = JoinSet<(ScopeSlot, ScopeId, Result<()>)>;

#[derive(Clone, Copy)]
enum ScheduleRefresh {
    CatalogChanged,
    Resync,
}

struct Schedule {
    work: HashMap<ScopeSlot, Work>,
    now_ms: u64,
    // NodeScheduler exposes the next durable alarm. The Tokio clock also needs
    // the next near deadline without periodically polling the wheel.
    next_timeout_ms: Option<u64>,
}

enum Work {
    Running { failures: u32 },
    Waiting(Timeout),
}

struct Timeout {
    scope: ScopeId,
    at_ms: u64,
    kind: NearTimerKind,
    failures: u32,
    timer: Option<TimerId>,
}

impl Schedule {
    fn new(now_ms: u64) -> Self {
        Self {
            work: HashMap::new(),
            now_ms,
            next_timeout_ms: None,
        }
    }

    fn take_due(&mut self, node: &Node, now_ms: u64) -> Result<Vec<ScopeId>> {
        self.now_ms = now_ms;
        if self.next_timeout_ms.is_some_and(|at| at <= now_ms) {
            self.next_timeout_ms = None;
            for work in self.work.values() {
                let Work::Waiting(timeout) = work else {
                    continue;
                };
                if timeout.at_ms > now_ms {
                    let earliest = self.next_timeout_ms.get_or_insert(timeout.at_ms);
                    *earliest = (*earliest).min(timeout.at_ms);
                } else if timeout.timer.is_none() {
                    // An unusually long lease or backoff can exceed the near timer horizon.
                    let priority = match timeout.kind {
                        NearTimerKind::Lease => Notification::Interactive,
                        _ => Notification::Effect,
                    };
                    node.notify_scheduled_scope(timeout.scope, priority)?;
                }
            }
        }
        node.take_scheduled_work(now_ms)
    }

    fn next_wake(&self, node: &Node) -> Option<u64> {
        self.next_timeout_ms
            .into_iter()
            .chain(node.next_scheduled_alarm())
            .min()
    }

    fn wait(
        &mut self,
        node: &Node,
        slot: ScopeSlot,
        scope: ScopeId,
        at_ms: u64,
        kind: NearTimerKind,
        failures: u32,
    ) -> Result<()> {
        let precision = match kind {
            NearTimerKind::Retry => NearTimerPrecision::Coalesced,
            _ => NearTimerPrecision::Exact,
        };
        let timing = node.scheduler_timing();
        let coalesced = match precision {
            NearTimerPrecision::Exact => at_ms,
            NearTimerPrecision::Coalesced => round_up(at_ms, timing.slack_ms),
        };
        let aligned = round_up(coalesced, timing.tick_ms.get());
        let timer = if at_ms > self.now_ms && aligned - self.now_ms <= NEAR_TIMER_HORIZON_MS {
            Some(node.schedule_near(slot, kind, at_ms, precision)?)
        } else {
            None
        };
        self.work.insert(
            slot,
            Work::Waiting(Timeout {
                scope,
                at_ms: aligned,
                kind,
                failures,
                timer,
            }),
        );
        let earliest = self.next_timeout_ms.get_or_insert(aligned);
        *earliest = (*earliest).min(aligned);
        Ok(())
    }

    fn inspect(&mut self, node: &Node, slot: ScopeSlot, now_ms: u64) -> Option<u32> {
        match self.work.get(&slot) {
            Some(Work::Running { .. }) => return None,
            Some(Work::Waiting(timeout))
                if timeout.kind == NearTimerKind::Retry && timeout.at_ms > now_ms =>
            {
                return None;
            }
            _ => {}
        }
        Some(self.cancel_timeout(node, slot))
    }

    fn cancel_timeout(&mut self, node: &Node, slot: ScopeSlot) -> u32 {
        if let Some(Work::Waiting(timeout)) = self.work.get(&slot) {
            let failures = timeout.failures;
            if let Some(timer) = timeout.timer {
                node.cancel_near(timer);
            }
            self.work.remove(&slot);
            failures
        } else {
            0
        }
    }

    fn retry(
        &mut self,
        node: &Node,
        slot: ScopeSlot,
        scope: ScopeId,
        failures: u32,
        now_ms: u64,
    ) -> Result<()> {
        let delay = 1_000_u64 << failures.min(6);
        self.wait(
            node,
            slot,
            scope,
            now_ms.saturating_add(delay),
            NearTimerKind::Retry,
            failures.saturating_add(1),
        )
    }
}

fn round_up(at_ms: u64, boundary_ms: u64) -> u64 {
    if boundary_ms == 0 {
        return at_ms;
    }
    at_ms.div_ceil(boundary_ms).saturating_mul(boundary_ms)
}

impl Daemon {
    pub fn new(mut profile: LocalProfile, hub: Option<HubClient>) -> Self {
        let peer_paths = ReactiveStore::default();
        profile.observe_peer_paths(peer_paths.clone());
        let code_mode = Rc::new(crate::codemode::CodemodeTokens::new());
        #[cfg(feature = "harnesses")]
        let host = HostExecution::with_harness_tokens(code_mode.clone());
        #[cfg(not(feature = "harnesses"))]
        let host = HostExecution::default();
        let mut node = Node::new(profile, NodeConfig::default(), Rc::new(host));
        if let Some(hub) = hub {
            node = node.with_hub(hub);
        }
        Self {
            node: Rc::new(node),
            peer_paths,
            approval_presence: Rc::default(),
            code_mode,
        }
    }

    pub fn with_models(self, models: Arc<Models>) -> Self {
        let node = Rc::into_inner(self.node).expect("daemon owns its node outside a run");
        Self {
            node: Rc::new(node.with_models(models)),
            peer_paths: self.peer_paths,
            approval_presence: self.approval_presence,
            code_mode: self.code_mode,
        }
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn with_mock_approval_presence(mut self) -> Self {
        self.approval_presence = Rc::new(ApprovalPresence::with_verifier(|_| async { Ok(()) }));
        self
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
        let (sync_updates, synced) = mpsc::channel(1);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let proc_os = crate::proc_os::ProcServer::open(self.node.clone()).await?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let proc_os = proc_os.serve(stopping.clone());
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let proc_os = async { Ok(()) };
        let local = async {
            tokio::try_join!(
                proc_os,
                ipc.serve(
                    Rc::clone(&self.node),
                    self.peer_paths.clone(),
                    Rc::clone(&self.approval_presence),
                    Rc::clone(&self.code_mode),
                    stopping.clone()
                ),
                self.schedule(
                    webhooks,
                    stopping,
                    synced,
                    #[cfg(test)]
                    None,
                ),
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
            () = self.sync(sync_updates) => Ok(()),
            () = Box::pin(self.profile().run_storage_maintenance()) => Ok(()),
            () = Box::pin(self.node.run_hub_gc_maintenance()) => Ok(()),
            result = stop_on_shutdown => result,
        };
        self.node.close_sessions().await;
        result
    }

    async fn sync(&self, updates: mpsc::Sender<BTreeSet<ScopeId>>) {
        loop {
            // Keep the Hub sync future out of the daemon's service selection future.
            match Box::pin(self.node.sync_for_scheduler()).await {
                Ok(None) => future::pending::<()>().await,
                Ok(Some(scopes)) if !scopes.is_empty() => {
                    let _ = updates.send(scopes).await;
                }
                Ok(Some(_)) => {}
                Err(error) => tracing::warn!(%error, "daemon sync attempt failed"),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn schedule(
        &self,
        mut webhooks: Option<WebhookInbox>,
        mut stopping: watch::Receiver<()>,
        mut synced: mpsc::Receiver<BTreeSet<ScopeId>>,
        #[cfg(test)] inspected: Option<mpsc::UnboundedSender<ScopeId>>,
    ) -> Result<()> {
        let mut refs = self.node.watch_refs();
        let catalog = self.profile().catalog().id();
        let clock = self.profile().clock();
        let mut schedule = Schedule::new(clock.now_ms());
        let mut workers = JoinSet::new();
        let mut pollers = JoinSet::new();
        let observer = GitHubObserver::new()?;
        let mut poll = tokio::time::interval(Duration::from_secs(30));
        for scope in self
            .refresh_schedule(&mut schedule, ScheduleRefresh::CatalogChanged)
            .await?
        {
            self.node
                .notify_scheduled_scope(scope, Notification::Maintenance)?;
        }
        'run: loop {
            let ready = schedule.take_due(&self.node, clock.now_ms())?;
            let dispatch_more = self.node.has_scheduled_work();
            for scope in ready {
                tokio::select! {
                    biased;
                    _ = stopping.changed() => break 'run,
                    result = self.activate_ready_thread(
                        scope,
                        &mut schedule,
                        &mut workers,
                        #[cfg(test)]
                        inspected.as_ref(),
                    ) => result?,
                }
            }
            let next_wake = schedule.next_wake(&self.node);
            tokio::select! {
                _ = stopping.changed() => break,
                update = refs.recv() => {
                    let update = update.ok_or(Error::RuntimeStopped)?;
                    let mut inspect = BTreeSet::new();
                    let mut refresh = None;
                    // Coalesce the ref burst produced by a turn without starving other work.
                    for update in std::iter::once(update).chain(std::iter::from_fn(|| {
                        refs.recv().now_or_never().flatten()
                    })).take(64) {
                        match update {
                            RefWatchUpdate::Head(head) => { inspect.insert(head.scope_id); }
                            RefWatchUpdate::Resync { scope: Some(scope) } => { inspect.insert(scope); }
                            RefWatchUpdate::Resync { scope: None } => refresh = Some(ScheduleRefresh::Resync),
                        }
                    }
                    if inspect.remove(&catalog) {
                        refresh.get_or_insert(ScheduleRefresh::CatalogChanged);
                    }
                    if let Some(refresh) = refresh {
                        inspect.extend(self.refresh_schedule(&mut schedule, refresh).await?);
                    }
                    for scope in inspect {
                        self.node.notify_scheduled_scope(scope, Notification::Interactive)?;
                    }
                },
                () = tokio::task::yield_now(), if dispatch_more => {},
                () = sleep_until(clock, next_wake) => {},
                Some(scopes) = synced.recv() => {
                    for scope in scopes {
                        self.node.notify_scheduled_scope(scope, Notification::Maintenance)?;
                    }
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
                    let (slot, scope, result) = report_worker(result)?;
                    let Some(Work::Running { failures }) = schedule.work.remove(&slot) else { continue };
                    self.node.settle_scheduled_scope(slot)?;
                    if self.node.scheduled_slot(scope) != Some(slot) {
                        continue;
                    }
                    match result {
                        Ok(()) => self.node.notify_scheduled_scope(scope, Notification::Effect)?,
                        Err(Error::UnknownThread(_) | Error::RuntimeStopped) => {}
                        Err(_) => schedule.retry(&self.node, slot, scope, failures, clock.now_ms())?,
                    }
                }
            }
        }
        pollers.shutdown().await;
        while let Some(result) = workers.join_next().await {
            let _ = report_worker(result)?;
        }
        Ok(())
    }

    async fn refresh_schedule(
        &self,
        schedule: &mut Schedule,
        refresh: ScheduleRefresh,
    ) -> Result<BTreeSet<ScopeId>> {
        let current: BTreeSet<_> = self
            .profile()
            .threads()
            .await?
            .into_iter()
            .filter(|summary| !summary.archived)
            .map(|summary| summary.scope_id)
            .collect();
        let resync = match refresh {
            ScheduleRefresh::CatalogChanged => None,
            ScheduleRefresh::Resync => Some(current.clone()),
        };
        let changes = self.node.refresh_scheduled_scopes(current)?;
        for slot in changes.removed {
            schedule.cancel_timeout(&self.node, slot);
        }
        Ok(resync.unwrap_or_else(|| changes.added.into_iter().collect()))
    }

    async fn activate_ready_thread(
        &self,
        scope: ScopeId,
        schedule: &mut Schedule,
        workers: &mut Workers,
        #[cfg(test)] inspected: Option<&mpsc::UnboundedSender<ScopeId>>,
    ) -> Result<()> {
        let clock = self.profile().clock();
        let Some(slot) = self.node.scheduled_slot(scope) else {
            return Ok(());
        };
        let Some(failures) = schedule.inspect(&self.node, slot, clock.now_ms()) else {
            return Ok(());
        };
        let thread = hex::encode(scope.0);
        match self.node.inspect_scheduled_thread(scope).await {
            Ok(inspection) => {
                if let Some(record) = inspection.alarm {
                    self.node.index_scheduled_alarm(record)?;
                }
                match inspection.work {
                    ThreadWork::Ready => {
                        schedule.work.insert(slot, Work::Running { failures });
                        let node = Rc::clone(&self.node);
                        workers.spawn_local(async move {
                            let result = node.run_pending_thread(&thread).await;
                            (slot, scope, result)
                        });
                    }
                    ThreadWork::WakeAt(at) => {
                        self.node.settle_scheduled_scope(slot)?;
                        if inspection.alarm.and_then(|record| record.next_at_ms) != Some(at) {
                            schedule.wait(&self.node, slot, scope, at, NearTimerKind::Lease, 0)?;
                        }
                    }
                    ThreadWork::Idle => self.node.settle_scheduled_scope(slot)?,
                }
            }
            Err(error) => {
                tracing::warn!(%thread, %error, "thread inspection failed");
                self.node.settle_scheduled_scope(slot)?;
                schedule.retry(&self.node, slot, scope, failures, clock.now_ms())?;
            }
        }
        #[cfg(test)]
        if let Some(inspected) = inspected {
            let _ = inspected.send(scope);
        }
        Ok(())
    }

    async fn webhook(&self, event: serde_json::Value) -> Result<()> {
        for signal in crate::webhook::matched_signals(self.node.profile(), event).await? {
            self.node.deliver_signal(signal).await?;
        }
        Ok(())
    }
}

async fn sleep_until(clock: TokioClock, next: Option<u64>) {
    match next {
        Some(at) => clock.sleep_until(at).await,
        None => future::pending().await,
    }
}

fn report_worker(
    result: std::result::Result<(ScopeSlot, ScopeId, Result<()>), tokio::task::JoinError>,
) -> Result<(ScopeSlot, ScopeId, Result<()>)> {
    let (slot, scope, result) = result.map_err(std::io::Error::other)?;
    if let Err(error) = &result {
        tracing::warn!(thread = %hex::encode(scope.0), %error, "thread worker stopped");
    }
    Ok((slot, scope, result))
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
        time::Instant,
    };

    use bytes::Bytes;
    use octoii_client::NewThread;
    use octoii_core::{
        agent::{
            AgentMachine, AgentToolPolicy, InboxItem, LLM_EFFECT_KIND, ThreadEvent,
            ToolEffectOutput, ToolWait, UserMessage, WatchDirective, WatchRecord, WatchTrigger,
            drain_inbox,
        },
        catalog::ThreadSummary,
        extension::LocalFuture,
        llm::{LlmResponse, ToolCall},
        permissions::{Effect, Mode},
        routing::DeviceSelector,
        schema::{ThreadMeta, encode},
    };
    use octoii_runtime::{ExecutionHost, WorkspaceTools};
    use siphon_durable::{DurableEngine, EffectId, EffectRunner, Step};
    use siphon_node::{AlarmRecord, AlarmVersion, SchedulerError};

    use super::*;

    #[derive(Default)]
    struct CountingHost {
        captures: RefCell<Vec<PathBuf>>,
    }
    struct ActivationResource {
        _directory: tempfile::TempDir,
    }

    impl octoii_core::extension::SessionCleanup for ActivationResource {
        fn closed(&self) -> LocalFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    impl ExecutionHost for CountingHost {
        fn workspace<'a>(
            &'a self,
            profile: &'a LocalProfile,
            metadata: &'a ThreadMeta,
            prepared: Option<&'a Path>,
        ) -> LocalFuture<'a, WorkspaceTools> {
            Box::pin(async move {
                HostExecution::default()
                    .workspace(profile, metadata, prepared)
                    .await
            })
        }

        fn register<'a>(
            &'a self,
            _: Rc<LocalProfile>,
            _: &'a ThreadMeta,
            registrar: &'a mut octoii_core::extension::Registrar,
        ) -> LocalFuture<'a, ()> {
            Box::pin(async move {
                let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
                self.captures.borrow_mut().push(directory.path().into());
                registrar.on_session_closed(Rc::new(ActivationResource {
                    _directory: directory,
                }));
                Ok(())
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
                    watches: vec![WatchDirective::Register(WatchRecord::new(
                        "wake".into(),
                        WatchTrigger::Timer { at: self.0 },
                        "scheduled continuation".into(),
                    ))],
                    wait: Some(ToolWait::Dormant),
                    ..ToolEffectOutput::default()
                })
                .unwrap(),
                kind => panic!("unexpected timer registration effect {kind:?}"),
            })
        }
    }

    async fn inspections(
        observed: &mut mpsc::UnboundedReceiver<ScopeId>,
        expected: impl IntoIterator<Item = ScopeId>,
    ) {
        let mut expected: BTreeSet<_> = expected.into_iter().collect();
        let deadline = Instant::now() + Duration::from_secs(8);
        while !expected.is_empty() {
            if let Ok(scope) = observed.try_recv() {
                expected.remove(&scope);
            }
            assert!(
                Instant::now() < deadline,
                "missing inspections for {expected:?}"
            );
            tokio::task::yield_now().await;
        }
    }

    async fn wait_for_event(
        profile: &LocalProfile,
        thread: &str,
        expected: impl Fn(&ThreadEvent) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let history = profile.history(thread).await.unwrap();
            if history.iter().any(|(_, event)| expected(event)) {
                return;
            }
            assert!(Instant::now() < deadline, "missing event in {thread}");
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn latest_alarm_revision_and_coalesced_retry_drive_wakes() {
        let home = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(home.path()).await.unwrap();
        tokio::time::pause();
        let clock = profile.clock();
        let node = Node::new(
            profile,
            NodeConfig::default(),
            Rc::new(HostExecution::default()),
        );
        let alarm = ScopeId([1; 16]);
        let retry = ScopeId([2; 16]);
        node.refresh_scheduled_scopes([alarm, retry].into())
            .unwrap();
        let retry_slot = node.scheduled_slot(retry).unwrap();
        let now = clock.now_ms();
        let mut schedule = Schedule::new(now);
        let record = |seq, next_at_ms| AlarmRecord {
            scope: alarm,
            version: AlarmVersion { epoch: 1, seq },
            next_at_ms,
        };
        let stale = record(1, Some(now + 250));
        let current = record(2, Some(now + 500));
        node.index_scheduled_alarm(stale).unwrap();
        node.index_scheduled_alarm(current).unwrap();
        assert!(matches!(
            node.index_scheduled_alarm(stale),
            Err(Error::ScopeScheduler(SchedulerError::StaleAlarm))
        ));
        schedule.retry(&node, retry_slot, retry, 0, now).unwrap();
        assert_eq!(schedule.next_wake(&node), current.next_at_ms);

        tokio::time::advance(Duration::from_millis(250)).await;
        assert!(schedule.take_due(&node, clock.now_ms()).unwrap().is_empty());
        tokio::time::advance(Duration::from_millis(250)).await;
        assert_eq!(schedule.take_due(&node, clock.now_ms()).unwrap(), [alarm]);
        node.index_scheduled_alarm(record(3, None)).unwrap();

        let retry_at = schedule.next_wake(&node).unwrap();
        let timing = node.scheduler_timing();
        assert_eq!(retry_at % timing.tick_ms, 0);
        assert!(
            (now + 1_000..now + 1_000 + timing.slack_ms + timing.tick_ms.get()).contains(&retry_at)
        );
        tokio::time::advance(Duration::from_millis(retry_at - clock.now_ms() - 1)).await;
        assert!(schedule.take_due(&node, clock.now_ms()).unwrap().is_empty());
        assert_eq!(schedule.inspect(&node, retry_slot, clock.now_ms()), None);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(schedule.take_due(&node, clock.now_ms()).unwrap(), [retry]);
        assert_eq!(schedule.inspect(&node, retry_slot, clock.now_ms()), Some(1));
    }

    #[tokio::test]
    async fn scope_inspections_follow_siphon_service_classes() {
        let home = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(home.path()).await.unwrap();
        let node = Node::new(
            profile,
            NodeConfig::default(),
            Rc::new(HostExecution::default()),
        );
        let maintenance = ScopeId([1; 16]);
        let effect = ScopeId([2; 16]);
        let interactive = ScopeId([3; 16]);
        node.refresh_scheduled_scopes([maintenance, effect, interactive].into())
            .unwrap();
        let now = node.profile().clock().now_ms();
        let mut schedule = Schedule::new(now);
        for (scope, class) in [
            (maintenance, Notification::Maintenance),
            (effect, Notification::Effect),
            (interactive, Notification::Interactive),
        ] {
            node.notify_scheduled_scope(scope, class).unwrap();
        }
        assert_eq!(
            schedule.take_due(&node, now).unwrap(),
            [interactive, effect, maintenance]
        );
        assert!(!node.has_scheduled_work());
    }

    #[tokio::test]
    async fn wakes_on_external_inbox_and_alarm_without_scanning_idle_threads() {
        LocalSet::new()
            .run_until(async {
                tokio::time::pause();
                // Keep Tokio from advancing timers while the pack work pool finishes I/O.
                let keep_time = tokio::task::spawn_local(async {
                    loop {
                        tokio::task::yield_now().await;
                    }
                });
                let home = tempfile::tempdir().unwrap();
                let workspace = home.path().join("workspace");
                std::fs::create_dir(&workspace).unwrap();
                let profile = LocalProfile::init(&home.path().join("profile"))
                    .await
                    .unwrap();
                let (idle, queued, leased, timer) = (
                    new_thread(&profile, &workspace, "historical").await,
                    new_thread(&profile, &workspace, "new inbox").await,
                    new_thread(&profile, &workspace, "previous lease").await,
                    new_thread(&profile, &workspace, "sleeping alarm").await,
                );
                let host = Rc::new(CountingHost::default());
                let lease = NonZeroU64::new(350).unwrap();
                let node = Rc::new(Node::new(
                    profile,
                    NodeConfig {
                        lease,
                        reviewer_model: None,
                        ..NodeConfig::default()
                    },
                    host.clone(),
                ));
                let daemon = Rc::new(Daemon {
                    node: node.clone(),
                    peer_paths: ReactiveStore::default(),
                    approval_presence: Rc::default(),
                    code_mode: Rc::new(crate::codemode::CodemodeTokens::new()),
                });
                let profile = node.profile();
                let idle_scope = profile.scope(idle.scope_id).unwrap();
                let timer_scope = profile.scope(timer.scope_id).unwrap();
                let queued_scope = profile.scope(queued.scope_id).unwrap();
                let clock = profile.clock();
                let at = clock.now_ms() + 120_000;
                let leased_scope = profile.scope(leased.scope_id).unwrap();
                let mut previous = DurableEngine::new(
                    &leased_scope,
                    AgentMachine::new(leased.scope_id, clock, Default::default()),
                    clock,
                    ArmTimer(at),
                    NonZeroU64::new(5_000).unwrap(),
                );
                assert_ne!(previous.acquire().await.unwrap(), 0);
                drop(previous);
                profile
                    .enqueue(&leased.id, &InboxItem::Cancel)
                    .await
                    .unwrap();
                let lease_expires = leased_scope
                    .reader()
                    .snapshot()
                    .await
                    .unwrap()
                    .head()
                    .unwrap()
                    .lease
                    .unwrap()
                    .expires_at
                    .physical_ms;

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
                    access: octoii_core::permissions::ToolAccess::All,
                    exposure: octoii_core::declarations::ToolExposure::Platform,
                    invocation: octoii_core::declarations::ToolInvocation::Both,
                };
                let machine =
                    AgentMachine::new(timer.scope_id, clock, [("watch".into(), policy)].into());
                let mut engine =
                    DurableEngine::new(&timer_scope, machine, clock, ArmTimer(at), lease);
                assert_ne!(engine.acquire().await.unwrap(), 0);
                drain_inbox(&timer_scope, &mut engine, &clock)
                    .await
                    .unwrap();
                assert_eq!(engine.step().await.unwrap(), Step::Signal);
                assert_eq!(engine.step().await.unwrap(), Step::Effect);
                assert_eq!(engine.step().await.unwrap(), Step::Effect);
                assert_eq!(engine.step().await.unwrap(), Step::Idle);
                drop(engine);

                let (stop, stopping) = watch::channel(());
                let (_sync, synced) = mpsc::channel(1);
                let (inspect, mut observed) = mpsc::unbounded_channel();
                let scheduler = tokio::task::spawn_local(async move {
                    daemon.schedule(None, stopping, synced, Some(inspect)).await
                });
                inspections(
                    &mut observed,
                    [
                        idle.scope_id,
                        queued.scope_id,
                        leased.scope_id,
                        timer.scope_id,
                    ],
                )
                .await;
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

                tokio::time::advance(Duration::from_secs(2)).await;
                assert!(observed.try_recv().is_err());

                // Commit directly through the profile and leave the clock fixed.
                profile
                    .enqueue(&queued.id, &InboxItem::Cancel)
                    .await
                    .unwrap();
                inspections(&mut observed, [queued.scope_id]).await;
                wait_for_event(profile, &queued.id, |event| {
                    matches!(event, ThreadEvent::TurnCancelled)
                })
                .await;
                inspections(&mut observed, [queued.scope_id]).await;
                assert_eq!(host.captures.borrow().len(), 1);
                assert!(
                    host.captures.borrow()[0].exists(),
                    "quiescent session should stay warm until the idle deadline"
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

                tokio::time::advance(Duration::from_millis(
                    lease_expires.saturating_sub(clock.now_ms()) + 1,
                ))
                .await;
                wait_for_event(profile, &leased.id, |event| {
                    matches!(event, ThreadEvent::TurnCancelled)
                })
                .await;
                assert_eq!(host.captures.borrow().len(), 2);

                tokio::time::advance(Duration::from_millis(at.saturating_sub(clock.now_ms()) - 1))
                    .await;
                assert_eq!(host.captures.borrow().len(), 2);
                tokio::time::advance(Duration::from_millis(2)).await;
                wait_for_event(
                    profile,
                    &timer.id,
                    |event| matches!(event, ThreadEvent::WatchTriggered { id, .. } if id == "wake"),
                )
                .await;
                assert!(
                    clock.now_ms() >= deadline.physical_ms,
                    "lease outlived its original activation"
                );
                let cleanup = Instant::now() + Duration::from_secs(8);
                while host.captures.borrow()[0].exists() {
                    assert!(Instant::now() < cleanup, "idle resources were not retired");
                    tokio::task::yield_now().await;
                }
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
                assert_eq!(host.captures.borrow().len(), 3);
                drop(stop);
                scheduler.await.unwrap().unwrap();
                node.close_sessions().await;
                assert!(host.captures.borrow().iter().all(|path| !path.exists()));
                keep_time.abort();
                while let Ok(scope) = observed.try_recv() {
                    assert_ne!(scope, idle.scope_id, "an unrelated scope was inspected");
                }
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
