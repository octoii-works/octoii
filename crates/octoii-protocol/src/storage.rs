//! Values exposed across RPC boundaries for verified storage reads and failures.

use octoii_core::HostId;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct VolumeId(pub [u8; 16]);

#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
pub struct HlcTimestamp {
    pub physical_ms: u64,
    pub logical: u32,
    pub node_id: u32,
}

/// A verified head coordinate bound to exactly one volume.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct VolumeCursor {
    volume: VolumeId,
    epoch: u64,
    seq: u64,
    key_epoch: u32,
    head_hash: [u8; 32],
}

impl VolumeCursor {
    /// Construct a coordinate from a store's verified head.
    pub fn new(
        volume: VolumeId,
        epoch: u64,
        seq: u64,
        key_epoch: u32,
        head_hash: [u8; 32],
    ) -> Self {
        Self {
            volume,
            epoch,
            seq,
            key_epoch,
            head_hash,
        }
    }

    pub fn volume(&self) -> VolumeId {
        self.volume
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn key_epoch(&self) -> u32 {
        self.key_epoch
    }

    pub fn head_hash(&self) -> [u8; 32] {
        self.head_hash
    }
}

/// An unavailable archive segment. Its access capability stays with the store.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct ColdSegment {
    pub id: [u8; 32],
    pub key_epoch: u32,
    pub size: u64,
}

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
pub enum StorageError {
    #[error("volume head conflict at epoch {current_epoch:?}, sequence {current_seq:?}")]
    HeadConflict {
        current_hash: Option<[u8; 32]>,
        current_epoch: Option<u64>,
        current_seq: Option<u64>,
    },
    #[error("volume write precondition failed ({kind:?})")]
    PreconditionFailed {
        key: Vec<u8>,
        kind: PreconditionKind,
    },
    #[error("lease fenced ({0:?})")]
    EpochFenced(FenceState),
    #[error("GC publication fenced at {cutoff_ms}")]
    GcPublicationFenced { cutoff_ms: u64 },
    #[error("volume integrity violation ({0:?})")]
    IntegrityViolation(IntegrityKind),
    #[error("cold archive segment unavailable")]
    ColdSegmentUnavailable { blob: ColdSegment },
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
