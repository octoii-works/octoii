//! A thread's leased execution, inbox forwarding and durable turn outcomes.
use std::{cell::RefCell, num::NonZeroU64, ops::Bound, rc::Rc};

use crate::HostClock;
use bytes::Bytes;
use octoii_client::TurnOutcome;
use octoii_core::{
    agent::{
        AgentMachine, AgentPhase, AgentState, ApprovalError, InboxItem, ThreadEvent, forward_inbox,
        submit_inbox,
    },
    catalog::ThreadSummary,
    permissions::Mode,
    schema::{INBOX, META, STATE, ThreadMeta, decode, encode, thread_policies},
    stream::LiveEventBus,
};
use siphon::kernel::MetricsSink;
use siphon_db::{DbError, KeyRange, ScopeSnapshot, Value};
use siphon_durable::{
    DurableEngine, DurableError, DurableEvent, DurableHandler, DurableReader, DurableScope,
    EffectId, EffectRunner, HandlerError, ReadScopeCx, SignalRouter, TurnCx,
};
use siphon_node::{AlarmRecord, AlarmVersion};
use siphon_store::{Durability, FenceInfo, RefStore, ScopeId, StoreError};

use crate::{
    Error, ExecutionScope, Node, Result, approval::ApprovalSubmission, runner::ThreadRunner,
};

// These ranges inspect the durable queues. All mutations run through DurableEngine.
pub(crate) const SIGNALS: &[u8] = b"\x00siphon/signal/";
const ALARMS: &[u8] = b"\x00siphon/alarm/";
pub(crate) const OUTBOX: &[u8] = b"\x00siphon/outbox/";

pub struct OpenThread {
    pub summary: ThreadSummary,
    pub scope: Rc<ExecutionScope>,
    pub live: LiveEventBus,
}

const UNPREPARED: &str = "thread execution resources are not prepared";

struct Prepared {
    raw_metadata: Bytes,
    runner: Rc<ThreadRunner>,
}

#[derive(Clone, Default)]
struct Resources {
    prepared: Rc<RefCell<Option<Prepared>>>,
    machine: Rc<tokio::sync::Mutex<Option<AgentMachine>>>,
}

impl Resources {
    fn runner(&self) -> Option<Rc<ThreadRunner>> {
        self.prepared
            .borrow()
            .as_ref()
            .map(|prepared| Rc::clone(&prepared.runner))
    }
}

impl DurableHandler for Resources {
    async fn handle<S: DurableScope>(
        &mut self,
        turn: &mut TurnCx<'_, S>,
        event: DurableEvent,
    ) -> siphon_durable::Result<()> {
        let lease_lost = matches!(event, DurableEvent::LeaseLost);
        let signal = matches!(event, DurableEvent::Signal { .. });
        let residency = if lease_lost || signal {
            self.runner().map(|runner| runner.script_residency.clone())
        } else {
            None
        };
        let cursor = if signal && residency.as_ref().is_some_and(|cache| cache.has_resident()) {
            Some(turn.event_cursor().await?)
        } else {
            None
        };
        let mut resources = self.machine.lock().await;
        let machine = resources
            .as_mut()
            .ok_or_else(|| HandlerError::new(UNPREPARED))?;
        machine.handle(turn, event).await?;
        if let Some(residency) = residency {
            let mut stopped = lease_lost;
            if let Some(before) = cursor {
                let after = turn.event_cursor().await?;
                if after > before {
                    stopped = turn
                        .read_events_range(after..=after)
                        .await?
                        .into_iter()
                        .any(|(_, raw)| {
                            matches!(decode::<ThreadEvent>(&raw), Ok(ThreadEvent::TurnCancelled))
                        });
                }
            }
            if stopped {
                residency.stop();
            }
        }
        Ok(())
    }
}

impl EffectRunner for Resources {
    async fn run(
        &self,
        scope: ScopeId,
        id: EffectId,
        kind: Bytes,
        payload: Bytes,
    ) -> std::result::Result<Bytes, Bytes> {
        let runner = self
            .runner()
            .ok_or_else(|| Bytes::from_static(UNPREPARED.as_bytes()))?;
        runner.run(scope, id, kind, payload).await
    }
}

type Engine<'a> = DurableEngine<'a, ExecutionScope, Resources, HostClock, Resources>;

