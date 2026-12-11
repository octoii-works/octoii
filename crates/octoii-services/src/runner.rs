//! Userland service coordinator (`ServiceRunner`) built strictly above `OctoiiClient` (`octoii/v1`).
//!
//! Subscribes to kernel `events.watch`, tracks live host `PressureLevel`, drives `ScheduleEngine`
//! interval and event triggers over `proc.send` / `proc.spawn`, and supports hot-reloading
//! `~/.octoii/home/` merged JSONC config with plaintext-secret guardrails.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use octoii_client::OctoiiClient;
use octoii_core::{
    DeliveryMode, KernelEvent, KernelEventKind, PressureLevel, ProcInstance, SessionId,
};
use octoii_protocol::SendProcMessageRequest;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::home::{SyncedHomeError, load_merged_config};
use crate::schedule::{NotificationAction, ScheduleEngine, TriggerDecision, TriggerSpec};

/// Target action executed when a registered trigger transitions to [`TriggerDecision::Run`].
#[derive(Clone, Debug)]
pub struct TriggerAction {
    pub session_id: SessionId,
    pub target: Option<ProcInstance>,
    pub message: String,
    pub mode: DeliveryMode,
}

/// Thread-safe handle to a running userland [`ServiceRunner`] loop.
pub struct ServiceRunner {
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
    engine: Arc<Mutex<ScheduleEngine>>,
    config: Arc<Mutex<Value>>,
    octoii_root: PathBuf,
}

