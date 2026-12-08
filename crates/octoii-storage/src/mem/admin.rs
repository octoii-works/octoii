use super::*;

impl VolumeAdmin for MemVolumeStore {
    fn open_volume(&self, spec: VolumeSpec) -> LocalFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut engine = self.lock()?;
            if let Some(volume) = engine.image.volumes.get(&spec.id) {
                volume.check_live()?;
                return if volume.spec == spec {
                    Ok(())
                } else {
                    Err(invalid(
                        "volume already opened with a different specification",
                    ))
                };
            }
            let id = spec.id;
            let mut image = engine.image.clone();
            image.volumes.insert(id, Arc::new(Volume::new(spec)?));
            engine.publish(image)?;
            engine.open.insert(id, Arc::new(AtomicBool::new(false)));
            Ok(())
        })
    }

    fn tombstone_volume(&self, volume: VolumeId) -> LocalFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut engine = self.lock()?;
            let mut image = engine.image.clone();
            let state = Arc::make_mut(
                image
                    .volumes
                    .get_mut(&volume)
                    .ok_or(StoreError::UnknownVolume { volume })?,
            );
            if state.tombstoned {
                return Ok(());
            }
            state.tombstoned = true;
            state.rows.clear();
            state.archives.clear();
            state.inbox.clear();
            engine.publish(image)?;
            if let Some(revoked) = engine.open.get(&volume) {
                revoked.store(true, Ordering::Release);
            }
            engine.notify(volume, WatchEvent::Tombstoned { volume });
            engine.watch.remove(&volume);
            Ok(())
        })
    }

    fn configure_sync(&self, _config: SyncConfig) -> LocalFuture<'_, Result<()>> {
        Box::pin(async { Err(unsupported(UnsupportedOperation::Sync)) })
    }

    fn sync_status(&self) -> LocalFuture<'_, Result<SyncStatus>> {
        Box::pin(async { Err(unsupported(UnsupportedOperation::Sync)) })
    }

    fn run_gc(&self, volume: Option<VolumeId>) -> LocalFuture<'_, Result<GcReport>> {
        Box::pin(async move {
            let mut engine = self.lock()?;
            if let Some(volume) = volume
                && !engine.image.volumes.contains_key(&volume)
            {
                return Err(StoreError::UnknownVolume { volume });
            }
            let mut image = engine.image.clone();
            let mut report = GcReport::default();
            for (id, state) in &mut image.volumes {
                if volume.is_some_and(|volume| volume != *id) {
                    continue;
                }
                let mut roots = BTreeSet::new();
                state.roots(&mut roots);
                for snapshot in engine
                    .snapshots
                    .iter()
                    .filter(|(volume, _)| *volume == *id)
                    .filter_map(|(_, snapshot)| snapshot.upgrade())
                {
                    snapshot.roots(&mut roots);
                }
                roots.extend(
                    engine
                        .staged
                        .iter()
                        .filter_map(|((volume, reference), stage)| {
                            (*volume == *id && stage.pin.strong_count() != 0)
                                .then_some(reference.clone())
                        }),
                );
                Arc::make_mut(state).blobs.retain(|reference, data| {
                    let retained = roots.contains(reference);
                    if !retained {
                        report.blobs_removed += 1;
                        report.bytes_removed += data.len() as u64;
                    }
                    retained
                });
            }
            engine.publish(image)?;
            engine
                .snapshots
                .retain(|(_, snapshot)| snapshot.strong_count() != 0);
            engine.staged.retain(|(id, _), staged| {
                volume.is_some_and(|volume| volume != *id) || staged.pin.strong_count() != 0
            });
            Ok(report)
        })
    }

    fn export_backup(
        &self,
        _dest_path: std::path::PathBuf,
        _opts: BackupOptions,
    ) -> LocalFuture<'_, Result<BackupManifest>> {
        Box::pin(async { Err(unsupported(UnsupportedOperation::Backup)) })
    }

    fn restore_backup(
        &self,
        _src_path: std::path::PathBuf,
        _opts: RestoreOptions,
    ) -> LocalFuture<'_, Result<BackupManifest>> {
        Box::pin(async { Err(unsupported(UnsupportedOperation::Restore)) })
    }

    fn metrics_snapshot(&self) -> LocalFuture<'_, Result<StorageMetrics>> {
        Box::pin(async move {
            let engine = self.lock()?;
            let mut result = StorageMetrics {
                pinned_blobs: engine
                    .staged
                    .values()
                    .filter(|stage| stage.pin.strong_count() != 0)
                    .count() as u64,
                ..StorageMetrics::default()
            };
            for state in engine
                .image
                .volumes
                .values()
                .filter(|state| !state.tombstoned)
            {
                result.volumes += 1;
                result.rows += state.rows.len() as u64;
                result.blobs += state.blobs.len() as u64;
                for segment in state.archives.values().flatten() {
                    result.archive_segments += 1;
                    result.rows += segment.rows.len() as u64;
                }
            }
            Ok(result)
        })
    }
}
