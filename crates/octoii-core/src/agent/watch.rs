use std::num::NonZeroU64;

use jiff::{Timestamp, civil::Time, tz::TimeZoneDatabase};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use siphon_durable::{AlarmId, Directive, DurableScope};
use siphon_store::ScopeId;

use super::{AgentError, ThreadEvent, transition::Transition};
use crate::schema::WatchId;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchDirective {
    Register(WatchRecord),
    Replace(WatchRecord),
    Cancel(WatchId),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchControl {
    Update(WatchDirective),
    Trigger(WatchId),
    Pause(WatchId),
    Resume(WatchId),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WatchRecord {
    pub id: WatchId,
    pub trigger: WatchTrigger,
    pub reason: String,
    #[serde(default = "notify_default")]
    pub notify_on_settle: bool,
    #[serde(default)]
    pub state: AutomationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation: Option<Automation>,
}

impl WatchRecord {
    pub fn new(id: WatchId, trigger: WatchTrigger, reason: String) -> Self {
        Self {
            id,
            trigger,
            reason,
            notify_on_settle: true,
            state: AutomationState::Scheduled,
            automation: None,
        }
    }

    pub fn automation(id: WatchId, trigger: WatchTrigger, name: String, reason: String) -> Self {
        Self {
            id,
            trigger,
            reason,
            notify_on_settle: true,
            state: AutomationState::Scheduled,
            automation: Some(Automation {
                name,
                last_run: None,
            }),
        }
    }

    pub fn is_armed(&self) -> bool {
        self.state == AutomationState::Scheduled
    }

    pub fn name(&self) -> &str {
        self.automation
            .as_ref()
            .map_or(&self.reason, |automation| &automation.name)
    }
}

const fn notify_default() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Automation {
    pub name: String,
    pub last_run: Option<AutomationRun>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AutomationRun {
    pub triggered_at: u64,
    pub status: AutomationRunStatus,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationRunStatus {
    Queued,
    Running { turn_id: u64 },
    Finished(AutomationRunOutcome),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationRunOutcome {
    Succeeded,
    Failed,
    Interrupted,
    Stopped,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationState {
    #[default]
    Scheduled,
    Paused,
    Completed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchTrigger {
    Timer {
        at: u64,
    },
    Interval {
        at: u64,
        every_ms: NonZeroU64,
    },
    Daily {
        at: u64,
        time: Time,
        time_zone: String,
    },
    ThreadSettled {
        #[serde(with = "crate::schema::scope_id")]
        target: ScopeId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_turn: Option<u64>,
    },
    External {
        filter: Value,
    },
}

impl WatchTrigger {
    pub fn daily(time: Time, time_zone: String, now: u64) -> Option<Self> {
        Some(Self::Daily {
            at: next_daily(time, &time_zone, now)?,
            time,
            time_zone,
        })
    }

    pub fn webhook(filter: Value) -> Option<Self> {
        filter.is_object().then(|| Self::External {
            filter: json!({"type": "webhook", "filter": filter}),
        })
    }

    pub fn deadline(&self) -> Option<u64> {
        match self {
            Self::Timer { at } | Self::Interval { at, .. } | Self::Daily { at, .. } => Some(*at),
            Self::ThreadSettled { .. } | Self::External { .. } => None,
        }
    }

    fn advance(&mut self, now: u64) -> Option<()> {
        match self {
            Self::Interval { at, every_ms } if *at <= now => {
                let period = every_ms.get();
                *at = now.checked_add(period - (now - *at) % period)?;
            }
            Self::Daily {
                at,
                time,
                time_zone,
            } if *at <= now => {
                *at = next_daily(*time, time_zone, now)?;
            }
            _ => {}
        }
        Some(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WatchWake {
    pub id: WatchId,
    pub payload: Value,
}

fn next_daily(time: Time, time_zone: &str, after: u64) -> Option<u64> {
    let zone = TimeZoneDatabase::bundled().get(time_zone).ok()?;
    let after = Timestamp::from_millisecond(i64::try_from(after).ok()?).ok()?;
    let today = after.to_zoned(zone.clone()).date();
    let today_at = zone.to_timestamp(today.to_datetime(time)).ok()?;
    let next = if today_at > after {
        today_at
    } else {
        zone.to_timestamp(today.tomorrow().ok()?.to_datetime(time))
            .ok()?
    };
    u64::try_from(next.as_millisecond()).ok()
}

impl<S: DurableScope> Transition<'_, '_, S> {
    pub(super) async fn apply_watch(
        &mut self,
        directive: WatchDirective,
    ) -> Result<(), AgentError> {
        match directive {
            WatchDirective::Register(watch) => {
                self.arm_watch(&watch);
                self.state
                    .active_watches
                    .insert(watch.id.clone(), watch.clone());
                self.append(ThreadEvent::WatchRegistered(watch)).await?;
            }
            WatchDirective::Replace(watch) => {
                if self.state.active_watches.contains_key(&watch.id) {
                    self.cancel_alarm(&watch.id);
                    if watch.is_armed() {
                        self.arm_watch(&watch);
                    }
                    self.state
                        .active_watches
                        .insert(watch.id.clone(), watch.clone());
                    self.append(ThreadEvent::WatchRegistered(watch)).await?;
                }
            }
            WatchDirective::Cancel(id) => {
                if self.state.active_watches.remove(&id).is_some() {
                    self.cancel_alarm(&id);
                    self.append(ThreadEvent::WatchCancelled { id }).await?;
                }
            }
        }
        Ok(())
    }

    pub(super) async fn control_watch(&mut self, control: WatchControl) -> Result<(), AgentError> {
        match control {
            WatchControl::Update(directive) => self.apply_watch(directive).await,
            WatchControl::Trigger(id) => {
                if let Some(watch) = self.state.active_watches.get(&id).cloned() {
                    self.cancel_alarm(&id);
                    self.trigger_watch(watch, self.watch_time(), Some(json!({"manual": true})))
                        .await?;
                }
                Ok(())
            }
            WatchControl::Pause(id) => {
                if let Some(watch) = self.state.active_watches.get_mut(&id)
                    && watch.is_armed()
                {
                    watch.state = AutomationState::Paused;
                    self.cancel_alarm(&id);
                }
                Ok(())
            }
            WatchControl::Resume(id) => {
                if let Some(mut watch) = self.state.active_watches.get(&id).cloned()
                    && watch.state == AutomationState::Paused
                    && watch.trigger.advance(self.watch_time()).is_some()
                {
                    watch.state = AutomationState::Scheduled;
                    self.arm_watch(&watch);
                    self.state.active_watches.insert(id, watch);
                }
                Ok(())
            }
        }
    }

    fn arm_watch(&mut self, watch: &WatchRecord) {
        let alarm = watch_alarm(&watch.id);
        if let Some(at) = watch.trigger.deadline().filter(|_| watch.is_armed()) {
            self.state
                .active_alarms
                .insert(hex::encode(alarm.0), watch.id.clone());
            self.cx.directive(Directive::SetAlarm { id: alarm, at });
        } else {
            self.cancel_alarm(&watch.id);
        }
    }

    fn cancel_alarm(&mut self, id: &str) {
        let alarm = watch_alarm(id);
        if self
            .state
            .active_alarms
            .remove(&hex::encode(alarm.0))
            .is_some()
        {
            self.cx.directive(Directive::CancelAlarm { id: alarm });
        }
    }

    pub(super) async fn alarm(&mut self, id: AlarmId, at: u64) -> Result<(), AgentError> {
        let key = hex::encode(id.0);
        let watch = self
            .state
            .active_alarms
            .get(&key)
            .and_then(|id| self.state.active_watches.get(id))
            .filter(|watch| watch.is_armed() && watch.trigger.deadline() == Some(at));
        if let Some(watch) = watch.cloned() {
            self.state.active_alarms.remove(&key);
            self.trigger_watch(watch, self.watch_time().max(at), None)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn trigger_external(&mut self, wake: WatchWake) -> Result<(), AgentError> {
        let watch = self.state.active_watches.get(&wake.id).filter(|watch| {
            watch.is_armed() && matches!(watch.trigger, WatchTrigger::External { .. })
        });
        if let Some(watch) = watch.cloned() {
            self.trigger_watch(watch, self.watch_time(), Some(wake.payload))
                .await?;
        }
        Ok(())
    }

    pub(super) async fn trigger_thread_settled(
        &mut self,
        target: ScopeId,
        completed_turn: u64,
    ) -> Result<bool, AgentError> {
        let matching: Vec<WatchRecord> = self
            .state
            .active_watches
            .values()
            .filter(|watch| {
                watch.is_armed()
                    && matches!(
                        watch.trigger,
                        WatchTrigger::ThreadSettled {
                            target: watch_target,
                            after_turn,
                        } if watch_target == target && completed_turn > after_turn.unwrap_or(0)
                    )
            })
            .cloned()
            .collect();
        let fired = !matching.is_empty();
        for watch in matching {
            self.trigger_watch(
                watch,
                self.watch_time(),
                Some(json!({
                    "thread_id": hex::encode(target.0),
                    "completed_turn": completed_turn,
                })),
            )
            .await?;
        }
        Ok(fired)
    }

    async fn trigger_watch(
        &mut self,
        mut watch: WatchRecord,
        at: u64,
        payload: Option<Value>,
    ) -> Result<(), AgentError> {
        let seq = self
            .append(ThreadEvent::WatchTriggered {
                id: watch.id.clone(),
                reason: watch.reason.clone(),
                payload,
            })
            .await?;
        if let Some(automation) = &mut watch.automation {
            automation.last_run = Some(AutomationRun {
                triggered_at: at,
                status: AutomationRunStatus::Queued,
            });
            if matches!(watch.trigger, WatchTrigger::Timer { .. })
                || watch.trigger.advance(at).is_none()
            {
                watch.state = AutomationState::Completed;
            }
            self.arm_watch(&watch);
            self.state.active_watches.insert(watch.id.clone(), watch);
        } else {
            self.state.active_watches.remove(&watch.id);
        }
        self.wake(seq).await
    }

    pub(super) fn start_watch_runs(&mut self, turn_id: u64) {
        for run in self.latest_watch_runs() {
            if run.status == AutomationRunStatus::Queued {
                run.status = AutomationRunStatus::Running { turn_id };
            }
        }
    }

    pub(super) fn settle_watch_runs(&mut self, turn_id: u64, outcome: AutomationRunOutcome) {
        for run in self.latest_watch_runs() {
            if run.status == (AutomationRunStatus::Running { turn_id }) {
                run.status = AutomationRunStatus::Finished(outcome);
            }
        }
    }

    pub(super) fn stop_watch_runs(&mut self) {
        if let Some(turn_id) = self.state.active_turn_id {
            self.settle_watch_runs(turn_id, AutomationRunOutcome::Stopped);
        }
        for run in self.latest_watch_runs() {
            if run.status == AutomationRunStatus::Queued {
                run.status = AutomationRunStatus::Finished(AutomationRunOutcome::Stopped);
            }
        }
    }

    fn latest_watch_runs(&mut self) -> impl Iterator<Item = &mut AutomationRun> {
        self.state
            .active_watches
            .values_mut()
            .filter_map(|watch| watch.automation.as_mut()?.last_run.as_mut())
    }

    fn watch_time(&self) -> u64 {
        (self.now_ms)()
    }
}

fn watch_alarm(id: &str) -> AlarmId {
    let digest = blake3::derive_key("octoii/v1/watch-alarm", id.as_bytes());
    AlarmId(*digest.first_chunk().expect("ID fits in a BLAKE3 hash"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_skips_elapsed_occurrences_and_keeps_its_phase() {
        let mut trigger = WatchTrigger::Interval {
            at: 100,
            every_ms: NonZeroU64::new(25).unwrap(),
        };
        trigger.advance(169).unwrap();
        assert_eq!(trigger.deadline(), Some(175));
        trigger.advance(170).unwrap();
        assert_eq!(trigger.deadline(), Some(175));
    }

    #[test]
    fn daily_stays_at_local_time_after_spring_transition() {
        let start: Timestamp = "2026-03-07T14:00:00Z".parse().unwrap();
        let next: Timestamp = "2026-03-08T13:00:00Z".parse().unwrap();
        let trigger = WatchTrigger::daily(
            "09:00".parse().unwrap(),
            "America/New_York".into(),
            start.as_millisecond() as u64,
        )
        .unwrap();
        assert_eq!(trigger.deadline(), Some(next.as_millisecond() as u64));
    }
}
