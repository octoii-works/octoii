use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::volume::{BlobRef, HlcTimestamp, HostId, VolumeId};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FenceState {
    Unobserved,
    NoLease {
        observed_epoch: Option<u64>,
    },
    Held {
        holder: HostId,
        epoch: u64,
        expires_hlc: HlcTimestamp,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum IntegrityKind {
    ForkDetected,
    KeyEpochRollback,
    SignatureInvalid,
    CursorVolumeMismatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PreconditionKind {
    AlreadyExists,
    HashMismatch,
    InboxHeadChanged,
    ArchiveSequenceMismatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum UnsupportedOperation {
    Sync,
    Backup,
    Restore,
    StrictVolume,
    GarbageCollection,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
pub enum StoreError {
    #[error("volume head conflict at epoch {current_epoch:?}, sequence {current_seq:?}")]
    HeadConflict {
        current_hash: Option<[u8; 32]>,
        current_epoch: Option<u64>,
        current_seq: Option<u64>,
    },
    #[error("volume write precondition failed ({kind:?})")]
    PreconditionFailed { key: Bytes, kind: PreconditionKind },
    #[error("lease fenced ({0:?})")]
    EpochFenced(FenceState),
    #[error("GC publication fenced at {cutoff_ms}")]
    GcPublicationFenced { cutoff_ms: u64 },
    #[error("volume integrity violation ({0:?})")]
    IntegrityViolation(IntegrityKind),
    #[error("cold archive segment unavailable")]
    ColdSegmentUnavailable { blob: BlobRef },
    #[error("archived keys are immutable")]
    ArchivedKeyImmutable,
    #[error("volume has been tombstoned")]
    VolumeTombstoned,
    #[error("operation is unauthorized for this volume")]
    Unauthorized,
    #[error("volume {volume:?} has not been opened")]
    UnknownVolume { volume: VolumeId },
    #[error("invalid storage operation: {reason}")]
    InvalidOperation { reason: String },
    #[error("this backend does not support {operation:?}")]
    Unsupported { operation: UnsupportedOperation },
    #[error("local persistence operation {operation} failed: {detail}")]
    Persistence { operation: String, detail: String },
    #[error("inbox entry expired")]
    Expired,
    #[error("injected storage fault")]
    InjectedFault,
    #[error("the storage engine is closed")]
    EngineClosed,
    #[error("storage record schema {found:#06x} does not match {expected:#06x}")]
    SchemaMismatch { expected: u16, found: u16 },
    #[error(
        "unsupported storage record version {found} for schema {tag:#06x} (maximum {max_supported})"
    )]
    UnsupportedSchemaVersion {
        tag: u16,
        found: u16,
        max_supported: u16,
    },
    #[error("storage data is corrupt: {detail}")]
    Corrupt { detail: String },
    #[error("temporary storage failure: {detail}")]
    Transient { detail: String },
    #[error("storage resource not found")]
    NotFound,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fencing_errors_preserve_full_hlc_and_observation_state() {
        for state in [
            FenceState::Unobserved,
            FenceState::NoLease {
                observed_epoch: None,
            },
            FenceState::NoLease {
                observed_epoch: Some(u64::MAX),
            },
            FenceState::Held {
                holder: HostId([0x52; 32]),
                epoch: 435,
                expires_hlc: HlcTimestamp {
                    physical_ms: 921_117,
                    logical: u32::MAX - 2,
                    node_id: 177,
                },
            },
        ] {
            let error = StoreError::EpochFenced(state);
            let postcard = postcard::to_stdvec(&error).unwrap();
            assert_eq!(
                postcard::from_bytes::<StoreError>(&postcard).unwrap(),
                error
            );
            let json = serde_json::to_vec(&error).unwrap();
            assert_eq!(serde_json::from_slice::<StoreError>(&json).unwrap(), error);
        }
    }
}
