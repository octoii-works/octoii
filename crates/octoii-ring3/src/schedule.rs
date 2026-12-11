//! Ring 3 Schedule & event trigger deterministic guardrails (RFC-0004 §3).
//!
//! Pure deterministic state machine with zero ambient clock access: every time-dependent
//! decision receives an explicit `now_ms: u64` (or `local_hour: u8`).

use std::collections::BTreeMap;

use octoii_core::HostPressureLevel;
use serde::{Deserialize, Serialize};

/// Behavior when a trigger fires while an earlier run is still in flight.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum OverlapPolicy {
    #[default]
    Skip,
    Queue,
}

/// Notification policy after completing a trigger run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum NotifyPolicy {
    #[default]
    OnChange,
    OnError,
    Always,
}

/// Trigger source definition.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TriggerKind {
    Interval { every_ms: u64 },
    Event { topic: String },
}

/// Half-open `[start_hour, end_hour)` quiet window in 24-hour local time (supports wraparound e.g. `23..7`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuietHours {
    pub start_hour: u8,
    pub end_hour: u8,
}

impl QuietHours {
    /// Returns `true` if `hour_24` (0..=23) falls inside the quiet window `[start_hour, end_hour)`.
    pub fn contains_hour(&self, hour_24: u8) -> bool {
        if hour_24 >= 24 || self.start_hour >= 24 || self.end_hour > 24 {
            return false;
        }
        if self.start_hour == self.end_hour {
            return false;
        }
        if self.start_hour < self.end_hour {
            hour_24 >= self.start_hour && hour_24 < self.end_hour
        } else {
            hour_24 >= self.start_hour || hour_24 < self.end_hour
        }
    }
}

/// Declarative configuration for a scheduled interval or event trigger.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TriggerSpec {
    pub id: String,
    pub kind: TriggerKind,
    #[serde(default)]
    pub overlap: OverlapPolicy,
    #[serde(default)]
    pub notify: NotifyPolicy,
    #[serde(default = "default_max_consecutive_failures")]
    pub max_consecutive_failures: u32,
    #[serde(default = "default_max_chain_depth")]
    pub max_chain_depth: u32,
    #[serde(default)]
    pub cooldown_ms: u64,
    #[serde(default)]
    pub quiet_hours: Option<QuietHours>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl TriggerSpec {
    /// Creates an interval trigger with standard RFC-0004 defaults.
    pub fn interval(id: impl Into<String>, every_ms: u64) -> Self {
        Self {
            id: id.into(),
            kind: TriggerKind::Interval { every_ms },
            overlap: OverlapPolicy::default(),
            notify: NotifyPolicy::default(),
            max_consecutive_failures: default_max_consecutive_failures(),
            max_chain_depth: default_max_chain_depth(),
            cooldown_ms: 0,
            quiet_hours: None,
            enabled: true,
        }
    }

    /// Creates an event trigger with standard RFC-0004 defaults.
    pub fn event(id: impl Into<String>, topic: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: TriggerKind::Event {
                topic: topic.into(),
            },
            overlap: OverlapPolicy::default(),
            notify: NotifyPolicy::default(),
            max_consecutive_failures: default_max_consecutive_failures(),
            max_chain_depth: default_max_chain_depth(),
            cooldown_ms: 0,
            quiet_hours: None,
            enabled: true,
        }
    }
}

fn default_max_consecutive_failures() -> u32 {
    5
}

fn default_max_chain_depth() -> u32 {
    4
}

fn default_enabled() -> bool {
    true
}

/// Immutable history record produced when a trigger run completes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TriggerRunRecord {
    pub trigger_id: String,
    pub run_id: u64,
    pub started_ms: u64,
    pub finished_ms: u64,
    pub succeeded: bool,
    pub output_digest: [u8; 32],
}

/// Decision emitted by [`ScheduleEngine::poll_interval_due`] or [`ScheduleEngine::handle_event`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TriggerDecision {
    Run {
        trigger_id: String,
        run_id: u64,
        idempotency_key: String,
    },
    DeferredByPressure,
    SkippedOverlap,
    QueuedOverlap,
    PausedCircuitOpen,
    RejectedChainDepth,
    SkippedCooldown,
}

