//! Portable scheduling requests, timing policy, and occurrence projections.

use serde::{Deserialize, Serialize};

use crate::{DispatchId, GateError, HostId, ProcInstance, SessionId, SpawnRequest};

mod calendar;

pub const MIN_AGENT_INTERVAL_MS: u64 = 60_000;
pub const RECENT_RUNS: usize = 10;
const DEFAULT_COALESCE_MS: u64 = 24 * 60 * 60 * 1_000;
const DELIVERY_GRACE_MS: u64 = 5_000;
pub const MAX_NOTIFICATION_BYTES: usize = 2 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ScheduleId(pub [u8; 16]);

impl std::fmt::Display for ScheduleId {
    fn fmt(&self, format: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format.write_str(&hex::encode(self.0))
    }
}

impl std::str::FromStr for ScheduleId {
    type Err = hex::FromHexError;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let mut bytes = [0; 16];
        hex::decode_to_slice(input, &mut bytes)?;
        Ok(Self(bytes))
    }
}

impl TryFrom<String> for ScheduleId {
    type Error = hex::FromHexError;
    fn try_from(input: String) -> Result<Self, Self::Error> {
        input.parse()
    }
}

impl From<ScheduleId> for String {
    fn from(id: ScheduleId) -> Self {
        id.to_string()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScheduleRequest {
    List {
        session: Option<SessionId>,
    },
    Create {
        schedule: ScheduleSpec,
    },
    SetEnabled {
        session: SessionId,
        id: ScheduleId,
        enabled: bool,
    },
    Run {
        session: SessionId,
        id: ScheduleId,
    },
    Remove {
        session: SessionId,
        id: ScheduleId,
    },
    SubmitWebhook {
        webhook: Webhook,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScheduleReply {
    List(Vec<ScheduleView>),
    Item(Box<ScheduleView>),
    Removed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduleSpec {
    pub session: SessionId,
    pub title: String,
    pub host: Option<HostId>,
    pub trigger: Trigger,
    pub target: ScheduleTarget,
    #[serde(default)]
    pub policy: SchedulePolicy,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    pub id: ScheduleId,
    pub session: SessionId,
    pub title: String,
    pub host: HostId,
    pub trigger: Trigger,
    pub target: ScheduleTarget,
    pub policy: SchedulePolicy,
    pub enabled: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Trigger {
    Once { at_ms: u64 },
    Interval { every_ms: u64 },
    Calendar { cron: String, timezone: String },
    Event(ScheduleEvent),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScheduleEvent {
    ProcDone { target: ProcInstance },
    ProcBlocked { target: ProcInstance },
    Webhook { signer: HostId },
    SessionIdle,
    AnyProcDone,
    AnyProcBlocked,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScheduleTarget {
    Notify {
        title: String,
        body: String,
    },
    Wake {
        target: ProcInstance,
        message: Option<String>,
        fresh: bool,
    },
    Spawn {
        spec: Box<SpawnRequest>,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulePolicy {
    pub misfire: Option<MisfirePolicy>,
    pub overlap: OverlapPolicy,
    pub max_runs: Option<u32>,
    pub expires_at_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MisfirePolicy {
    Skip,
    CoalesceOnce { max_age_ms: u64 },
    FireImmediately,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum OverlapPolicy {
    #[default]
    SkipIfRunning,
    QueueOne,
    CancelPrevious,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduleView {
    pub schedule: Schedule,
    pub next_at_ms: Option<u64>,
    pub runs: u32,
    pub recent: Vec<ScheduleRun>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduleRun {
    pub id: DispatchId,
    pub scheduled_ms: u64,
    pub observed_ms: u64,
    pub status: ScheduleRunStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScheduleRunStatus {
    Queued,
    Running,
    Done,
    Skipped,
    Failed,
    Blocked,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScheduleKind {
    Notify,
    Wake,
    Spawn,
}

impl ScheduleTarget {
    pub fn kind(&self) -> ScheduleKind {
        match self {
            Self::Notify { .. } => ScheduleKind::Notify,
            Self::Wake { .. } => ScheduleKind::Wake,
            Self::Spawn { .. } => ScheduleKind::Spawn,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduleNotice {
    pub session: SessionId,
    pub id: ScheduleId,
    pub title: String,
    pub host: HostId,
    pub kind: ScheduleKind,
    pub at_ms: Option<u64>,
    pub status: Option<ScheduleRunStatus>,
    pub body: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Webhook {
    pub session: SessionId,
    pub id: ScheduleId,
    pub nonce: [u8; 16],
    pub issued_ms: u64,
    pub payload_digest: [u8; 32],
    pub signature: [[u8; 32]; 2],
}

impl Webhook {
    pub const MAX_AGE_MS: u64 = 5 * 60 * 1_000;

    pub fn digest(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/schedule-webhook");
        hash.update(&self.session.0);
        hash.update(&self.id.0);
        hash.update(&self.nonce);
        hash.update(&self.issued_ms.to_le_bytes());
        hash.update(&self.payload_digest);
        *hash.finalize().as_bytes()
    }

    pub fn verify(&self, signer: HostId, now_ms: u64) -> Result<(), GateError> {
        if self.issued_ms > now_ms || now_ms - self.issued_ms >= Self::MAX_AGE_MS {
            return Err(GateError::Expired);
        }
        let signer = signer
            .verifying_key()
            .map_err(|_| GateError::Unauthorized)?;
        let signature = ed25519_dalek::Signature::from_slice(self.signature.as_flattened())
            .map_err(|_| GateError::Unauthorized)?;
        signer
            .verify_strict(&self.digest(), &signature)
            .map_err(|_| GateError::Unauthorized)
    }
}

impl ScheduleSpec {
    pub fn validate(&self, now_ms: u64, agent: bool) -> Result<(), GateError> {
        if self.title.trim().is_empty()
            || self.title.len() > 160
            || self.title.chars().any(char::is_control)
        {
            return Err(invalid("invalid schedule title"));
        }
        if self.policy.max_runs == Some(0)
            || self.policy.expires_at_ms.is_some_and(|end| end <= now_ms)
        {
            return Err(invalid("invalid schedule run budget or expiry"));
        }
        match &self.target {
            ScheduleTarget::Notify { title, body }
                if title.trim().is_empty()
                    || title.len() > 160
                    || body.len() > MAX_NOTIFICATION_BYTES =>
            {
                return Err(invalid("notification exceeds its budget"));
            }
            ScheduleTarget::Wake {
                message: Some(message),
                ..
            } if message.trim().is_empty() || message.len() > 16 * 1024 => {
                return Err(invalid("scheduled input exceeds its budget"));
            }
            _ => {}
        }
        if let Trigger::Interval { every_ms } = self.trigger {
            let minimum = if agent { MIN_AGENT_INTERVAL_MS } else { 1_000 };
            if every_ms < minimum {
                return Err(invalid("schedule interval below its minimum"));
            }
        }
        if agent
            && !matches!(self.trigger, Trigger::Once { .. })
            && (self.policy.max_runs.is_none() || self.policy.expires_at_ms.is_none())
        {
            return Err(invalid(
                "recurring agent schedules require a run limit and expiry",
            ));
        }
        self.trigger.first_due(now_ms)?;
        Ok(())
    }
}

impl Trigger {
    pub fn first_due(&self, now_ms: u64) -> Result<Option<u64>, GateError> {
        match self {
            Self::Once { at_ms } => Ok(Some(*at_ms)),
            _ => self.next_after(now_ms, now_ms),
        }
    }

    /// Advance directly past the observed time, retaining the interval's original cadence.
    pub fn next_after(&self, due_ms: u64, observed_ms: u64) -> Result<Option<u64>, GateError> {
        match self {
            Self::Once { .. } | Self::Event(_) => Ok(None),
            Self::Interval { every_ms } => {
                let multiples = observed_ms
                    .saturating_sub(due_ms)
                    .checked_div(*every_ms)
                    .ok_or_else(|| invalid("zero schedule interval"))?
                    .checked_add(1);
                Ok(multiples
                    .and_then(|n| n.checked_mul(*every_ms))
                    .and_then(|delta| due_ms.checked_add(delta)))
            }
            Self::Calendar { cron, timezone } => {
                calendar::next(cron, timezone, observed_ms).map(Some)
            }
        }
    }

    pub fn should_fire(&self, due_ms: u64, now_ms: u64, policy: SchedulePolicy) -> bool {
        if now_ms < due_ms {
            return false;
        }
        let misfire = policy.misfire.unwrap_or(match self {
            Self::Once { .. } | Self::Event(_) => MisfirePolicy::FireImmediately,
            Self::Interval { .. } => MisfirePolicy::Skip,
            Self::Calendar { .. } => MisfirePolicy::CoalesceOnce {
                max_age_ms: DEFAULT_COALESCE_MS,
            },
        });
        let age = now_ms - due_ms;
        match misfire {
            MisfirePolicy::Skip => {
                age <= DELIVERY_GRACE_MS
                    && !matches!(self, Self::Interval{every_ms} if age >= *every_ms)
            }
            MisfirePolicy::CoalesceOnce { max_age_ms } => age <= max_age_ms,
            MisfirePolicy::FireImmediately => true,
        }
    }
}

fn invalid(message: &str) -> GateError {
    GateError::InvalidRequest(message.into())
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;

    #[test]
    fn schedule_targets_and_notices_keep_compact_wire_tags() {
        let targets = [
            ScheduleTarget::Notify {
                title: "Update".into(),
                body: "Done".into(),
            },
            ScheduleTarget::Wake {
                target: ProcInstance {
                    proc_id: crate::ProcId([1; 16]),
                    instance_gen: 1,
                },
                message: None,
                fresh: false,
            },
            ScheduleTarget::Spawn {
                spec: Box::default(),
            },
        ];
        for (tag, target) in (0u8..).zip(targets) {
            let encoded = postcard::to_stdvec(&target).unwrap();
            assert_eq!(encoded[0], tag);
            assert_eq!(
                postcard::from_bytes::<ScheduleTarget>(&encoded).unwrap(),
                target
            );
            assert_eq!(postcard::to_stdvec(&target.kind()).unwrap(), [tag]);
        }
        assert!(postcard::from_bytes::<ScheduleTarget>(&[3]).is_err());
        assert!(postcard::from_bytes::<ScheduleKind>(&[3]).is_err());
    }

    #[test]
    fn interval_skips_backlog_and_keeps_original_cadence() {
        let interval = Trigger::Interval { every_ms: 60_000 };
        assert_eq!(interval.first_due(0).unwrap(), Some(60_000));
        assert_eq!(interval.next_after(60_000, 191_000).unwrap(), Some(240_000));
        assert!(!interval.should_fire(60_000, 191_000, SchedulePolicy::default()));
        assert!(interval.should_fire(
            60_000,
            191_000,
            SchedulePolicy {
                misfire: Some(MisfirePolicy::CoalesceOnce {
                    max_age_ms: 132_000
                }),
                ..Default::default()
            }
        ));
        assert!(Trigger::Once { at_ms: 60_000 }.should_fire(
            60_000,
            191_000,
            SchedulePolicy::default()
        ));
    }

    #[test]
    fn webhook_scope_payload_nonce_and_time_are_authenticated() {
        let signer = SigningKey::from_bytes(&[8; 32]);
        let identity = HostId::from_verifying_key(&signer.verifying_key());
        let mut hook = Webhook {
            session: SessionId([1; 16]),
            id: ScheduleId([2; 16]),
            nonce: [3; 16],
            issued_ms: 200,
            payload_digest: [4; 32],
            signature: [[0; 32]; 2],
        };
        let signature = signer.sign(&hook.digest()).to_bytes();
        hook.signature
            .as_flattened_mut()
            .copy_from_slice(&signature);
        assert_eq!(hook.verify(identity, 201), Ok(()));
        assert_eq!(
            hook.verify(identity, 200 + Webhook::MAX_AGE_MS),
            Err(GateError::Expired)
        );
        assert_eq!(hook.verify(identity, 199), Err(GateError::Expired));
        for altered in [
            Webhook {
                nonce: [9; 16],
                ..hook.clone()
            },
            Webhook {
                id: ScheduleId([9; 16]),
                ..hook.clone()
            },
            Webhook {
                session: SessionId([9; 16]),
                ..hook.clone()
            },
            Webhook {
                payload_digest: [9; 32],
                ..hook.clone()
            },
        ] {
            assert_eq!(altered.verify(identity, 201), Err(GateError::Unauthorized));
        }
    }
}