pub struct ThreadSession<'a> {
    open: &'a OpenThread,
    clock: HostClock,
    engine: Engine<'a>,
}

impl<'a> ThreadSession<'a> {
    pub(crate) fn new(open: &'a OpenThread, clock: HostClock, lease: NonZeroU64) -> Self {
        let resources = Resources::default();
        Self {
            open,
            clock,
            engine: DurableEngine::new(&open.scope, resources.clone(), clock, resources, lease),
        }
    }

    pub(crate) async fn prepare(&mut self, node: &Node, reviewer: Option<String>) -> Result<()> {
        let snapshot = self.open.scope.reader().snapshot().await?;
        let raw_metadata = metadata_at(self.open, &snapshot).await?;
        let metadata: ThreadMeta = decode(raw_metadata.as_ref())?;
        let reviewer = matches!(
            metadata.driver_binding,
            octoii_core::driver::DriverBinding::OctoiiNative
        )
        .then_some(reviewer)
        .flatten();
        let cached = self
            .engine
            .handler()
            .prepared
            .borrow()
            .as_ref()
            .filter(|prepared| {
                (prepared.raw_metadata.as_ref() == raw_metadata.as_ref()
                    || same_provider_configuration(&prepared.runner.metadata, &metadata))
                    && prepared.runner.reviewer == reviewer
            })
            .map(|prepared| Rc::clone(&prepared.runner));
        if let Some(runner) = cached
            && runner.check_workspace_binding().await.is_ok()
        {
            if let Some(project) = &runner.metadata.workspace_id {
                let grants = node.profile().grants(project).await?;
                self.engine
                    .handler()
                    .machine
                    .lock()
                    .await
                    .as_mut()
                    .expect("selected prepared session")
                    .replace_grants(grants);
            }
            return Ok(());
        }
        self.close().await;
        let (mut machine, runner) = node
            .prepare_resources(self.open, metadata, reviewer)
            .await?;
        machine.set_approval_epoch(self.engine.epoch());
        *self.engine.handler().machine.lock().await = Some(machine);
        self.engine.handler().prepared.replace(Some(Prepared {
            raw_metadata: Bytes::copy_from_slice(raw_metadata.as_ref()),
            runner: Rc::new(runner),
        }));
        Ok(())
    }

    pub(crate) async fn close(&mut self) {
        self.engine.handler().machine.lock().await.take();
        let prepared = self.engine.handler().prepared.take();
        if let Some(prepared) = prepared
            && let Err(error) = prepared.runner.registrar.session_closed().await
        {
            tracing::warn!(thread = %self.open.summary.id, %error, "session cleanup failed");
        }
    }

    fn runner(&self) -> Result<Rc<ThreadRunner>> {
        self.engine
            .handler()
            .runner()
            .ok_or(Error::InvalidService(UNPREPARED))
    }

    pub(crate) fn scope(&self) -> &ExecutionScope {
        &self.open.scope
    }

    pub(crate) fn epoch(&self) -> Option<u64> {
        self.engine.epoch()
    }

    pub(crate) async fn lease_expires_at(&self) -> Result<Option<u64>> {
        Ok(local_lease_expires_at(&self.open.scope, None).await?)
    }

    pub(crate) async fn renew_provider_interaction(&mut self) -> Result<bool> {
        if self.epoch().is_none() || self.engine.handler().runner().is_none() {
            return Ok(false);
        }
        let state = state(&self.open.scope).await?;
        if !state.has_pending_provider_interaction() {
            return Ok(false);
        }
        self.engine.renew().await?;
        Ok(true)
    }

    pub(crate) async fn submit(&mut self, node: &Rc<Node>, item: InboxItem) -> Result<TurnOutcome> {
        match self.begin_turn(node, &item).await? {
            Some(before) => self.finish_turn(node, before).await,
            None => Ok(TurnOutcome::Queued),
        }
    }