/// Notification disposition returned by [`ScheduleEngine::record_outcome`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum NotificationAction {
    Send { critical: bool },
    DeferQuietHours,
    Suppress,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct TriggerState {
    spec: TriggerSpec,
    next_due_ms: Option<u64>,
    last_triggered_ms: Option<u64>,
    active_run: Option<(u64, u64)>,
    queued_pending: bool,
    paused: bool,
    circuit_open: bool,
    paused_reported: bool,
    consecutive_failures: u32,
    last_output_digest: Option<[u8; 32]>,
    last_succeeded: Option<bool>,
    history: Vec<TriggerRunRecord>,
}

impl TriggerState {
    fn from_spec(spec: TriggerSpec) -> Self {
        let paused = !spec.enabled;
        Self {
            spec,
            next_due_ms: None,
            last_triggered_ms: None,
            active_run: None,
            queued_pending: false,
            paused,
            circuit_open: false,
            paused_reported: false,
            consecutive_failures: 0,
            last_output_digest: None,
            last_succeeded: None,
            history: Vec::new(),
        }
    }

    fn is_paused_or_open(&self) -> bool {
        !self.spec.enabled || self.paused || self.circuit_open
    }
}

fn default_next_run_id() -> u64 {
    1
}

/// Pure deterministic scheduler state machine for RFC-0004 interval and event triggers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduleEngine {
    triggers: BTreeMap<String, TriggerState>,
    #[serde(default = "default_next_run_id")]
    next_run_id: u64,
}

impl Default for ScheduleEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ScheduleEngine {
    /// Creates an empty deterministic scheduler engine.
    pub fn new() -> Self {
        Self {
            triggers: BTreeMap::new(),
            next_run_id: 1,
        }
    }

    /// Registers or replaces a trigger specification.
    pub fn register(&mut self, spec: TriggerSpec) {
        let id = spec.id.clone();
        self.triggers.insert(id, TriggerState::from_spec(spec));
    }

    /// Manually pauses a trigger by ID.
    pub fn pause(&mut self, id: &str) {
        if let Some(state) = self.triggers.get_mut(id)
            && !state.paused
        {
            state.paused = true;
            state.paused_reported = false;
        }
    }

    /// Resumes a paused or circuit-broken trigger, clearing failure count and opening the gate.
    pub fn resume(&mut self, id: &str) {
        if let Some(state) = self.triggers.get_mut(id) {
            state.spec.enabled = true;
            state.paused = false;
            state.circuit_open = false;
            state.paused_reported = false;
            state.consecutive_failures = 0;
        }
    }

    /// Returns recorded run history for `trigger_id`.
    pub fn history(&self, trigger_id: &str) -> &[TriggerRunRecord] {
        self.triggers
            .get(trigger_id)
            .map_or(&[], |s| s.history.as_slice())
    }

    /// Returns whether `trigger_id` currently has its circuit breaker tripped.
    pub fn is_circuit_open(&self, trigger_id: &str) -> bool {
        self.triggers
            .get(trigger_id)
            .is_some_and(|s| s.circuit_open)
    }

    fn alloc_run_id(&mut self) -> u64 {
        let id = self.next_run_id.max(1);
        self.next_run_id = id.saturating_add(1);
        id
    }

    /// Polls all registered interval triggers (and any drained queued runs) at `now_ms`.
    pub fn poll_interval_due(
        &mut self,
        now_ms: u64,
        pressure: HostPressureLevel,
    ) -> Vec<TriggerDecision> {
        let mut decisions = Vec::new();
        let ids: Vec<String> = self.triggers.keys().cloned().collect();

        for id in ids {
            let Some(state) = self.triggers.get_mut(&id) else {
                continue;
            };

            let every_ms = match state.spec.kind {
                TriggerKind::Interval { every_ms } => Some(every_ms),
                TriggerKind::Event { .. } => None,
            };

            let is_due = match every_ms {
                Some(_) => {
                    let interval_due = now_ms >= state.next_due_ms.unwrap_or(0);
                    let queued_ready = state.queued_pending && state.active_run.is_none();
                    interval_due || queued_ready
                }
                None => {
                    // Event triggers only participate in poll_interval_due to drain a queued overlap
                    // once the in-flight run completes.
                    state.queued_pending && state.active_run.is_none()
                }
            };

            if !is_due {
                continue;
            }

            if state.is_paused_or_open() {
                state.queued_pending = false;
                if !state.paused_reported {
                    state.paused_reported = true;
                    decisions.push(TriggerDecision::PausedCircuitOpen);
                }
                continue;
            }

            if matches!(
                pressure,
                HostPressureLevel::Elevated | HostPressureLevel::Critical
            ) {
                // Keep next_due_ms and queued_pending untouched so the trigger runs once pressure clears.
                decisions.push(TriggerDecision::DeferredByPressure);
                continue;
            }

            if state.active_run.is_some() {
                if let Some(every_ms) = every_ms {
                    state.next_due_ms = Some(now_ms.saturating_add(every_ms));
                }
                match state.spec.overlap {
                    OverlapPolicy::Skip => decisions.push(TriggerDecision::SkippedOverlap),
                    OverlapPolicy::Queue => {
                        state.queued_pending = true;
                        decisions.push(TriggerDecision::QueuedOverlap);
                    }
                }
                continue;
            }

            state.queued_pending = false;
            if let Some(every_ms) = every_ms {
                state.next_due_ms = Some(now_ms.saturating_add(every_ms));
            }
            let trigger_id = state.spec.id.clone();
            let run_id = self.alloc_run_id();
            let state = self
                .triggers
                .get_mut(&id)
                .expect("trigger must still exist in map");
            state.active_run = Some((run_id, now_ms));
            state.last_triggered_ms = Some(now_ms);
            decisions.push(TriggerDecision::Run {
                idempotency_key: format!("{trigger_id}:{run_id}"),
                trigger_id,
                run_id,
            });
        }

        decisions
    }

