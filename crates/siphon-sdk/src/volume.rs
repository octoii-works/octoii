//! Volume data, synchronization and administrative contracts.

use std::any::Any;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use bytes::Bytes;
use futures_util::Stream;
use serde::{Deserialize, Serialize};

use crate::StoreError;

pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
pub type WatchStream = Pin<Box<dyn Stream<Item = Result<WatchEvent, StoreError>>>>;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct VolumeId(pub [u8; 16]);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct HostId(pub [u8; 32]);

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
pub struct Cursor {
    volume: VolumeId,
    epoch: u64,
    seq: u64,
    key_epoch: u32,
    head_hash: [u8; 32],
}

impl Cursor {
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

/// An opaque 64-byte capability together with key generation and length.
#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct BlobRef {
    id: [u8; 32],
    key: [u8; 32],
    key_epoch: u32,
    size: u64,
}

impl fmt::Debug for BlobRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BlobRef")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl BlobRef {
    /// Build an opaque reference from backend-issued capability bytes.
    pub fn new(id: [u8; 32], key: [u8; 32], key_epoch: u32, size: u64) -> Self {
        Self {
            id,
            key,
            key_epoch,
            size,
        }
    }

    /// Capability bytes for the storage backend. The second component is secret.
    pub fn capability(&self) -> (&[u8; 32], &[u8; 32]) {
        (&self.id, &self.key)
    }

    pub fn key_epoch(&self) -> u32 {
        self.key_epoch
    }

    pub fn size(&self) -> u64 {
        self.size
    }
}

/// Dropping a staged handle releases its live GC pin.
pub struct StagedBlob {
    volume: VolumeId,
    reference: BlobRef,
    pin: Box<dyn Any + Send + Sync>,
}

impl fmt::Debug for StagedBlob {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StagedBlob")
            .field("volume", &self.volume)
            .field("reference", &self.reference)
            .finish_non_exhaustive()
    }
}

impl StagedBlob {
    /// Transfer ownership of a backend's live pin into a staged capability.
    pub fn from_pin<P: Send + Sync + 'static>(
        volume: VolumeId,
        reference: BlobRef,
        pin: P,
    ) -> Self {
        Self {
            volume,
            reference,
            pin: Box::new(pin),
        }
    }

    pub fn volume(&self) -> VolumeId {
        self.volume
    }

    pub fn blob_ref(&self) -> &BlobRef {
        &self.reference
    }

    /// Borrow the live pin for validation by the backend that issued it.
    pub fn pin<P: Any>(&self) -> Option<&P> {
        self.pin.downcast_ref()
    }

    /// Transfer the original pin into a backend commit. A mismatched pin is released.
    pub fn into_pin<P: Any>(self) -> Option<P> {
        self.pin.downcast().ok().map(|pin| *pin)
    }
}