    pub(crate) async fn begin_turn(
        &mut self,
        node: &Node,
        item: &InboxItem,
    ) -> Result<Option<u64>> {
        if matches!(item, InboxItem::SubmitMessage(_) | InboxItem::Steer(_)) {
            let runner = self.runner()?;
            if matches!(
                state(&self.open.scope).await?.harness_uncertainty(),
                Some(octoii_core::harness::HarnessUncertainty::Interaction)
            ) {
                return Err(Error::InvalidService(
                    "reconcile the previous provider interaction before sending another turn",
                ));
            }
            if matches!(
                runner.metadata.driver_binding,
                octoii_core::driver::DriverBinding::OctoiiNative
            ) {
                match runner.provider(&runner.metadata.model).await {
                    Ok(_) => {}
                    Err(Error::MissingProvider(_)) => {
                        self.queue(node, item).await?;
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        let reader = self.open.scope.reader();
        let snapshot = reader.snapshot().await?;
        let before = ReadScopeCx::at(reader, &snapshot).event_cursor().await?;
        self.queue(node, item).await?;
        match self.acquire_for_turn().await {
            Ok(_) => Ok(Some(before)),
            Err(DurableError::LeaseUnavailable(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn acquire_for_turn(&mut self) -> siphon_durable::Result<u64> {
        let previous_epoch = self.epoch();
        let result = self.engine.acquire().await;
        let Err(DurableError::LeaseUnavailable(info)) = &result else {
            return result;
        };
        if previous_epoch.is_some() {
            return result;
        }
        let Some(expires_at) = local_lease_expires_at(&self.open.scope, info.as_deref()).await?
        else {
            return result;
        };
        // The inbox is already durable when restarting behind our previous lease.
        self.clock.sleep_until(expires_at).await;
        self.engine.acquire().await
    }

    pub(crate) async fn stage_approval(
        &mut self,
        node: &Node,
        approval: ApprovalSubmission,
    ) -> Result<Option<u64>> {
        approval.require_current(self.open.scope.id())?;
        let owned = match self.acquire_for_turn().await {
            Ok(epoch) => Some(epoch),
            Err(DurableError::LeaseUnavailable(_)) => None,
            Err(error) => return Err(error.into()),
        };
        let scope = &*self.open.scope;
        let reader = scope.reader();
        let snapshot = reader.snapshot().await?;
        let read = ReadScopeCx::at(reader, &snapshot);
        let lease = snapshot
            .head()
            .and_then(|head| head.lease)
            .filter(|lease| lease.expires_at.physical_ms > self.clock.now_ms())
            .ok_or(ApprovalError::NoActiveEpoch)?;
        if owned.is_some_and(|epoch| lease.epoch != epoch || lease.owner != scope.writer()) {
            return Err(DurableError::EpochFenced(
                snapshot.head().map(FenceInfo::from_head).map(Box::new),
            )
            .into());
        }
        let cursor = read.event_cursor().await?;
        let item = crate::approval::sign_approval(
            node.profile(),
            scope,
            &snapshot,
            lease.epoch,
            &approval,
            node.hub_client(),
        )
        .await?;
        approval.require_current(scope.id())?;
        submit_inbox(scope, node.profile().timestamp(), &item).await?;
        Ok(owned.map(|_| cursor))
    }

    pub(crate) async fn finish_turn(
        &mut self,
        node: &Rc<Node>,
        before: u64,
    ) -> Result<TurnOutcome> {
        self.drive(node).await?;
        let reader = self.open.scope.reader();
        let snapshot = reader.snapshot().await?;
        let events = events_since(&ReadScopeCx::at(reader, &snapshot), before).await?;
        Ok(TurnOutcome::Complete(events))
    }

    pub(crate) async fn queue(&mut self, node: &Node, item: &InboxItem) -> Result<()> {
        let scope = self.open.scope.as_ref();
        let profile = node.profile();
        match submit_inbox(scope, profile.timestamp(), item).await {
            Ok(_) => Ok(()),
            Err(error) if expired_local_lease(scope, self.clock, &error).await? => {
                // A same-owner inbox commit after expiry requires a new epoch.
                self.engine.acquire().await?;
                submit_inbox(scope, profile.timestamp(), item).await?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) async fn revert_checkpoint(&mut self, turn_id: u64) -> Result<()> {
        let open = self.open;
        let scope = open.scope.as_ref();
        let snapshot = scope.reader().snapshot().await?;
        state_at(scope, &snapshot).await?.ensure_revert_ready()?;
        let pin = octoii_core::agent::turn_checkpoint(turn_id)?;
        if !snapshot.retained_roots().contains_key(pin.name()) {
            return Err(octoii_core::agent::AgentError::UnknownCheckpoint(turn_id).into());
        }
        let epoch = self.acquire_for_turn().await?;
        octoii_core::agent::revert_thread_checkpoint(scope, turn_id, epoch, &self.clock).await?;
        Ok(())
    }

    pub(crate) async fn configure(&mut self, node: &Node, model: String, mode: Mode) -> Result<()> {
        let scope = self.open.scope.as_ref();
        loop {
            let mut tx = scope.begin().await?;
            let state = state_at(scope, tx.snapshot()).await?;
            if !matches!(state.phase, AgentPhase::Idle | AgentPhase::Dormant) {
                return Err(Error::InvalidService(
                    "finish the current turn before changing its setup",
                ));
            }
            let foreign = tx
                .snapshot()
                .head()
                .and_then(|head| head.lease)
                .is_some_and(|lease| lease.owner != scope.writer());
            if foreign {
                tx = scope.begin_non_fenced().await?;
            }
            let raw_metadata = metadata_at(self.open, tx.snapshot()).await?;
            let mut metadata: ThreadMeta = decode(raw_metadata.as_ref())?;
            if matches!(
                metadata.driver_binding,
                octoii_core::driver::DriverBinding::OctoiiNative
            ) && octoii_ai::catalogue::split_reference(&model).is_none()
            {
                return Err(Error::UnknownModel(model));
            }
            metadata.model.clone_from(&model);
            metadata.mode = mode;
            tx.put(META, encode(&metadata)?)?;
            let at = node.profile().commit_time(tx.snapshot())?;
            let result = if foreign {
                scope
                    .commit_non_fenced(tx, at, &thread_policies(), Durability::FullSync)
                    .await
            } else {
                scope.commit(tx, at, Durability::FullSync).await
            };
            match result {
                Ok(_) => {
                    self.close().await;
                    return Ok(());
                }
                Err(DbError::Conflict(_)) => {}
                Err(DbError::Store(StoreError::EpochFenced(ref fence)))
                    if !foreign
                        && local_lease_expires_at(scope, fence.as_deref())
                            .await?
                            .is_some_and(|expires_at| expires_at <= self.clock.now_ms()) =>
                {
                    if self.engine.handler().prepared.borrow().is_none() {
                        // Recovery uses the state machine. No reviewer effect runs here.
                        self.prepare(node, None).await?;
                    }
                    self.engine.acquire().await?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(crate) async fn delete(&mut self, node: &Rc<Node>) -> Result<()> {
        if matches!(
            self.submit(node, InboxItem::DiscardThread).await?,
            TurnOutcome::Queued
        ) {
            let snapshot = self.open.scope.reader().snapshot().await?;
            let fence = snapshot.head().map(FenceInfo::from_head).map(Box::new);
            return Err(DurableError::LeaseUnavailable(fence).into());
        }
        self.runner()?
            .registrar
            .thread_deleted(&self.open.summary.id)
            .await
            .map_err(Error::Extension)?;
        node.profile().delete_thread(&self.open.summary.id).await
    }

    pub(crate) async fn drive(&mut self, node: &Rc<Node>) -> Result<()> {
        let runner = self.runner()?;
        self.engine.acquire().await?;
        let scope = &self.open.scope;
        let profile = node.profile();
        if let Some(hub) = &runner.hub {
            profile.merge_thread_proposals(scope, hub).await?;
        }
        let clock = self.clock;
        let reader = scope.reader();
        let snapshot = reader.snapshot().await?;
        let cursor = ReadScopeCx::at(reader, &snapshot).event_cursor().await?;
        let mut watch = scope.reader().watch_range(KeyRange::prefix(INBOX)).await?;
        forward_inbox(scope, &clock).await?;
        let forwarding = async {
            loop {
                watch.recv().await?.ok_or(Error::UnsupportedTarget)?;
                forward_inbox(scope, &clock).await?;
            }
        };
        // Keep the durable runner's state on the heap while the session waits on other work.
        tokio::select! {
            result = Box::pin(self.engine.run()) => result?,
            result = forwarding => { let result: Result<()> = result; result?; },
            result = await_quiescence(scope, clock, &self.open.live, cursor) => result?,
        }
        let router = ProfileRouter(node);
        match self.engine.flush_signals(&router).await {
            Ok(_) | Err(DurableError::LeaseUnavailable(_)) => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(root) = runner.effective_root.as_deref()
            && runner.workspace_host == profile.device_id()
            && matches!(
                state(scope).await?.phase,
                AgentPhase::Idle | AgentPhase::Dormant
            )
            && let Err(error) = profile
                .finish_workspace_baseline(&self.open.summary.id, root)
                .await
        {
            tracing::warn!(thread = %self.open.summary.id, %error, "could not freeze workspace changes");
        }
        profile
            .refresh_summary(&self.open.summary.id, scope)
            .await?;
        runner.blobs.release_published_blobs();
        Ok(())
    }
}

fn same_provider_configuration(previous: &ThreadMeta, next: &ThreadMeta) -> bool {
    use octoii_core::driver::DriverBinding;

    let (
        DriverBinding::External {
            instance: first, ..
        },
        DriverBinding::External {
            instance: second, ..
        },
    ) = (&previous.driver_binding, &next.driver_binding)
    else {
        return false;
    };
    first == second
        && previous.mode == next.mode
        && previous.model == next.model
        && previous.workspace_id == next.workspace_id
        && previous.audience == next.audience
}

async fn metadata_at(open: &OpenThread, snapshot: &ScopeSnapshot) -> Result<Value> {
    open.scope
        .reader()
        .get(snapshot, META)
        .await?
        .ok_or_else(|| Error::UnknownThread(open.summary.id.clone()))
}

async fn local_lease_expires_at<R: RefStore>(
    scope: &ExecutionScope<R>,
    observed: Option<&FenceInfo>,
) -> siphon_db::Result<Option<u64>> {
    let lease = match observed {
        Some(info) => info.lease,
        None => scope
            .reader()
            .snapshot()
            .await?
            .head()
            .and_then(|head| head.lease),
    };
    Ok(lease
        .filter(|lease| lease.owner == scope.writer())
        .map(|lease| lease.expires_at.physical_ms))
}

async fn events_since<S: DurableReader>(
    read: &ReadScopeCx<'_, S>,
    cursor: u64,
) -> Result<Vec<(u64, ThreadEvent)>> {
    read.read_events_since(cursor)
        .await?
        .into_iter()
        .map(|(seq, value)| Ok((seq, decode(&value)?)))
        .collect()
}

pub(crate) async fn state<R: RefStore>(scope: &ExecutionScope<R>) -> Result<AgentState> {
    let snapshot = scope.reader().snapshot().await?;
    state_at(scope, &snapshot).await
}

pub(crate) async fn state_at(
    scope: &impl DurableReader,
    snapshot: &ScopeSnapshot,
) -> Result<AgentState> {
    Ok(scope
        .get_at(snapshot, STATE)
        .await?
        .map(|v| decode(v.as_ref()))
        .transpose()?
        .unwrap_or_default())
}

pub(crate) async fn expired_local_lease<R: RefStore>(
    scope: &ExecutionScope<R>,
    clock: HostClock,
    error: &octoii_core::agent::AgentError,
) -> Result<bool> {
    let octoii_core::agent::AgentError::Db(DbError::Store(StoreError::EpochFenced(fence))) = error
    else {
        return Ok(false);
    };
    Ok(local_lease_expires_at(scope, fence.as_deref())
        .await?
        .is_some_and(|expires_at| expires_at <= clock.now_ms()))
}

async fn has_inbound_work(
    scope: &impl DurableReader,
    snapshot: &ScopeSnapshot,
    state: &AgentState,
    now_ms: u64,
) -> Result<bool> {
    if has_pending_input(scope, snapshot, state).await? {
        return Ok(true);
    }
    let mut due = KeyRange::prefix(ALARMS);
    if let Some(after_now) = now_ms.checked_add(1) {
        due.upper = Bound::Excluded(Bytes::from([ALARMS, &after_now.to_be_bytes()].concat()));
    }
    has_rows(scope, snapshot, due).await
}

async fn has_pending_input(
    scope: &impl DurableReader,
    snapshot: &ScopeSnapshot,
    state: &AgentState,
) -> Result<bool> {
    if !state.pending_effects.is_empty()
        || matches!(
            state.phase,
            AgentPhase::RunningLlm | AgentPhase::RunningTools
        )
    {
        return Ok(true);
    }
    for prefix in [INBOX, SIGNALS] {
        if has_rows(scope, snapshot, KeyRange::prefix(prefix)).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn has_rows(
    scope: &impl DurableReader,
    snapshot: &ScopeSnapshot,
    range: KeyRange,
) -> Result<bool> {
    Ok(!scope.range_at(snapshot, range).await?.is_empty())
}

pub(crate) struct WorkInspection {
    pub(crate) lease: Option<siphon_store::Lease>,
    pub(crate) ready_at: Option<u64>,
    pub(crate) alarm: Option<AlarmRecord>,
}

pub(crate) async fn inspect_work<R: RefStore>(
    scope: &ExecutionScope<R>,
    now_ms: u64,
    metrics: &impl MetricsSink,
) -> Result<WorkInspection> {
    let snapshot = scope.reader().snapshot_measured(metrics).await?;
    let state = state_at(scope, &snapshot).await?;
    let next_alarm = scope
        .reader()
        .range(&snapshot, KeyRange::prefix(ALARMS))
        .await?
        .first_key_value()
        .map(|(key, _)| {
            let at = key[ALARMS.len()..]
                .first_chunk()
                .ok_or(DurableError::InvalidRecord("alarm key"))?;
            Ok::<_, DurableError>(u64::from_be_bytes(*at))
        })
        .transpose()?;
    let ready_at = if state.needs_settlement_rearm()
        || has_pending_input(scope, &snapshot, &state).await?
        || has_rows(scope, &snapshot, KeyRange::prefix(OUTBOX)).await?
    {
        Some(now_ms)
    } else {
        next_alarm
    };
    Ok(WorkInspection {
        lease: snapshot.head().and_then(|head| head.lease),
        ready_at,
        alarm: snapshot.head().map(|head| AlarmRecord {
            scope: scope.id(),
            version: AlarmVersion {
                epoch: head.epoch,
                seq: head.seq,
            },
            next_at_ms: next_alarm,
        }),
    })
}

async fn await_quiescence(
    scope: &ExecutionScope,
    clock: HostClock,
    live: &LiveEventBus,
    mut cursor: u64,
) -> Result<()> {
    let mut watch = scope.watch_refs();
    loop {
        let reader = scope.reader();
        let snapshot = reader.snapshot().await?;
        let read = ReadScopeCx::at(reader, &snapshot);
        let state = state_at(scope, &snapshot).await?;
        let head_cursor = read.event_cursor().await?;
        if head_cursor > cursor {
            for (seq, event) in events_since(&read, cursor).await? {
                if let Some((generation, watermark)) = event.live_commit(seq) {
                    live.commit_turn(generation, watermark);
                } else if state.completed_turn == Some(seq)
                    && matches!(event, ThreadEvent::InterruptNotice { .. })
                {
                    live.commit_turn(seq.checked_sub(1), 0);
                }
            }
            cursor = head_cursor;
        }
        if !has_inbound_work(scope, &snapshot, &state, clock.now_ms()).await? {
            return Ok(());
        }
        watch.recv().await.ok_or(Error::UnsupportedTarget)?;
    }
}

struct ProfileRouter<'a>(&'a Rc<Node>);
impl SignalRouter for ProfileRouter<'_> {
    async fn send(&self, signal: siphon_durable::RoutedSignal) -> siphon_durable::Result<()> {
        self.0
            .deliver_signal(signal)
            .await
            .map_err(|error| siphon_durable::HandlerError::new(error.to_string()).into())
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::{
        LocalProfile, NodeConfig,
        node::tests::{TestHost, call, message, models, response, words},
    };
    use octoii_client::NewThread;
    use octoii_core::{
        agent::{ApprovalDecision, ApprovalIntent, ScriptCheckpoint, script_key},
        permissions::{Mode, Sandbox},
    };
    use serde_json::json;
    use siphon_db::BlobStore;

    #[tokio::test]
    async fn script_approval_restart_and_always_grant_use_one_durable_permission_path() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("work");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("input.txt"), "payload").unwrap();
        let code = "const initial = [Math.random(),Date.now()]; await tools.shell.process({action:'run',command:'mkdir once'}); const file=await tools.fs.read({path:'input.txt'}); text(initial); return file.text;";
        let (models, transport, references) = models(vec![
            response(call("execute", "script", json!({"code":code}))),
            response(words("done")),
            response(call(
                "shell.process",
                "next",
                json!({"action":"run","command":"mkdir twice"}),
            )),
            response(words("done again")),
        ]);
        let profile = LocalProfile::init(&root.path().join("profile"))
            .await
            .unwrap();
        let summary = profile
            .create_thread(NewThread {
                title: "replay".into(),
                model: references[0].clone(),
                workspace: Some(workspace.clone()),
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let device = profile.device_id();
        let project = summary.workspace_id.clone().unwrap();
        let node = Rc::new(
            Node::new(
                profile,
                NodeConfig {
                    lease: NonZeroU64::new(2_000).unwrap(),
                    reviewer_model: None,
                    ..NodeConfig::default()
                },
                Rc::new(TestHost {
                    sandbox: Sandbox::Unconfined,
                }),
            )
            .with_models(models),
        );
        let thread = node.open_thread(&summary.id).await.unwrap();
        let mut session = node.thread_session(&thread).await.unwrap();
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.submit(&node, message(device, "run the script")),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(first, TurnOutcome::Complete(_)));
        assert!(!workspace.join("once").exists());
        let before = state(&thread.scope).await.unwrap();
        assert!(
            before.pending_approval.is_some(),
            "state={before:#?} history={:#?}",
            node.profile().history(&summary.id).await.unwrap()
        );
        let approval = before.pending_approval.unwrap();
        assert!(before.active_scripts.contains_key("script"));
        let reader = thread.scope.reader();
        let snapshot = reader.snapshot().await.unwrap();
        let key = script_key("script");
        let checkpoint: ScriptCheckpoint =
            decode(reader.get(&snapshot, &key).await.unwrap().unwrap().as_ref()).unwrap();
        let source = BlobStore::new(reader.chunks(), snapshot.crypto())
            .read_range(
                &siphon_db::BlobCap(checkpoint.source.clone()),
                0,
                code.len(),
            )
            .await
            .unwrap();
        assert_eq!(source, code);
        assert_eq!(checkpoint.history.batches, 0);
        session.close().await;
        drop(session);
        let expires_at = snapshot
            .head()
            .unwrap()
            .lease
            .unwrap()
            .expires_at
            .physical_ms;
        assert!(node.profile().clock().now_ms() < expires_at);
        let mut resumed = node.thread_session(&thread).await.unwrap();
        let intent = ApprovalIntent::respond(&approval, ApprovalDecision::Always, None).unwrap();
        let before = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            resumed.stage_approval(&node, intent.into()),
        )
        .await
        .unwrap()
        .unwrap()
        .expect("cold approval queued");
        assert_ne!(resumed.epoch(), snapshot.head().map(|head| head.epoch));
        let completion = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            resumed.finish_turn(&node, before),
        )
        .await
        .unwrap()
        .unwrap();
        let TurnOutcome::Complete(events) = completion else {
            panic!("resumption queued")
        };
        assert!(workspace.join("once").is_dir());
        assert!(events.iter().any(|(_,event)|matches!(event,ThreadEvent::ToolResult {call_id,output,..} if call_id=="script"&&output["return"]=="payload")));
        assert!(
            state(&thread.scope)
                .await
                .unwrap()
                .active_scripts
                .is_empty()
        );
        let snapshot = reader.snapshot().await.unwrap();
        assert!(reader.get(&snapshot, &key).await.unwrap().is_none());
        assert_eq!(
            node.profile().grants(&project).await.unwrap().commands,
            ["mkdir *"]
        );
        let next = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            resumed.submit(&node, message(device, "create the next folder")),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(next, TurnOutcome::Complete(_)));
        assert!(workspace.join("twice").exists());
        assert_eq!(transport.requests.lock().unwrap().len(), 4);
        let last = state(&thread.scope).await.unwrap();
        assert_eq!(last.phase, AgentPhase::Idle);
        assert!(last.pending_approval.is_none());
    }

    #[tokio::test]
    async fn two_execute_calls_in_one_turn_resume_from_independent_checkpoints() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("work");
        std::fs::create_dir(&workspace).unwrap();
        let execute = |id: &str| {
            call(
                "execute",
                id,
                json!({"code":format!(
                    "await tools.shell.process({{action:'run',command:'mkdir {id}'}}); return '{id}';"
                )}),
            )[0]
            .clone()
        };
        let (models, _, references) = models(vec![
            response(json!([execute("left"), execute("right")])),
            response(words("both completed")),
        ]);
        let profile = LocalProfile::init(&root.path().join("profile"))
            .await
            .unwrap();
        let device = profile.device_id();
        let summary = profile
            .create_thread(NewThread {
                title: "parallel scripts".into(),
                model: references[0].clone(),
                workspace: Some(workspace.clone()),
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let node = Rc::new(
            Node::new(
                profile,
                NodeConfig::default(),
                Rc::new(TestHost {
                    sandbox: Sandbox::Unconfined,
                }),
            )
            .with_models(models),
        );
        let thread = node.open_thread(&summary.id).await.unwrap();
        let mut session = node.thread_session(&thread).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.submit(&node, message(device, "run both scripts")),
        )
        .await
        .unwrap()
        .unwrap();
        let suspended = state(&thread.scope).await.unwrap();
        assert_eq!(suspended.phase, AgentPhase::WaitingApproval);
        assert_eq!(
            suspended
                .active_scripts
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["left", "right"]
        );
        let reader = thread.scope.reader();
        let snapshot = reader.snapshot().await.unwrap();
        for id in ["left", "right"] {
            let checkpoint = reader
                .get(&snapshot, &script_key(id))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                decode::<ScriptCheckpoint>(checkpoint.as_ref())
                    .unwrap()
                    .history
                    .batches,
                0
            );
        }

        let first_approval = suspended.pending_approval.unwrap();
        let epoch = session.epoch().unwrap();
        let runner = session.runner().unwrap();
        session.prepare(&node, None).await.unwrap();
        assert!(Rc::ptr_eq(&runner, &session.runner().unwrap()));
        let old_runner = Rc::downgrade(&runner);
        drop(runner);
        session.close().await;
        assert!(old_runner.upgrade().is_none());
        session
            .prepare(&node, Some(references[0].clone()))
            .await
            .unwrap();
        let reloaded = session.runner().unwrap();
        assert_eq!(reloaded.reviewer.as_deref(), Some(references[0].as_str()));
        assert_eq!(session.epoch(), Some(epoch));
        let approve = |request: &octoii_core::agent::ApprovalRequest| {
            ApprovalIntent::respond(request, ApprovalDecision::Approve, None).unwrap()
        };
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let before = session
                .stage_approval(&node, approve(&first_approval).into())
                .await
                .unwrap()
                .unwrap();
            session.finish_turn(&node, before).await
        })
        .await
        .unwrap()
        .unwrap();
        let TurnOutcome::Complete(events) = first else {
            panic!("first approval queued")
        };
        assert_eq!(session.epoch(), Some(epoch));
        let first_script = events
            .iter()
            .find_map(|(_, event)| match event {
                ThreadEvent::ToolResult {
                    call_id,
                    output,
                    is_error: false,
                    ..
                } if output["return"] == call_id.as_str() => Some(call_id.as_str()),
                _ => None,
            })
            .unwrap();
        let waiting = state(&thread.scope).await.unwrap();
        assert_eq!(waiting.active_scripts.len(), 1);
        assert!(!waiting.active_scripts.contains_key(first_script));
        assert!(workspace.join(first_script).is_dir());
        let second_approval = waiting.pending_approval.unwrap();
        assert_ne!(first_approval.id, second_approval.id);
        let snapshot = reader.snapshot().await.unwrap();
        assert!(
            reader
                .get(&snapshot, &script_key(first_script))
                .await
                .unwrap()
                .is_none()
        );
        let other = waiting.active_scripts.keys().next().unwrap();
        assert!(
            reader
                .get(&snapshot, &script_key(other))
                .await
                .unwrap()
                .is_some()
        );
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let before = session
                .stage_approval(&node, approve(&second_approval).into())
                .await
                .unwrap()
                .unwrap();
            session.finish_turn(&node, before).await
        })
        .await
        .unwrap()
        .unwrap();
        let TurnOutcome::Complete(events) = second else {
            panic!("second approval queued")
        };
        assert!(events.iter().any(|(_, event)| matches!(event,
            ThreadEvent::ToolResult { call_id, output, is_error: false, .. }
                if call_id == other && output["return"] == other.as_str())));
        assert!(workspace.join(other).is_dir());
        let finished = state(&thread.scope).await.unwrap();
        assert_eq!(finished.phase, AgentPhase::Idle);
        assert!(finished.active_scripts.is_empty());
        let snapshot = reader.snapshot().await.unwrap();
        assert!(
            reader
                .get(&snapshot, &script_key(other))
                .await
                .unwrap()
                .is_none()
        );
    }
}
