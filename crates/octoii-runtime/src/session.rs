//! A thread's leased execution, inbox forwarding and durable turn outcomes.
use std::{ops::Bound, rc::Rc};

use bytes::Bytes;
use octoii_core::{
    agent::{
        AgentMachine, AgentPhase, AgentState, InboxItem, ThreadEvent, forward_inbox, submit_inbox,
    },
    catalog::ThreadSummary,
    schema::{EVENTS, INBOX, STATE, decode, event_key},
    stream::LiveEventBus,
};
use siphon_db::{KeyRange, ScopeSnapshot};
use siphon_durable::{Clock, DurableEngine, DurableError, DurableScope, SignalRouter};
use siphon_store::{RefStore, StoreError};
use siphon_tokio::TokioClock;

use crate::{Error, ExecutionScope, Node, Result, runner::ThreadRunner};

// Siphon v0.0.3 has no read-only work inspector. These ranges only inspect
// its durable queues. All mutations run through DurableEngine.
const SIGNALS: &[u8] = b"\x00siphon/signal/";
const ALARMS: &[u8] = b"\x00siphon/alarm/";
const OUTBOX: &[u8] = b"\x00siphon/outbox/";

pub enum TurnOutcome {
    Queued,
    Complete(Vec<(u64, ThreadEvent)>),
}