#[derive(Debug)]
pub enum BlobAttach {
    Staged(StagedBlob),
    Existing(BlobRef),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum VolumePrivacy {
    Standard,
    Strict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MergeRule {
    Fenced,
    LastWriteWins,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScanOrder {
    #[default]
    Desc,
    Asc,
}

/// Only a strictly append-only keyspace can opt into archival.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArchivePolicy {
    pub prefix: Bytes,
    pub stream_prefix_len: usize,
    pub hot_tail_keys: u32,
    pub segment_keys: u32,
    pub segment_max_bytes: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VolumeSpec {
    pub id: VolumeId,
    pub privacy: VolumePrivacy,
    pub merge_rule: MergeRule,
    pub archive_policies: Vec<ArchivePolicy>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScanPage {
    pub entries: Vec<(Bytes, Bytes)>,
    /// Exclusive continuation key in the requested direction.
    pub next_cursor: Option<Bytes>,
    pub cold_gap: Option<BlobRef>,
}

#[derive(Debug)]
pub enum AdvanceOutcome<V> {
    UpToDate,
    Advanced(V),
    ResyncRequired { current: V },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LeaseGuard {
    pub volume: VolumeId,
    pub epoch: u64,
    pub holder: HostId,
    pub expires_hlc: HlcTimestamp,
}

#[derive(Debug)]
pub enum WriteOp {
    Put {
        key: Bytes,
        value: Bytes,
        blobs: Vec<BlobAttach>,
    },
    Delete {
        key: Bytes,
    },
    ExpectAbsent {
        key: Bytes,
    },
    ExpectHash {
        key: Bytes,
        blake3: [u8; 32],
    },
    AckInboxHead {
        writer: HostId,
        head_hash: [u8; 32],
        batch_digest: [u8; 32],
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InboxEntry {
    pub id: [u8; 16],
    pub sender: HostId,
    pub hlc_ms: u64,
    pub base_cursor: Option<Cursor>,
    pub expires_ms: Option<u64>,
    pub payload: Bytes,
    pub blobs: Vec<BlobRef>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InboxHeadBatch {
    pub writer: HostId,
    pub head_hash: [u8; 32],
    pub batch_digest: [u8; 32],
    pub entries: Vec<InboxEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum WatchEvent {
    Changed { cursor: Cursor, keys: Vec<Bytes> },
    InboxChanged { volume: VolumeId, writer: HostId },
    ResyncRequired { current: Cursor },
    Tombstoned { volume: VolumeId },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncConfig {
    pub peers: Vec<HostId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncStatus {
    pub connected: Vec<HostId>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GcReport {
    pub blobs_removed: u64,
    pub bytes_removed: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ColdSegmentPolicy {
    RequireComplete,
    AllowIncomplete,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BackupOptions {
    pub cold_segments: ColdSegmentPolicy,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RestoreOptions {
    pub trusted_heads: Vec<Cursor>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub heads: Vec<Cursor>,
    pub incomplete_cold_segments: Vec<BlobRef>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StorageMetrics {
    pub volumes: u64,
    pub rows: u64,
    pub blobs: u64,
    pub pinned_blobs: u64,
    pub archive_segments: u64,
}

pub trait VolumeReader {
    type View: ReadView;

    fn open_view(&self, volume: VolumeId) -> LocalFuture<'_, Result<Self::View, StoreError>>;
    fn advance<'a>(
        &'a self,
        volume: VolumeId,
        from: &'a Cursor,
    ) -> LocalFuture<'a, Result<AdvanceOutcome<Self::View>, StoreError>>;
    /// Returns the initial authorized view and its subscription atomically.
    fn watch_prefixes(
        &self,
        volume: VolumeId,
        from: Option<Cursor>,
        prefixes: Vec<Bytes>,
    ) -> LocalFuture<'_, Result<(Self::View, WatchStream), StoreError>>;
}

pub trait ReadView {
    fn cursor(&self) -> &Cursor;
    fn get<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Option<Bytes>, StoreError>>;
    /// Attachment capabilities held by this row in the same verified snapshot.
    fn row_blobs<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Vec<BlobRef>, StoreError>>;
    fn scan_prefix<'a>(
        &'a self,
        prefix: &'a [u8],
        order: ScanOrder,
        cursor: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalFuture<'a, Result<ScanPage, StoreError>>;
    fn scan_range<'a>(
        &'a self,
        start: &'a [u8],
        end: &'a [u8],
        order: ScanOrder,
        cursor: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalFuture<'a, Result<ScanPage, StoreError>>;
    fn get_blob<'a>(&'a self, blob: &'a BlobRef) -> LocalFuture<'a, Result<Bytes, StoreError>>;
    fn read_inbox_pending(
        &self,
        limit: usize,
    ) -> LocalFuture<'_, Result<Vec<InboxHeadBatch>, StoreError>>;
}

pub trait VolumeWriter {
    /// Verify the current write fence against the backend's trusted clock.
    fn lease_time<'a>(
        &'a self,
        lease: &'a LeaseGuard,
    ) -> LocalFuture<'a, Result<HlcTimestamp, StoreError>>;

    fn acquire_lease(
        &self,
        volume: VolumeId,
        ttl_ms: u64,
    ) -> LocalFuture<'_, Result<LeaseGuard, StoreError>>;
    fn renew_lease<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        ttl_ms: u64,
    ) -> LocalFuture<'a, Result<LeaseGuard, StoreError>>;
    fn commit<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        expected: Option<&'a Cursor>,
        ops: Vec<WriteOp>,
    ) -> LocalFuture<'a, Result<Cursor, StoreError>>;
}

pub trait InboxStore {
    fn enqueue(
        &self,
        volume: VolumeId,
        entry: InboxEntry,
        blobs: Vec<BlobAttach>,
    ) -> LocalFuture<'_, Result<(), StoreError>>;
    fn peek_heads<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        max_heads: usize,
    ) -> LocalFuture<'a, Result<Vec<InboxHeadBatch>, StoreError>>;
}

pub trait BlobStaging {
    fn stage_blob(
        &self,
        volume: VolumeId,
        data: Bytes,
    ) -> LocalFuture<'_, Result<StagedBlob, StoreError>>;
}

pub trait VolumeAdmin {
    fn open_volume(&self, spec: VolumeSpec) -> LocalFuture<'_, Result<(), StoreError>>;
    fn tombstone_volume(&self, volume: VolumeId) -> LocalFuture<'_, Result<(), StoreError>>;
    fn configure_sync(&self, config: SyncConfig) -> LocalFuture<'_, Result<(), StoreError>>;
    fn sync_status(&self) -> LocalFuture<'_, Result<SyncStatus, StoreError>>;
    fn run_gc(&self, volume: Option<VolumeId>) -> LocalFuture<'_, Result<GcReport, StoreError>>;
    fn export_backup(
        &self,
        dest_path: PathBuf,
        opts: BackupOptions,
    ) -> LocalFuture<'_, Result<BackupManifest, StoreError>>;
    fn restore_backup(
        &self,
        src_path: PathBuf,
        opts: RestoreOptions,
    ) -> LocalFuture<'_, Result<BackupManifest, StoreError>>;
    fn metrics_snapshot(&self) -> LocalFuture<'_, Result<StorageMetrics, StoreError>>;
}

pub trait VolumeStore:
    VolumeReader + VolumeWriter + InboxStore + BlobStaging + VolumeAdmin
{
}

impl<T: VolumeReader + VolumeWriter + InboxStore + BlobStaging + VolumeAdmin> VolumeStore for T {}
