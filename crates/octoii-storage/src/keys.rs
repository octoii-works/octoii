//! Canonical keys and prefixes for Octoii volumes.

use bytes::Bytes;

use crate::{ArchivePolicy, MergeRule};

const PROC_ID_LEN: usize = 16;
const SEGMENT_MAX_BYTES: u32 = 64 * 1024 * 1024;

pub const AUTHORITY_KEY: &[u8] = b"authority";
pub const META_KEY: &[u8] = b"meta";
pub const PROC_PREFIX: &[u8] = b"procs/";
pub const LOG_PREFIX: &[u8] = b"log/";
pub const DRIVER_PREFIX: &[u8] = b"driver/";
pub const APPROVAL_REQUEST_PREFIX: &[u8] = b"approvals/req/";
pub const APPROVAL_DECISION_PREFIX: &[u8] = b"approvals/dec/";
pub const APPROVAL_RECEIPT_PREFIX: &[u8] = b"approvals/receipt/";
pub const APPROVAL_RECENT_PREFIX: &[u8] = b"approvals/recent/";
pub const OPERATOR_APPROVAL_PREFIX: &[u8] = b"approvals/peer/";
pub const INBOX_QUARANTINE_PREFIX: &[u8] = b"inbox-quarantine/";
pub const DISPATCH_PREFIX: &[u8] = b"dispatches/";
pub const OUTBOX_PREFIX: &[u8] = b"outbox/";
pub const OUTBOX_ACK_PREFIX: &[u8] = b"outbox-acks/";
pub const DELIVERY_PREFIX: &[u8] = b"deliveries/";
pub const READY_DELIVERY_PREFIX: &[u8] = b"ready-deliveries/";
pub const ALARM_PREFIX: &[u8] = b"alarms/";
pub const SCHEDULE_PREFIX: &[u8] = b"schedules/";
pub const SCHEDULE_DELIVERY_PREFIX: &[u8] = b"schedule-deliveries/";
pub const ARTIFACT_PREFIX: &[u8] = b"artifacts/";
pub const ARTIFACT_MANIFEST_PREFIX: &[u8] = b"artifact-manifests/";
pub const EVIDENCE_PREFIX: &[u8] = b"browser-evidence/";
pub const VIEW_PREFIX: &[u8] = b"views/";
pub const SCRATCH_PREFIX: &[u8] = b"scratch/";
pub const CATALOG_SESSION_INDEX: &[u8] = b"agent-os/v1/sessions";
pub const ADMISSION_KEY: &[u8] = b"native-admission";
pub const PENDING_DISPATCH_KEY: &[u8] = b"pending-dispatch";
pub const PTY_SNAPSHOT_PREFIX: &[u8] = b"pty-snapshot/";
pub const PTY_SNAPSHOT_WINDOW_KEY: &[u8] = b"pty-snapshot-window";
pub const EXEC_LAUNCH_PREFIX: &[u8] = b"exec/launch/";
pub const EXEC_EXIT_PREFIX: &[u8] = b"exec/exit/";
pub const MEMORY_INDEX_PREFIX: &[u8] = b"memory/index/";
pub const MEMORY_BODY_PREFIX: &[u8] = b"memory/body/";
pub const MEMORY_WORKSPACE_REPO_PREFIX: &[u8] = b"memory/workspace-repo/";
pub const HOST_CATALOG_PREFIX: &[u8] = b"mesh/v1/hosts/";
pub const PREFERENCES_KEY: &[u8] = b"octoii/preferences/v1";
pub const PROVIDER_KEY_PREFIX: &[u8] = b"octoii/provider-key/v1/";
pub const APPROVED_SCRIPTS_KEY: &[u8] = b"octoii/approved-scripts/v1";
pub const DRIVER_STATE_PREFIX: &[u8] = b"state/";
pub const DRIVER_CHECKPOINT_PREFIX: &[u8] = b"ckpt/";
pub const DRIVER_ASSISTANT_STATE_KEY: &[u8] = b"state/assistant";