    /// Evaluates matching event triggers for `(topic, chain_depth)` at `now_ms`.
    pub fn handle_event(
        &mut self,
        topic: &str,
        chain_depth: u32,
        now_ms: u64,
        pressure: HostPressureLevel,
    ) -> Vec<TriggerDecision> {
        let mut decisions = Vec::new();
        let ids: Vec<String> = self.triggers.keys().cloned().collect();

        for id in ids {
            let matches_topic = self.triggers.get(&id).is_some_and(|s| {
                matches!(&s.spec.kind, TriggerKind::Event { topic: t } if t == topic)
            });
            if !matches_topic {
                continue;
            }

            let Some(state) = self.triggers.get_mut(&id) else {
                continue;
            };

            if state.is_paused_or_open() {
                state.queued_pending = false;
                decisions.push(TriggerDecision::PausedCircuitOpen);
                continue;
            }

            if chain_depth >= state.spec.max_chain_depth {
                decisions.push(TriggerDecision::RejectedChainDepth);
                continue;
            }

            if state.spec.cooldown_ms > 0
                && let Some(last_ms) = state.last_triggered_ms
                && now_ms < last_ms.saturating_add(state.spec.cooldown_ms)
            {
                decisions.push(TriggerDecision::SkippedCooldown);
                continue;
            }

            if matches!(
                pressure,
                HostPressureLevel::Elevated | HostPressureLevel::Critical
            ) {
                decisions.push(TriggerDecision::DeferredByPressure);
                continue;
            }

            if state.active_run.is_some() {
                match state.spec.overlap {
                    OverlapPolicy::Skip => decisions.push(TriggerDecision::SkippedOverlap),
                    OverlapPolicy::Queue => {
                        state.queued_pending = true;
                        decisions.push(TriggerDecision::QueuedOverlap);
                    }
                }
                continue;
            }

            let trigger_id = state.spec.id.clone();
            let run_id = self.alloc_run_id();
            let state = self
                .triggers
                .get_mut(&id)
                .expect("trigger must still exist in map");
            state.active_run = Some((run_id, now_ms));
            state.last_triggered_ms = Some(now_ms);
            decisions.push(TriggerDecision::Run {
                idempotency_key: format!("{trigger_id}:{run_id}"),
                trigger_id,
                run_id,
            });
        }

        decisions
    }

