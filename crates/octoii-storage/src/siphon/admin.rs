use std::cell::RefCell;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;

use siphon_db::backup::{
    BackupColdSegments, BackupKey, IsolatedBackup, export_backup, restore_backup,
};
use siphon_store::{DeviceRoster, is_scope_tombstone};

use super::*;
use crate::UnsupportedOperation;

/// Host transport for the authenticated Siphon sync sessions.
pub trait VolumeSyncControl {
    fn configure(&self, config: SyncConfig) -> LocalFuture<'_, Result<()>>;
    fn status(&self) -> LocalFuture<'_, Result<SyncStatus>>;
}

#[derive(Default)]
pub(super) struct Admin {
    backup_key: Option<BackupKey>,
    rosters: BTreeMap<VolumeId, DeviceRoster>,
    recovered: RefCell<Option<Arc<IsolatedBackup>>>,
    sync: Option<Rc<dyn VolumeSyncControl>>,
    #[cfg(unix)]
    pack: Option<Arc<siphon_store::PackStore>>,
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver>
    SiphonVolumeStore<C, R, A, K, DaemonWriter>
{
    pub fn configure_backup(&mut self, recovery_key: &ScopeKey) {
        self.admin.backup_key = Some(BackupKey::new(recovery_key));
    }

    pub fn update_backup_roster(&mut self, roster: DeviceRoster) -> Result<()> {
        let volume = VolumeId(roster.scope_id.0);
        self.binding(volume)?;
        let authority = VerifyingKey::from_bytes(&self.authority.0)
            .map_err(|_| StoreError::IntegrityViolation(IntegrityKind::SignatureInvalid))?;
        roster
            .verify_signature(&authority)
            .map_err(DbError::from)
            .map_err(db_error)?;
        if self.admin.rosters.get(&volume).is_some_and(|prior| {
            roster.revision < prior.revision || roster.key_epoch < prior.key_epoch
        }) {
            return Err(StoreError::IntegrityViolation(
                IntegrityKind::KeyEpochRollback,
            ));
        }
        self.admin.rosters.insert(volume, roster);
        Ok(())
    }

    /// Obtain a separately opened historical, read-only archive.
    pub fn isolated_backup(&self) -> Option<Arc<IsolatedBackup>> {
        self.admin.recovered.borrow().clone()
    }

    pub fn attach_sync_control(&mut self, sync: Rc<dyn VolumeSyncControl>) {
        self.admin.sync = Some(sync);
    }

    #[cfg(unix)]
    pub fn attach_local_pack(&mut self, pack: Arc<siphon_store::PackStore>) {
        self.admin.pack = Some(pack);
    }

    #[cfg(unix)]
    async fn gc_pack(&self, volume: Option<VolumeId>) -> Result<GcReport> {
        if let Some(volume) = volume {
            self.binding(volume)?;
        }
        let pack = self
            .admin
            .pack
            .as_ref()
            .ok_or_else(|| unsupported(UnsupportedOperation::GarbageCollection))?;
        let epoch = pack.begin_gc().map_err(DbError::from).map_err(db_error)?;
        let mut roots = siphon_store::GcRoots::default();
        let journal = pack.journal_identity();
        for head in epoch.heads() {
            if is_scope_tombstone(head) {
                head.verify_signature()
                    .map_err(DbError::from)
                    .map_err(db_error)?;
                roots.live_chunk_ids.extend(head.auth_ref);
                continue;
            }
            let binding = self.binding(VolumeId(head.scope_id.0))?;
            if binding.reader().chunks().journal_identity() != journal {
                return Err(invalid("GC bindings must use the same pack journal"));
            }
            roots.live_chunk_ids.extend(
                binding
                    .reader()
                    .reachable_retained_head_ids(head, 2)
                    .await
                    .map_err(db_error)?,
            );
        }
        // The store verifies the captured epoch again when committing compaction.
        let pack = pack.clone();
        match tokio::task::spawn_blocking(move || pack.collect_garbage(epoch, &roots))
            .await
            .map_err(|error| persistence("run pack GC", std::io::Error::other(error)))?
            .map_err(DbError::from)
            .map_err(db_error)?
        {
            siphon_store::GcOutcome::Compacted(stats) => Ok(GcReport {
                blobs_removed: stats.removed_entries as u64,
                bytes_removed: stats.reclaimed_bytes,
            }),
            siphon_store::GcOutcome::Stale => Err(invalid("GC mark changed during collection")),
        }
    }
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver> VolumeAdmin
    for SiphonVolumeStore<C, R, A, K, DaemonWriter>
{
    fn open_volume(&self, spec: VolumeSpec) -> LocalFuture<'_, Result<()>> {
        Box::pin(async move {
            let binding = self.binding(spec.id)?;
            if binding.spec != spec {
                return Err(invalid("volume spec differs from its authorized binding"));
            }
            binding
                .reader()
                .verified_current_head()
                .await
                .map_err(db_error)
                .and_then(|head| {
                    if head.as_ref().is_some_and(is_scope_tombstone) {
                        Err(StoreError::VolumeTombstoned)
                    } else {
                        Ok(())
                    }
                })
        })
    }

    fn tombstone_volume(&self, volume: VolumeId) -> LocalFuture<'_, Result<()>> {
        Box::pin(self.tombstone(volume))
    }