pub struct OpenThread {
    pub summary: ThreadSummary,
    pub scope: Rc<ExecutionScope>,
    pub live: LiveEventBus,
}
type Engine<'a> = DurableEngine<'a, ExecutionScope, AgentMachine, TokioClock, ThreadRunner>;
pub struct ThreadSession<'a> {
    pub(crate) engine: Engine<'a>,
    pub(crate) runner: ThreadRunner,
    pub(crate) node: &'a Node,
    pub(crate) thread: &'a ThreadSummary,
}
impl ThreadSession<'_> {
    pub(crate) async fn close(self) {
        if let Err(error) = self.runner.registrar.session_closed().await {
            tracing::warn!(thread = %self.thread.id, %error, "session cleanup failed");
        }
    }

    pub async fn submit(&mut self, item: InboxItem) -> Result<TurnOutcome> {
        match self.begin_turn(&item).await? {
            Some(before) => self.finish_turn(before).await,
            None => Ok(TurnOutcome::Queued),
        }
    }

    pub(crate) async fn begin_turn(&mut self, item: &InboxItem) -> Result<Option<u64>> {
        if matches!(&item, InboxItem::SubmitMessage(_) | InboxItem::Steer(_)) {
            match self.runner.provider(&self.runner.metadata.model).await {
                Ok(_) => {}
                Err(Error::MissingProvider(_)) => {
                    self.queue(item).await?;
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        if self.acquire_for_turn().await?.is_none() {
            self.queue(item).await?;
            return Ok(None);
        }
        let before = state(&self.runner.scope).await?.next_seq;
        submit_inbox(&self.runner.scope, self.runner.profile.timestamp(), item).await?;
        Ok(Some(before))
    }

    async fn acquire_for_turn(&mut self) -> Result<Option<u64>> {
        if let Some(epoch) = self.engine.acquire().await? {
            return Ok(Some(epoch));
        }
        let snapshot = self.runner.scope.reader().snapshot().await?;
        let Some(lease) = snapshot
            .head()
            .and_then(|head| head.lease)
            .filter(|lease| lease.owner == self.runner.profile.device_id())
        else {
            return Ok(None);
        };
        // A fresh session cannot reuse its device's preceding fenced epoch.
        self.runner
            .profile
            .clock()
            .sleep_until(lease.expires_at.physical_ms)
            .await;
        Ok(self.engine.acquire().await?)
    }

    pub(crate) async fn finish_turn(&mut self, before: u64) -> Result<TurnOutcome> {
        self.drive().await?;
        let snapshot = self.runner.scope.reader().snapshot().await?;
        let events = events_from(&self.runner.scope, &snapshot, before).await?;
        Ok(TurnOutcome::Complete(events))
    }
    pub(crate) async fn queue(&mut self, item: &InboxItem) -> Result<()> {
        let scope = Rc::clone(&self.runner.scope);
        match submit_inbox(&scope, self.runner.profile.timestamp(), item).await {
            Ok(_) => Ok(()),
            Err(error)
                if expired_local_lease(&scope, self.runner.profile.clock(), &error).await? =>
            {
                // A same-owner inbox commit after expiry requires a new epoch.
                if self.engine.acquire().await?.is_none() {
                    return Err(DurableError::LeaseUnavailable.into());
                }
                submit_inbox(&scope, self.runner.profile.timestamp(), item).await?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
    pub async fn delete(&mut self) -> Result<()> {
        if matches!(self.submit(InboxItem::Cancel).await?, TurnOutcome::Queued) {
            return Err(DurableError::LeaseUnavailable.into());
        }
        self.runner
            .registrar
            .thread_deleted(&self.thread.id)
            .await
            .map_err(Error::Extension)?;
        self.runner.profile.delete_thread(&self.thread.id).await
    }

    pub(crate) async fn drive(&mut self) -> Result<()> {
        if self.engine.acquire().await?.is_none() {
            return Err(DurableError::LeaseUnavailable.into());
        }
        let scope = Rc::clone(&self.runner.scope);
        if let Some(hub) = &self.runner.hub {
            self.runner
                .profile
                .merge_thread_proposals(&scope, hub)
                .await?;
        }
        let clock = self.runner.profile.clock();
        let next_seq = state(&scope).await?.next_seq;
        let forwarding = async {
            let mut watch = scope.reader().watch_range(KeyRange::prefix(INBOX)).await?;
            loop {
                forward_inbox(&scope, &clock).await?;
                watch.recv().await?.ok_or(Error::UnsupportedTarget)?;
            }
        };
        tokio::select! {
            result = self.engine.run() => result?,
            result = forwarding => { let result: Result<()> = result; result?; },
            result = await_quiescence(&scope, clock, &self.runner.live, next_seq) => result?,
        }
        let router = ProfileRouter(self.node);
        match self.engine.flush_signals(&router).await {
            Ok(_) | Err(DurableError::LeaseUnavailable) => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(root) = self.runner.effective_root.as_deref()
            && self.runner.workspace_host == self.runner.profile.device_id()
            && matches!(
                state(&scope).await?.phase,
                AgentPhase::Idle | AgentPhase::Dormant
            )
            && let Err(error) = self
                .runner
                .profile
                .finish_workspace_baseline(&self.thread.id, root)
                .await
        {
            tracing::warn!(thread = %self.thread.id, %error, "could not freeze workspace changes");
        }
        self.runner
            .profile
            .refresh_summary(&self.thread.id, &scope)
            .await?;
        self.runner.blobs.release_published_blobs();
        Ok(())
    }
}

async fn events_from(
    scope: &ExecutionScope,
    snapshot: &ScopeSnapshot,
    from: u64,
) -> Result<Vec<(u64, ThreadEvent)>> {
    scope
        .reader()
        .range(
            snapshot,
            KeyRange {
                lower: Bound::Included(event_key(from)),
                upper: KeyRange::prefix(EVENTS).upper,
            },
        )
        .await?
        .into_iter()
        .map(|(key, value)| {
            let seq = key
                .strip_prefix(EVENTS)
                .and_then(|suffix| suffix.try_into().ok())
                .map(u64::from_be_bytes)
                .ok_or(Error::InvalidService("invalid timeline key"))?;
            Ok((seq, decode(&value)?))
        })
        .collect()
}

pub(crate) async fn state<R: RefStore>(scope: &ExecutionScope<R>) -> Result<AgentState> {
    let snapshot = scope.reader().snapshot().await?;
    state_at(scope, &snapshot).await
}

async fn state_at<R: RefStore>(
    scope: &ExecutionScope<R>,
    snapshot: &ScopeSnapshot,
) -> Result<AgentState> {
    Ok(scope
        .reader()
        .get(snapshot, STATE)
        .await?
        .map(|v| decode(v.as_ref()))
        .transpose()?
        .unwrap_or_default())
}

pub(crate) async fn expired_local_lease<R: RefStore>(
    scope: &ExecutionScope<R>,
    clock: TokioClock,
    error: &octoii_core::agent::AgentError,
) -> Result<bool> {
    if !matches!(
        error,
        octoii_core::agent::AgentError::Db(siphon_db::DbError::Store(StoreError::EpochFenced))
    ) {
        return Ok(false);
    }
    let snapshot = scope.reader().snapshot().await?;
    Ok(snapshot
        .head()
        .and_then(|head| head.lease)
        .is_some_and(|lease| {
            lease.owner == scope.writer() && lease.expires_at.physical_ms <= clock.now_ms()
        }))
}

async fn has_inbound_work<R: RefStore>(
    scope: &ExecutionScope<R>,
    snapshot: &ScopeSnapshot,
    state: &AgentState,
    now_ms: u64,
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
    let mut due = KeyRange::prefix(ALARMS);
    if let Some(after_now) = now_ms.checked_add(1) {
        due.upper = Bound::Excluded(Bytes::from([ALARMS, &after_now.to_be_bytes()].concat()));
    }
    has_rows(scope, snapshot, due).await
}

async fn has_rows<R: RefStore>(
    scope: &ExecutionScope<R>,
    snapshot: &ScopeSnapshot,
    range: KeyRange,
) -> Result<bool> {
    Ok(!scope.reader().range(snapshot, range).await?.is_empty())
}

pub(crate) enum WorkStatus {
    Leased,
    Ready,
    Idle,
}

pub(crate) async fn inspect_work<R: RefStore>(
    scope: &ExecutionScope<R>,
    now_ms: u64,
) -> Result<WorkStatus> {
    let snapshot = scope.reader().snapshot().await?;
    if snapshot
        .head()
        .and_then(|head| head.lease)
        .is_some_and(|lease| lease.expires_at.physical_ms > now_ms)
    {
        return Ok(WorkStatus::Leased);
    }
    let state = state_at(scope, &snapshot).await?;
    if has_inbound_work(scope, &snapshot, &state, now_ms).await?
        || has_rows(scope, &snapshot, KeyRange::prefix(OUTBOX)).await?
    {
        Ok(WorkStatus::Ready)
    } else {
        Ok(WorkStatus::Idle)
    }
}

async fn await_quiescence(
    scope: &ExecutionScope,
    clock: TokioClock,
    live: &LiveEventBus,
    mut next_seq: u64,
) -> Result<()> {
    let mut watch = scope.watch_refs();
    loop {
        let snapshot = scope.reader().snapshot().await?;
        let state = state_at(scope, &snapshot).await?;
        if state.next_seq > next_seq {
            for (seq, event) in events_from(scope, &snapshot, next_seq).await? {
                if let Some((generation, watermark)) = event.live_commit(seq) {
                    live.commit_turn(generation, watermark);
                }
            }
            next_seq = state.next_seq;
        }
        if !has_inbound_work(scope, &snapshot, &state, clock.now_ms()).await? {
            return Ok(());
        }
        watch.recv().await.ok_or(Error::UnsupportedTarget)?;
    }
}

struct ProfileRouter<'a>(&'a Node);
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
        LocalProfile, NewThread, NodeConfig,
        node::tests::{TestHost, call, message, models, response, words},
    };
    use octoii_core::{
        agent::{ApprovalDecision, ApprovalResolution, ScriptCheckpoint, script_key},
        permissions::{Mode, Sandbox},
    };
    use serde_json::json;
    use siphon_db::BlobStore;
    use std::num::NonZeroU64;

    #[tokio::test]
    async fn script_approval_restart_and_always_grant_use_one_durable_permission_path() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("work");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("input.txt"), "payload").unwrap();
        let code = "const initial = [Math.random(),Date.now()]; await tools.shell({action:'run',command:'mkdir once'}); const file=await tools.read({path:'input.txt'}); text(initial); return file.text;";
        let (models, transport, references) = models(vec![
            response(call("execute", "script", json!({"code":code}))),
            response(words("done")),
            response(call(
                "shell",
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
        let node = Node::new(
            profile,
            NodeConfig {
                lease: NonZeroU64::new(500).unwrap(),
                reviewer_model: None,
            },
            Rc::new(TestHost {
                sandbox: Sandbox::Unconfined,
            }),
        )
        .with_models(models);
        let thread = node.open_thread(&summary.id).await.unwrap();
        let mut session = node.thread_session(&thread).await.unwrap();
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.submit(message(device, "run the script")),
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
            .read_range(&checkpoint.source, 0, code.len())
            .await
            .unwrap();
        assert_eq!(source, code);
        assert!(checkpoint.batches.is_empty());
        session.close().await;
        assert!(
            snapshot
                .head()
                .unwrap()
                .lease
                .unwrap()
                .expires_at
                .physical_ms
                > node.profile().clock().now_ms()
        );
        let mut resumed = node.thread_session(&thread).await.unwrap();
        let completion = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            resumed.submit(InboxItem::ResolveApproval(ApprovalResolution {
                id: approval.id,
                decision: ApprovalDecision::Always,
                answer: None,
            })),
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
            resumed.submit(message(device, "create the next folder")),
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
                    "await tools.shell({{action:'run',command:'mkdir {id}'}}); return '{id}';"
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
        let node = Node::new(
            profile,
            NodeConfig::default(),
            Rc::new(TestHost {
                sandbox: Sandbox::Unconfined,
            }),
        )
        .with_models(models);
        let thread = node.open_thread(&summary.id).await.unwrap();
        let mut session = node.thread_session(&thread).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.submit(message(device, "run both scripts")),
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
            assert!(
                decode::<ScriptCheckpoint>(checkpoint.as_ref())
                    .unwrap()
                    .batches
                    .is_empty()
            );
        }

        let first_approval = suspended.pending_approval.unwrap().id;
        let approve = |id| {
            InboxItem::ResolveApproval(ApprovalResolution {
                id,
                decision: ApprovalDecision::Approve,
                answer: None,
            })
        };
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.submit(approve(first_approval.clone())),
        )
        .await
        .unwrap()
        .unwrap();
        let TurnOutcome::Complete(events) = first else {
            panic!("first approval queued")
        };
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
        let second_approval = waiting.pending_approval.unwrap().id;
        assert_ne!(first_approval, second_approval);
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
        let second = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.submit(approve(second_approval)),
        )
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