    /// Records the completion of a trigger run, updating history, BLAKE3 digest state,
    /// circuit-breaker state, and returning `(NotificationAction, tripped_circuit_breaker)`.
    pub fn record_outcome(
        &mut self,
        trigger_id: &str,
        run_id: u64,
        succeeded: bool,
        output_bytes: &[u8],
        now_ms: u64,
        local_hour: u8,
    ) -> (NotificationAction, bool) {
        let Some(state) = self.triggers.get_mut(trigger_id) else {
            return (NotificationAction::Suppress, false);
        };

        let digest = *blake3::hash(output_bytes).as_bytes();
        let started_ms = match state.active_run {
            Some((active_id, started)) if active_id == run_id => {
                state.active_run = None;
                started
            }
            _ => now_ms,
        };

        state.history.push(TriggerRunRecord {
            trigger_id: trigger_id.to_string(),
            run_id,
            started_ms,
            finished_ms: now_ms,
            succeeded,
            output_digest: digest,
        });

        let was_open = state.circuit_open;
        let unchanged_success = succeeded
            && state.last_succeeded == Some(true)
            && state.last_output_digest == Some(digest);

        state.last_output_digest = Some(digest);
        state.last_succeeded = Some(succeeded);

        if succeeded {
            state.consecutive_failures = 0;
            let wants_notify = match state.spec.notify {
                NotifyPolicy::Always => true,
                NotifyPolicy::OnError => false,
                NotifyPolicy::OnChange => !unchanged_success,
            };
            return (
                resolve_non_critical_action(wants_notify, state.spec.quiet_hours, local_hour),
                false,
            );
        }

        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        if !was_open && state.consecutive_failures >= state.spec.max_consecutive_failures {
            state.circuit_open = true;
            state.paused = true;
            state.paused_reported = false;
            state.queued_pending = false;
            return (NotificationAction::Send { critical: true }, true);
        }

        if was_open {
            return (NotificationAction::Suppress, false);
        }

        (
            resolve_non_critical_action(true, state.spec.quiet_hours, local_hour),
            false,
        )
    }
}

