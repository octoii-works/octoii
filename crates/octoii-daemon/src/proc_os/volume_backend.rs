use std::path::PathBuf;

use bytes::Bytes;
use octoii_storage::{
    AdvanceOutcome, BackupManifest, BackupOptions, BlobRef, Cursor, GcReport, HlcTimestamp,
    InboxHeadBatch, LeaseGuard, LocalFuture, ReadView, RestoreOptions, ScanOrder, ScanPage,
    StorageMetrics, StoreError, SyncConfig, SyncStatus, VolumeAdmin, VolumeId, VolumeReader,
    VolumeSpec, VolumeWriter, WatchStream, WriteOp,
    native::{NativeReadSnapshot, NativeVolumeStore},
};

use super::RustBackend;

type Result<T> = std::result::Result<T, StoreError>;

// Preserve the same domain policy while both pack providers are deployed.
pub(super) enum Backend {
    Rust(Box<RustBackend>),
    Native(Box<NativeVolumeStore>),
}

pub(super) enum View {
    Rust(<RustBackend as VolumeReader>::View),
    Native(NativeReadSnapshot),
}

macro_rules! forward {
    ($this:expr, $method:ident($($arg:expr),*)) => {
        match $this {
            Self::Rust(store) => store.$method($($arg),*),
            Self::Native(store) => store.$method($($arg),*),
        }
    };
}

impl VolumeReader for Backend {
    type View = View;

    fn open_view(&self, volume: VolumeId) -> LocalFuture<'_, Result<View>> {
        Box::pin(async move {
            match self {
                Self::Rust(store) => store.open_view(volume).await.map(View::Rust),
                Self::Native(store) => store.open_view(volume).await.map(View::Native),
            }
        })
    }

    fn advance<'a>(
        &'a self,
        volume: VolumeId,
        from: &'a Cursor,
    ) -> LocalFuture<'a, Result<AdvanceOutcome<View>>> {
        Box::pin(async move {
            match self {
                Self::Rust(store) => store
                    .advance(volume, from)
                    .await
                    .map(|outcome| map_view(outcome, View::Rust)),
                Self::Native(store) => store
                    .advance(volume, from)
                    .await
                    .map(|outcome| map_view(outcome, View::Native)),
            }
        })
    }

    fn watch_prefixes(
        &self,
        volume: VolumeId,
        from: Option<Cursor>,
        prefixes: Vec<Bytes>,
    ) -> LocalFuture<'_, Result<(View, WatchStream)>> {
        Box::pin(async move {
            match self {
                Self::Rust(store) => store
                    .watch_prefixes(volume, from, prefixes)
                    .await
                    .map(|(view, watch)| (View::Rust(view), watch)),
                Self::Native(store) => store
                    .watch_prefixes(volume, from, prefixes)
                    .await
                    .map(|(view, watch)| (View::Native(view), watch)),
            }
        })
    }
}

fn map_view<T>(outcome: AdvanceOutcome<T>, wrap: impl FnOnce(T) -> View) -> AdvanceOutcome<View> {
    match outcome {
        AdvanceOutcome::UpToDate => AdvanceOutcome::UpToDate,
        AdvanceOutcome::Advanced(view) => AdvanceOutcome::Advanced(wrap(view)),
        AdvanceOutcome::ResyncRequired { current } => AdvanceOutcome::ResyncRequired {
            current: wrap(current),
        },
    }
}

impl ReadView for View {
    fn cursor(&self) -> &Cursor {
        forward!(self, cursor())
    }

    fn get<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Option<Bytes>>> {
        forward!(self, get(key))
    }

    fn row_blobs<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Vec<BlobRef>>> {
        forward!(self, row_blobs(key))
    }

    fn scan_prefix<'a>(
        &'a self,
        prefix: &'a [u8],
        order: ScanOrder,
        cursor: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalFuture<'a, Result<ScanPage>> {
        forward!(self, scan_prefix(prefix, order, cursor, limit))
    }

    fn scan_range<'a>(
        &'a self,
        start: &'a [u8],
        end: &'a [u8],
        order: ScanOrder,
        cursor: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalFuture<'a, Result<ScanPage>> {
        forward!(self, scan_range(start, end, order, cursor, limit))
    }

    fn get_blob<'a>(&'a self, blob: &'a BlobRef) -> LocalFuture<'a, Result<Bytes>> {
        forward!(self, get_blob(blob))
    }

    fn read_inbox_pending(&self, limit: usize) -> LocalFuture<'_, Result<Vec<InboxHeadBatch>>> {
        forward!(self, read_inbox_pending(limit))
    }
}

impl VolumeWriter for Backend {
    fn lease_time<'a>(&'a self, lease: &'a LeaseGuard) -> LocalFuture<'a, Result<HlcTimestamp>> {
        forward!(self, lease_time(lease))
    }

    fn acquire_lease(&self, volume: VolumeId, ttl_ms: u64) -> LocalFuture<'_, Result<LeaseGuard>> {
        forward!(self, acquire_lease(volume, ttl_ms))
    }

    fn renew_lease<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        ttl_ms: u64,
    ) -> LocalFuture<'a, Result<LeaseGuard>> {
        forward!(self, renew_lease(lease, ttl_ms))
    }

    fn commit<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        expected: Option<&'a Cursor>,
        ops: Vec<WriteOp>,
    ) -> LocalFuture<'a, Result<Cursor>> {
        forward!(self, commit(lease, expected, ops))
    }
}

impl VolumeAdmin for Backend {
    fn open_volume(&self, spec: VolumeSpec) -> LocalFuture<'_, Result<()>> {
        forward!(self, open_volume(spec))
    }
    fn tombstone_volume(&self, volume: VolumeId) -> LocalFuture<'_, Result<()>> {
        forward!(self, tombstone_volume(volume))
    }
    fn configure_sync(&self, config: SyncConfig) -> LocalFuture<'_, Result<()>> {
        forward!(self, configure_sync(config))
    }
    fn sync_status(&self) -> LocalFuture<'_, Result<SyncStatus>> {
        forward!(self, sync_status())
    }
    fn run_gc(&self, volume: Option<VolumeId>) -> LocalFuture<'_, Result<GcReport>> {
        forward!(self, run_gc(volume))
    }
    fn export_backup(
        &self,
        path: PathBuf,
        opts: BackupOptions,
    ) -> LocalFuture<'_, Result<BackupManifest>> {
        forward!(self, export_backup(path, opts))
    }
    fn restore_backup(
        &self,
        path: PathBuf,
        opts: RestoreOptions,
    ) -> LocalFuture<'_, Result<BackupManifest>> {
        forward!(self, restore_backup(path, opts))
    }
    fn metrics_snapshot(&self) -> LocalFuture<'_, Result<StorageMetrics>> {
        forward!(self, metrics_snapshot())
    }
}