/// The synchronized keys permitted in a Session. Detached Inbox keys belong to `InboxStore`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreKey<'a> {
    Authority,
    Meta,
    Proc([u8; PROC_ID_LEN]),
    Log {
        proc: [u8; PROC_ID_LEN],
        seq: u64,
    },
    ApprovalRequest(&'a [u8]),
    ApprovalDecision(&'a [u8]),
    OperatorApproval([u8; 16]),
    ApprovalReceipt {
        sender: [u8; 32],
        id: [u8; 16],
    },
    ApprovalReceiptIndex {
        time_ms: u64,
        sender: [u8; 32],
        id: [u8; 16],
    },
    InboxQuarantine {
        sender: [u8; 32],
        id: [u8; 16],
    },
    Dispatch([u8; 16]),
    Outbox([u8; 16]),
    OutboxAck([u8; 16]),
    Delivery([u8; 16]),
    ReadyDelivery([u8; 16]),
    Alarm([u8; 16]),
    Schedule([u8; 16]),
    ScheduleDelivery([u8; 16]),
    Artifact(&'a [u8]),
    ArtifactManifest([u8; 32]),
    BrowserEvidence([u8; 16]),
    View(&'a [u8]),
    Scratch(&'a [u8]),
    Driver {
        proc: [u8; PROC_ID_LEN],
        key: &'a [u8],
    },
}

impl<'a> StoreKey<'a> {
    pub fn encode(self) -> Bytes {
        match self {
            Self::Authority => Bytes::from_static(AUTHORITY_KEY),
            Self::Meta => Bytes::from_static(META_KEY),
            Self::Proc(proc) => prefixed(PROC_PREFIX, &proc),
            Self::Log { proc, seq } => proc_key(LOG_PREFIX, proc, &seq.to_be_bytes()),
            Self::ApprovalRequest(id) => prefixed(APPROVAL_REQUEST_PREFIX, id),
            Self::ApprovalDecision(id) => prefixed(APPROVAL_DECISION_PREFIX, id),
            Self::OperatorApproval(id) => prefixed(OPERATOR_APPROVAL_PREFIX, &id),
            Self::ApprovalReceipt { sender, id } => {
                coordinate_key(APPROVAL_RECEIPT_PREFIX, &sender, &id)
            }
            Self::ApprovalReceiptIndex {
                time_ms,
                sender,
                id,
            } => {
                let mut prefix = Vec::with_capacity(APPROVAL_RECENT_PREFIX.len() + 8);
                prefix.extend_from_slice(APPROVAL_RECENT_PREFIX);
                prefix.extend_from_slice(&time_ms.to_be_bytes());
                coordinate_key(&prefix, &sender, &id)
            }
            Self::InboxQuarantine { sender, id } => {
                coordinate_key(INBOX_QUARANTINE_PREFIX, &sender, &id)
            }
            Self::Dispatch(id) => prefixed(DISPATCH_PREFIX, &id),
            Self::Outbox(id) => prefixed(OUTBOX_PREFIX, &id),
            Self::OutboxAck(id) => prefixed(OUTBOX_ACK_PREFIX, &id),
            Self::Delivery(id) => prefixed(DELIVERY_PREFIX, &id),
            Self::ReadyDelivery(id) => prefixed(READY_DELIVERY_PREFIX, &id),
            Self::Alarm(id) => prefixed(ALARM_PREFIX, &id),
            Self::Schedule(id) => prefixed(SCHEDULE_PREFIX, &id),
            Self::ScheduleDelivery(id) => prefixed(SCHEDULE_DELIVERY_PREFIX, &id),
            Self::Artifact(id) => prefixed(ARTIFACT_PREFIX, id),
            Self::ArtifactManifest(digest) => prefixed(ARTIFACT_MANIFEST_PREFIX, &digest),
            Self::BrowserEvidence(id) => prefixed(EVIDENCE_PREFIX, &id),
            Self::View(id) => prefixed(VIEW_PREFIX, id),
            Self::Scratch(key) => prefixed(SCRATCH_PREFIX, key),
            Self::Driver { proc, key } => proc_key(DRIVER_PREFIX, proc, key),
        }
    }

    pub fn decode(encoded: &'a [u8]) -> Option<Self> {
        if encoded == AUTHORITY_KEY {
            return Some(Self::Authority);
        }
        if encoded == META_KEY {
            return Some(Self::Meta);
        }
        let (family, suffix) = split_family(encoded)?;
        let (family, suffix) = if family == b"approvals/" {
            let (kind, suffix) = split_family(suffix)?;
            (&encoded[..family.len() + kind.len()], suffix)
        } else {
            (family, suffix)
        };
        if suffix.is_empty() {
            return None;
        }
        match family {
            PROC_PREFIX => Some(Self::Proc(suffix.try_into().ok()?)),
            LOG_PREFIX => {
                let (proc, sequence) = split_proc(suffix)?;
                let seq = u64::from_be_bytes(sequence.try_into().ok()?);
                Some(Self::Log { proc, seq })
            }
            APPROVAL_REQUEST_PREFIX => Some(Self::ApprovalRequest(suffix)),
            APPROVAL_DECISION_PREFIX => Some(Self::ApprovalDecision(suffix)),
            OPERATOR_APPROVAL_PREFIX => Some(Self::OperatorApproval(suffix.try_into().ok()?)),
            APPROVAL_RECEIPT_PREFIX => {
                let (sender, id) = split_coordinate(suffix)?;
                Some(Self::ApprovalReceipt { sender, id })
            }
            APPROVAL_RECENT_PREFIX => {
                let (time, rest) = suffix.split_first_chunk::<8>()?;
                let (sender, id) = split_coordinate(rest)?;
                Some(Self::ApprovalReceiptIndex {
                    time_ms: u64::from_be_bytes(*time),
                    sender,
                    id,
                })
            }
            INBOX_QUARANTINE_PREFIX => {
                let (sender, id) = split_coordinate(suffix)?;
                Some(Self::InboxQuarantine { sender, id })
            }
            DISPATCH_PREFIX => Some(Self::Dispatch(suffix.try_into().ok()?)),
            OUTBOX_PREFIX => Some(Self::Outbox(suffix.try_into().ok()?)),
            OUTBOX_ACK_PREFIX => Some(Self::OutboxAck(suffix.try_into().ok()?)),
            DELIVERY_PREFIX => Some(Self::Delivery(suffix.try_into().ok()?)),
            READY_DELIVERY_PREFIX => Some(Self::ReadyDelivery(suffix.try_into().ok()?)),
            ALARM_PREFIX => Some(Self::Alarm(suffix.try_into().ok()?)),
            SCHEDULE_PREFIX => Some(Self::Schedule(suffix.try_into().ok()?)),
            SCHEDULE_DELIVERY_PREFIX => Some(Self::ScheduleDelivery(suffix.try_into().ok()?)),
            ARTIFACT_PREFIX => Some(Self::Artifact(suffix)),
            ARTIFACT_MANIFEST_PREFIX => Some(Self::ArtifactManifest(suffix.try_into().ok()?)),
            EVIDENCE_PREFIX => Some(Self::BrowserEvidence(suffix.try_into().ok()?)),
            VIEW_PREFIX => Some(Self::View(suffix)),
            SCRATCH_PREFIX => Some(Self::Scratch(suffix)),
            DRIVER_PREFIX => {
                let (proc, key) = split_proc(suffix)?;
                (!key.is_empty()).then_some(Self::Driver { proc, key })
            }
            _ => None,
        }
    }

    pub fn log_prefix(proc: [u8; PROC_ID_LEN]) -> Bytes {
        proc_key(LOG_PREFIX, proc, b"")
    }

    pub fn driver_prefix(proc: [u8; PROC_ID_LEN]) -> Bytes {
        proc_key(DRIVER_PREFIX, proc, b"")
    }

    pub fn log_archive_policy() -> ArchivePolicy {
        ArchivePolicy {
            prefix: Bytes::from_static(LOG_PREFIX),
            stream_prefix_len: PROC_ID_LEN,
            hot_tail_keys: 512,
            segment_keys: 1024,
            segment_max_bytes: SEGMENT_MAX_BYTES,
        }
    }

    pub fn merge_rule(self) -> MergeRule {
        match self {
            Self::Meta => MergeRule::LastWriteWins,
            _ => MergeRule::Fenced,
        }
    }
}

fn prefixed(prefix: &[u8], suffix: &[u8]) -> Bytes {
    let mut key = Vec::with_capacity(prefix.len() + suffix.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(suffix);
    key.into()
}

fn coordinate_key(prefix: &[u8], sender: &[u8; 32], id: &[u8; 16]) -> Bytes {
    let mut key = Vec::with_capacity(prefix.len() + 48);
    key.extend_from_slice(prefix);
    key.extend_from_slice(sender);
    key.extend_from_slice(id);
    key.into()
}

fn split_coordinate(coordinate: &[u8]) -> Option<([u8; 32], [u8; 16])> {
    let (sender, id) = coordinate.split_first_chunk::<32>()?;
    Some((*sender, id.try_into().ok()?))
}

fn proc_key(prefix: &[u8], proc: [u8; PROC_ID_LEN], suffix: &[u8]) -> Bytes {
    let mut key = Vec::with_capacity(prefix.len() + PROC_ID_LEN + 1 + suffix.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(&proc);
    key.push(b'/');
    key.extend_from_slice(suffix);
    key.into()
}

fn split_family(encoded: &[u8]) -> Option<(&[u8], &[u8])> {
    let separator = encoded.iter().position(|&byte| byte == b'/')?;
    Some(encoded.split_at(separator + 1))
}

fn split_proc(suffix: &[u8]) -> Option<([u8; PROC_ID_LEN], &[u8])> {
    let (proc, tail) = suffix.split_first_chunk::<PROC_ID_LEN>()?;
    let tail = tail.strip_prefix(b"/")?;
    Some((*proc, tail))
}