fn resolve_non_critical_action(
    wants_notify: bool,
    quiet_hours: Option<QuietHours>,
    local_hour: u8,
) -> NotificationAction {
    if !wants_notify {
        return NotificationAction::Suppress;
    }
    if quiet_hours.is_some_and(|qh| qh.contains_hour(local_hour)) {
        NotificationAction::DeferQuietHours
    } else {
        NotificationAction::Send { critical: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_due_and_pressure_deferral_preserve_cursor_and_idempotency_keys() {
        let mut engine = ScheduleEngine::new();
        engine.register(TriggerSpec::interval("health", 10_000));

        // Elevated and Critical pressure defer without advancing cursor.
        assert_eq!(
            engine.poll_interval_due(1_000, HostPressureLevel::Elevated),
            vec![TriggerDecision::DeferredByPressure]
        );
        assert_eq!(
            engine.poll_interval_due(2_000, HostPressureLevel::Critical),
            vec![TriggerDecision::DeferredByPressure]
        );

        // As soon as pressure returns to Normal, the un-advanced trigger runs.
        assert_eq!(
            engine.poll_interval_due(2_500, HostPressureLevel::Normal),
            vec![TriggerDecision::Run {
                trigger_id: "health".to_string(),
                run_id: 1,
                idempotency_key: "health:1".to_string(),
            }]
        );
        engine.record_outcome("health", 1, true, b"ok", 2_600, 12);

        // Cursor updated to 2_500 + 10_000 = 12_500.
        assert!(engine.poll_interval_due(12_499, HostPressureLevel::Normal).is_empty());

        // Due again at 12_500 -> monotonic run_id = 2.
        assert_eq!(
            engine.poll_interval_due(12_500, HostPressureLevel::Normal),
            vec![TriggerDecision::Run {
                trigger_id: "health".to_string(),
                run_id: 2,
                idempotency_key: "health:2".to_string(),
            }]
        );
    }

    #[test]
    fn overlap_skip_and_queue_behave_accurately() {
        let mut engine = ScheduleEngine::new();
        let mut skip_spec = TriggerSpec::interval("a-skip", 1_000);
        skip_spec.overlap = OverlapPolicy::Skip;
        let mut queue_spec = TriggerSpec::interval("b-queue", 1_000);
        queue_spec.overlap = OverlapPolicy::Queue;

        engine.register(skip_spec);
        engine.register(queue_spec);

        let d1 = engine.poll_interval_due(0, HostPressureLevel::Normal);
        assert_eq!(
            d1,
            vec![
                TriggerDecision::Run {
                    trigger_id: "a-skip".to_string(),
                    run_id: 1,
                    idempotency_key: "a-skip:1".to_string(),
                },
                TriggerDecision::Run {
                    trigger_id: "b-queue".to_string(),
                    run_id: 2,
                    idempotency_key: "b-queue:2".to_string(),
                },
            ]
        );

        // Both still running at next interval due (t = 1_000).
        let d2 = engine.poll_interval_due(1_000, HostPressureLevel::Normal);
        assert_eq!(
            d2,
            vec![
                TriggerDecision::SkippedOverlap,
                TriggerDecision::QueuedOverlap,
            ]
        );

        // Before next_due_ms (2_000), polling while running produces nothing.
        assert!(engine.poll_interval_due(1_200, HostPressureLevel::Normal).is_empty());

        // Complete both active runs at t = 1_300; queued trigger drains immediately on poll.
        engine.record_outcome("a-skip", 1, true, b"done-a", 1_300, 10);
        engine.record_outcome("b-queue", 2, true, b"done-b", 1_300, 10);

        let d3 = engine.poll_interval_due(1_400, HostPressureLevel::Normal);
        assert_eq!(
            d3,
            vec![TriggerDecision::Run {
                trigger_id: "b-queue".to_string(),
                run_id: 3,
                idempotency_key: "b-queue:3".to_string(),
            }]
        );
    }

    #[test]
    fn circuit_breaker_alerts_once_pauses_until_resume_and_resets() {
        let mut engine = ScheduleEngine::new();
        let mut spec = TriggerSpec::interval("sync", 1_000);
        spec.max_consecutive_failures = 3;
        // Even during quiet hours, circuit-breaker trip must be critical.
        spec.quiet_hours = Some(QuietHours {
            start_hour: 23,
            end_hour: 7,
        });
        engine.register(spec);

        for i in 0..2 {
            let t = i * 1_000;
            let run = match &engine.poll_interval_due(t, HostPressureLevel::Normal)[0] {
                TriggerDecision::Run { run_id, .. } => *run_id,
                other => panic!("unexpected decision: {other:?}"),
            };
            let (action, tripped) = engine.record_outcome("sync", run, false, b"err", t + 10, 1);
            assert_eq!(action, NotificationAction::DeferQuietHours);
            assert!(!tripped);
        }

        // Third consecutive failure trips the circuit breaker with critical notification once.
        let run3 = match &engine.poll_interval_due(2_000, HostPressureLevel::Normal)[0] {
            TriggerDecision::Run { run_id, .. } => *run_id,
            other => panic!("unexpected decision: {other:?}"),
        };
        let (action3, tripped3) = engine.record_outcome("sync", run3, false, b"err", 2_010, 1);
        assert_eq!(action3, NotificationAction::Send { critical: true });
        assert!(tripped3);
        assert!(engine.is_circuit_open("sync"));

        // Polling when due emits PausedCircuitOpen only once, then stays silent.
        assert_eq!(
            engine.poll_interval_due(3_000, HostPressureLevel::Normal),
            vec![TriggerDecision::PausedCircuitOpen]
        );
        assert!(engine.poll_interval_due(4_000, HostPressureLevel::Normal).is_empty());

        // Resume clears failure streak and circuit breaker.
        engine.resume("sync");
        assert!(!engine.is_circuit_open("sync"));

        let d4 = engine.poll_interval_due(5_000, HostPressureLevel::Normal);
        assert!(matches!(d4.as_slice(), [TriggerDecision::Run { run_id: 4, .. }]));

        let (action4, tripped4) = engine.record_outcome("sync", 4, false, b"err", 5_010, 12);
        assert_eq!(action4, NotificationAction::Send { critical: false });
        assert!(!tripped4);
    }

    #[test]
    fn on_change_uses_blake3_digest_and_quiet_hours_wraps_midnight() {
        let qh = QuietHours {
            start_hour: 23,
            end_hour: 7,
        };
        assert!(qh.contains_hour(23));
        assert!(qh.contains_hour(0));
        assert!(qh.contains_hour(6));
        assert!(!qh.contains_hour(7));
        assert!(!qh.contains_hour(22));
        assert!(!qh.contains_hour(24));

        let mut engine = ScheduleEngine::new();
        let mut spec = TriggerSpec::interval("digest", 1_000);
        spec.notify = NotifyPolicy::OnChange;
        spec.quiet_hours = Some(qh);
        engine.register(spec);

        // First success during daytime notifies.
        let r1 = match &engine.poll_interval_due(0, HostPressureLevel::Normal)[0] {
            TriggerDecision::Run { run_id, .. } => *run_id,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(
            engine.record_outcome("digest", r1, true, b"state-A", 50, 14),
            (NotificationAction::Send { critical: false }, false)
        );

        // Identical output digest is suppressed.
        let r2 = match &engine.poll_interval_due(1_000, HostPressureLevel::Normal)[0] {
            TriggerDecision::Run { run_id, .. } => *run_id,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(
            engine.record_outcome("digest", r2, true, b"state-A", 1_050, 14),
            (NotificationAction::Suppress, false)
        );

        // Changed output inside quiet hours defers.
        let r3 = match &engine.poll_interval_due(2_000, HostPressureLevel::Normal)[0] {
            TriggerDecision::Run { run_id, .. } => *run_id,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(
            engine.record_outcome("digest", r3, true, b"state-B", 2_050, 23),
            (NotificationAction::DeferQuietHours, false)
        );
        assert_eq!(engine.history("digest").len(), 3);
        assert_eq!(
            engine.history("digest")[2].output_digest,
            *blake3::hash(b"state-B").as_bytes()
        );
    }

    #[test]
    fn event_triggers_enforce_chain_depth_and_cooldown() {
        let mut engine = ScheduleEngine::new();
        let mut spec = TriggerSpec::event("on-exit", "proc.exited");
        spec.max_chain_depth = 3;
        spec.cooldown_ms = 5_000;
        engine.register(spec);

        // Chain depth >= max_chain_depth is rejected immediately.
        assert_eq!(
            engine.handle_event("proc.exited", 3, 1_000, HostPressureLevel::Normal),
            vec![TriggerDecision::RejectedChainDepth]
        );

        // Valid depth fires and completes.
        let d1 = engine.handle_event("proc.exited", 2, 1_000, HostPressureLevel::Normal);
        assert_eq!(
            d1,
            vec![TriggerDecision::Run {
                trigger_id: "on-exit".to_string(),
                run_id: 1,
                idempotency_key: "on-exit:1".to_string(),
            }]
        );
        engine.record_outcome("on-exit", 1, true, b"ok", 1_100, 15);

        // Within cooldown window (< 1_000 + 5_000) -> skipped.
        assert_eq!(
            engine.handle_event("proc.exited", 0, 5_999, HostPressureLevel::Normal),
            vec![TriggerDecision::SkippedCooldown]
        );

        // Pause -> PausedCircuitOpen, resume -> runs at cooldown boundary.
        engine.pause("on-exit");
        assert_eq!(
            engine.handle_event("proc.exited", 0, 6_000, HostPressureLevel::Normal),
            vec![TriggerDecision::PausedCircuitOpen]
        );
        engine.resume("on-exit");
        assert_eq!(
            engine.handle_event("proc.exited", 0, 6_000, HostPressureLevel::Normal),
            vec![TriggerDecision::Run {
                trigger_id: "on-exit".to_string(),
                run_id: 2,
                idempotency_key: "on-exit:2".to_string(),
            }]
        );
    }

    #[test]
    fn notify_policies_and_serde_roundtrip() {
        let day_window = QuietHours {
            start_hour: 9,
            end_hour: 17,
        };
        assert!(day_window.contains_hour(9));
        assert!(day_window.contains_hour(16));
        assert!(!day_window.contains_hour(17));
        assert!(!(QuietHours {
            start_hour: 23,
            end_hour: 23
        })
        .contains_hour(23));

        let mut engine = ScheduleEngine::new();
        let mut on_err = TriggerSpec::interval("on-error", 1_000);
        on_err.notify = NotifyPolicy::OnError;
        let mut always = TriggerSpec::interval("always", 1_000);
        always.notify = NotifyPolicy::Always;
        engine.register(on_err);
        engine.register(always);

        let d1 = engine.poll_interval_due(0, HostPressureLevel::Normal);
        let r_always = match &d1[0] {
            TriggerDecision::Run { run_id, .. } => *run_id,
            other => panic!("unexpected: {other:?}"),
        };
        let r_err = match &d1[1] {
            TriggerDecision::Run { run_id, .. } => *run_id,
            other => panic!("unexpected: {other:?}"),
        };

        assert_eq!(
            engine.record_outcome("on-error", r_err, true, b"ok", 10, 10),
            (NotificationAction::Suppress, false)
        );
        assert_eq!(
            engine.record_outcome("always", r_always, true, b"same", 10, 10),
            (NotificationAction::Send { critical: false }, false)
        );

        let json = serde_json::to_string(&engine).expect("serialize ScheduleEngine");
        let restored: ScheduleEngine =
            serde_json::from_str(&json).expect("deserialize ScheduleEngine");
        assert_eq!(restored, engine);
    }
}
