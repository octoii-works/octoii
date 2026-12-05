use std::num::NonZeroU64;

use jiff::{Timestamp, civil::Time, tz::TimeZoneDatabase};
use octoii_e2ee::ScopeId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    #[serde(default)]
    subscription_generation: u64,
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
            subscription_generation: 0,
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
            subscription_generation: 0,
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