impl ServiceRunner {
    /// Starts the userland service loop over an authenticated `OctoiiClient`, loading the initial
    /// merged `octoii_root/home/octoii.jsonc` + `octoii_root/local.jsonc` config and subscribing
    /// to `events.watch`.
    pub async fn start(
        client: OctoiiClient,
        octoii_root: PathBuf,
        triggers: Vec<(TriggerSpec, TriggerAction)>,
        tick_interval: Duration,
    ) -> Result<Self, String> {
        let merged = load_merged_config(&octoii_root)
            .map_err(|e| format!("failed to load home config: {e}"))?;

        let mut engine = ScheduleEngine::new();
        let mut actions = BTreeMap::new();
        for (spec, action) in triggers {
            let id = spec.id.clone();
            engine.register(spec);
            actions.insert(id, action);
        }

        let (sub, mut event_rx) = client
            .events_watch(0, None)
            .await
            .map_err(|e| format!("events.watch failed: {e}"))?;
        let start_seq = sub.latest_seq;

        let engine = Arc::new(Mutex::new(engine));
        let config = Arc::new(Mutex::new(merged));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let loop_engine = Arc::clone(&engine);
        let loop_config = Arc::clone(&config);
        let loop_root = octoii_root.clone();

        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(tick_interval.max(Duration::from_millis(50)));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut current_pressure = PressureLevel::Normal;
            let mut last_config_mtime = config_fingerprint(&loop_root);

            loop {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => break,
                    maybe_ev = event_rx.recv() => {
                        let Some(ev) = maybe_ev else { break };
                        if ev.seq <= start_seq {
                            continue;
                        }
                        if let KernelEventKind::NodePressure { memory, cpu_io, disk } = ev.kind {
                            current_pressure = memory.max(cpu_io).max(disk);
                        }
                        if let Some(topic) = kernel_event_topic(&ev) {
                            let decisions = {
                                let Ok(mut guard) = loop_engine.lock() else { break };
                                guard.handle_event(topic, 0, ev.timestamp_ms, current_pressure)
                            };
                            execute_decisions(
                                &client,
                                &loop_engine,
                                &actions,
                                decisions,
                                ev.timestamp_ms,
                            ).await;
                        }
                    }
                    _ = ticker.tick() => {
                        let now_ms = current_unix_ms();
                        // Hot-reload ~/.octoii/home/ when file mtime changes (fail-safe on secret leak).
                        let next_fp = config_fingerprint(&loop_root);
                        if next_fp != last_config_mtime {
                            last_config_mtime = next_fp;
                            if let Ok(reloaded) = load_merged_config(&loop_root)
                                && let Ok(mut cfg) = loop_config.lock()
                            {
                                *cfg = reloaded;
                            }
                        }
                        let decisions = {
                            let Ok(mut guard) = loop_engine.lock() else { break };
                            guard.poll_interval_due(now_ms, current_pressure)
                        };
                        execute_decisions(&client, &loop_engine, &actions, decisions, now_ms).await;
                    }
                }
            }
        });

        Ok(Self {
            shutdown_tx,
            task,
            engine,
            config,
            octoii_root,
        })
    }

    /// Returns the latest hot-reloaded merged JSONC configuration snapshot.
    pub fn current_config(&self) -> Value {
        self.config
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Value::Object(Default::default()))
    }

    /// Forces an immediate reload of `octoii_root/home/octoii.jsonc` + `octoii_root/local.jsonc`.
    pub fn reload_config(&self) -> Result<Value, SyncedHomeError> {
        let reloaded = load_merged_config(&self.octoii_root)?;
        if let Ok(mut guard) = self.config.lock() {
            *guard = reloaded.clone();
        }
        Ok(reloaded)
    }

    /// Returns a snapshot of the underlying deterministic [`ScheduleEngine`].
    pub fn snapshot_schedule(&self) -> ScheduleEngine {
        self.engine
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn execute_decisions(
    client: &OctoiiClient,
    engine: &Arc<Mutex<ScheduleEngine>>,
    actions: &BTreeMap<String, TriggerAction>,
    decisions: Vec<TriggerDecision>,
    now_ms: u64,
) {
    for decision in decisions {
        let TriggerDecision::Run {
            trigger_id,
            run_id,
            idempotency_key,
        } = decision
        else {
            continue;
        };
        let Some(action) = actions.get(&trigger_id) else {
            continue;
        };
        let result = client
            .proc_send(SendProcMessageRequest {
                session_id: action.session_id,
                target: action.target,
                text: action.message.clone(),
                mode: action.mode,
                idempotency_key: Some(idempotency_key),
                attribute_sender: false,
            })
            .await;
        let (succeeded, output_bytes) = match result {
            Ok(item) => (true, format!("queued:{}", item.id).into_bytes()),
            Err(err) => (false, format!("error:{err}").into_bytes()),
        };
        if let Ok(mut guard) = engine.lock() {
            let local_hour = ((now_ms / 3_600_000) % 24) as u8;
            let (_notify, _tripped): (NotificationAction, bool) = guard.record_outcome(
                &trigger_id,
                run_id,
                succeeded,
                &output_bytes,
                now_ms,
                local_hour,
            );
        }
    }
}

/// Maps a microkernel [`KernelEvent`] into a canonical RFC-0004 trigger topic string.
pub fn kernel_event_topic(event: &KernelEvent) -> Option<&'static str> {
    match &event.kind {
        KernelEventKind::ProcStarted { .. } => Some("proc.started"),
        KernelEventKind::ProcExited { .. } => Some("proc.exited"),
        KernelEventKind::ProcActivity { .. } => Some("proc.activity"),
        KernelEventKind::ProcResumeUpdated { .. } => Some("proc.resume_updated"),
        KernelEventKind::SessionUpdated { .. } => Some("session.updated"),
        KernelEventKind::AskOpened { .. } => Some("ask.opened"),
        KernelEventKind::AskReplied { .. } => Some("ask.replied"),
        KernelEventKind::ArtifactStored { .. } => Some("artifact.stored"),
        KernelEventKind::QueueEnqueued { .. } => Some("queue.enqueued"),
        KernelEventKind::QueueDelivered { .. } => Some("queue.delivered"),
        KernelEventKind::NodePressure { .. } => Some("node.pressure"),
        KernelEventKind::Osc7901Message { .. } => Some("osc.message"),
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn config_fingerprint(octoii_root: &std::path::Path) -> [Option<SystemTime>; 2] {
    [
        std::fs::metadata(octoii_root.join("home").join("octoii.jsonc"))
            .ok()
            .and_then(|m| m.modified().ok()),
        std::fs::metadata(octoii_root.join("local.jsonc"))
            .ok()
            .and_then(|m| m.modified().ok()),
    ]
}