    fn configure_sync(&self, config: SyncConfig) -> LocalFuture<'_, Result<()>> {
        Box::pin(async move {
            self.admin
                .sync
                .as_ref()
                .ok_or_else(|| unsupported(UnsupportedOperation::Sync))?
                .configure(config)
                .await
        })
    }

    fn sync_status(&self) -> LocalFuture<'_, Result<SyncStatus>> {
        Box::pin(async move {
            self.admin
                .sync
                .as_ref()
                .ok_or_else(|| unsupported(UnsupportedOperation::Sync))?
                .status()
                .await
        })
    }

    fn run_gc(&self, volume: Option<VolumeId>) -> LocalFuture<'_, Result<GcReport>> {
        #[cfg(unix)]
        return Box::pin(self.gc_pack(volume));
        #[cfg(not(unix))]
        Box::pin(async move {
            if let Some(volume) = volume {
                self.binding(volume)?;
            }
            Err(unsupported(UnsupportedOperation::GarbageCollection))
        })
    }

    fn export_backup(
        &self,
        dest_path: PathBuf,
        opts: BackupOptions,
    ) -> LocalFuture<'_, Result<BackupManifest>> {
        Box::pin(async move {
            let key = self
                .admin
                .backup_key
                .as_ref()
                .ok_or_else(|| unsupported(UnsupportedOperation::Backup))?;
            let mut captures = Vec::new();
            let cold_segments = match opts.cold_segments {
                ColdSegmentPolicy::RequireComplete => BackupColdSegments::RequireComplete,
                ColdSegmentPolicy::AllowIncomplete => BackupColdSegments::AllowIncomplete,
            };
            for (&volume, binding) in &self.volumes {
                if binding
                    .reader()
                    .verified_current_head()
                    .await
                    .map_err(db_error)?
                    .is_none()
                {
                    continue;
                }
                let capture = binding
                    .reader()
                    .capture_backup_with_policy(
                        &binding.inbox_writers,
                        self.admin.rosters.get(&volume).cloned(),
                        cold_segments,
                    )
                    .await
                    .map_err(db_error)?;
                captures.push(capture);
            }
            let heads = captures
                .iter()
                .map(|capture| cursor(&capture.volume().head))
                .collect::<Result<_>>()?;
            let incomplete_cold_segments = captures
                .iter()
                .flat_map(|capture| &capture.volume().incomplete_cold_segments)
                .map(from_blob)
                .collect();
            let directory = dest_path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            let mut staged = tempfile::NamedTempFile::new_in(directory)
                .map_err(|error| persistence("stage backup", error))?;
            export_backup(staged.as_file_mut(), key, &captures)
                .await
                .map_err(db_error)?;
            staged
                .as_file()
                .sync_all()
                .map_err(|error| persistence("sync backup", error))?;
            staged
                .persist_noclobber(&dest_path)
                .map_err(|error| persistence("publish backup", error.error))?;
            #[cfg(unix)]
            File::open(directory)
                .and_then(|directory| directory.sync_all())
                .map_err(|error| persistence("sync backup directory", error))?;
            Ok(BackupManifest {
                heads,
                incomplete_cold_segments,
            })
        })
    }

    fn restore_backup(
        &self,
        src_path: PathBuf,
        opts: RestoreOptions,
    ) -> LocalFuture<'_, Result<BackupManifest>> {
        Box::pin(async move {
            let key = self
                .admin
                .backup_key
                .as_ref()
                .ok_or_else(|| unsupported(UnsupportedOperation::Restore))?;
            let mut input =
                File::open(src_path).map_err(|error| persistence("open backup", error))?;
            let recovered = restore_backup(&mut input, key).map_err(db_error)?;
            let heads = recovered
                .volumes()
                .values()
                .map(|volume| cursor(&volume.head))
                .collect::<Result<Vec<_>>>()?;
            let incomplete_cold_segments = recovered
                .volumes()
                .values()
                .flat_map(|volume| &volume.incomplete_cold_segments)
                .map(from_blob)
                .collect();
            for trusted in &opts.trusted_heads {
                let head = heads
                    .iter()
                    .find(|head| head.volume() == trusted.volume())
                    .ok_or(StoreError::IntegrityViolation(
                        IntegrityKind::CursorVolumeMismatch,
                    ))?;
                check_progress(trusted, head)?;
            }
            self.admin.recovered.replace(Some(Arc::new(recovered)));
            Ok(BackupManifest {
                heads,
                incomplete_cold_segments,
            })
        })
    }

    fn metrics_snapshot(&self) -> LocalFuture<'_, Result<StorageMetrics>> {
        Box::pin(async move {
            let mut metrics = StorageMetrics::default();
            for binding in self.volumes.values() {
                let reader = binding.reader();
                let view = match reader.snapshot().await {
                    Ok(view) => view,
                    Err(DbError::Store(DbStoreError::ScopeTombstoned)) => continue,
                    Err(error) => return Err(db_error(error)),
                };
                metrics.volumes += 1;
                metrics.rows += reader
                    .scan(&view, KeyRange::default())
                    .await
                    .map_err(db_error)?
                    .iter()
                    .filter(|(key, _)| visible(key))
                    .count() as u64;
            }
            Ok(metrics)
        })
    }
}

fn cursor(head: &SignedRefHead) -> Result<Cursor> {
    let hash = head.hash().map_err(DbError::from).map_err(db_error)?;
    Ok(head_cursor(head.scope_id, Some(head), Some(hash)))
}

fn unsupported(operation: UnsupportedOperation) -> StoreError {
    StoreError::Unsupported { operation }
}

fn persistence(operation: &str, error: std::io::Error) -> StoreError {
    StoreError::Persistence {
        operation: operation.to_owned(),
        detail: error.to_string(),
    }
}
