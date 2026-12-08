use std::{
    collections::{BTreeMap, btree_map::Entry},
    path::PathBuf,
    rc::Rc,
};

use bytes::Bytes;
use zeroize::Zeroizing;

use crate::{
    IntegrityKind, StoreError, UnsupportedOperation,
    volume::{
        AdvanceOutcome, BackupManifest, BackupOptions, BlobAttach, BlobRef, BlobStaging, Cursor,
        GcReport, HlcTimestamp, InboxEntry, InboxHeadBatch, InboxStore, LeaseGuard, LocalFuture,
        ReadView, RestoreOptions, ScanOrder, ScanPage, StagedBlob, StorageMetrics, SyncConfig,
        SyncStatus, VolumeAdmin, VolumeId, VolumePrivacy, VolumeReader, VolumeSpec, VolumeWriter,
        WatchStream, WriteOp,
    },
};

use super::{Engine, Error, NativeVolumeView, NativeVolumeWriter, VolumeReadAccess};

/// VolumeStore backed by the verified native library. Enrollment takes trusted
/// roster hashes and sealed credentials from the host's identity store.
pub struct NativeVolumeStore {
    engine: Rc<Engine>,
    volumes: BTreeMap<VolumeId, Rc<Volume>>,
    admin: Option<VolumeId>,
    backup_key: Option<Zeroizing<[u8; 32]>>,
}

struct Volume {
    spec: VolumeSpec,
    authority: [u8; 32],
    trusted_roster: [u8; 32],
    device: [u8; 32],
    recipient_seed: Zeroizing<[u8; 32]>,
    rosters: Vec<Vec<u8>>,
    envelopes: Vec<Vec<u8>>,
    writer: Option<NativeVolumeWriter>,
}

impl Volume {
    fn hub_authority(&self) -> bool {
        self.writer.as_ref().is_some_and(|writer| writer.hub)
    }

    fn access(&self) -> VolumeReadAccess<'_> {
        VolumeReadAccess {
            volume: self.spec.id,
            authority: self.authority,
            trusted_roster: self.trusted_roster,
            device: self.device,
            recipient_seed: &self.recipient_seed,
            rosters: &self.rosters,
            envelopes: &self.envelopes,
            strict: self.spec.privacy == VolumePrivacy::Strict,
        }
    }
}

impl NativeVolumeStore {
    pub async fn archive_stream(
        &self,
        lease: &LeaseGuard,
        prefix: &[u8],
        stream: &[u8],
    ) -> Result<Option<Cursor>, StoreError> {
        self.writer(lease.volume)?
            .archive_stream(lease, prefix, stream)
            .map_err(StoreError::from)?
            .await
            .map_err(StoreError::from)
    }

    pub fn new(engine: Rc<Engine>) -> Result<Self, Error> {
        let abi = &engine.abi;
        if abi.volume_read.is_none()
            || abi.volume_write.is_none()
            || abi.volume_scan.and_then(|scan| scan.open_async).is_none()
            || abi.volume_watch.is_none()
            || abi.inbox.is_none()
            || abi.admin.is_none()
            || abi.sync.is_none()
            || abi.operations.and_then(|ops| ops.archive).is_none()
        {
            return Err(Error::MissingCapabilities);
        }
        Ok(Self {
            engine,
            volumes: BTreeMap::new(),
            admin: None,
            backup_key: None,
        })
    }

    pub fn enroll(
        &mut self,
        spec: VolumeSpec,
        access: VolumeReadAccess<'_>,
        signer: Option<&[u8; 32]>,
    ) -> Result<(), StoreError> {
        self.enroll_with(spec, access, |engine, access, policies| {
            signer
                .map(|signer| engine.open_volume_writer(access, signer, policies))
                .transpose()
        })
    }

    pub fn enroll_hub_writer(
        &mut self,
        spec: VolumeSpec,
        access: VolumeReadAccess<'_>,
        signer: &[u8; 32],
        transport: impl super::AuthenticatedHubTransport,
    ) -> Result<(), StoreError> {
        self.enroll_with(spec, access, |engine, access, policies| {
            engine
                .open_hub_volume_writer(access, signer, policies, transport)
                .map(Some)
        })
    }

    /// Submit the native refresh and return a future independent of this borrow.
    /// The future stays on the same local executor as the native store.
    pub fn refresh_hub(&self, volume: VolumeId) -> LocalFuture<'static, Result<(), StoreError>> {
        let refresh = self
            .writer(volume)
            .and_then(|writer| writer.refresh_hub().map_err(StoreError::from));
        Box::pin(async move { refresh?.await.map_err(StoreError::from) })
    }

    /// Own the current Session enrollment for a read or lease operation that
    /// outlives this store's borrow. Native lease and roster checks still apply.
    pub fn session_volume(&self, id: VolumeId) -> Result<Self, StoreError> {
        let volume = self
            .volumes
            .get(&id)
            .filter(|volume| {
                volume.spec.privacy == VolumePrivacy::Standard
                    && volume.spec.merge_rule == crate::volume::MergeRule::Fenced
            })
            .ok_or(StoreError::Unauthorized)?;
        Ok(Self {
            engine: self.engine.clone(),
            volumes: BTreeMap::from([(id, volume.clone())]),
            admin: None,
            backup_key: None,
        })
    }

    pub fn is_enrolled(&self, volume: VolumeId) -> bool {
        self.volumes.contains_key(&volume)
    }

    pub async fn publish_hub_roster(
        &self,
        volume: VolumeId,
        roster: &[u8],
    ) -> Result<(), StoreError> {
        self.writer(volume)?
            .publish_hub_roster(roster)
            .map_err(StoreError::from)?
            .await
            .map_err(StoreError::from)
    }

    /// Verify the enrolled successor against the authoritative Hub before
    /// switching this store's writer or its local read credentials.
    pub async fn replace_verified_hub_writer(
        &mut self,
        spec: VolumeSpec,
        access: VolumeReadAccess<'_>,
        signer: &[u8; 32],
        transport: impl super::AuthenticatedHubTransport,
        transition_lease_ms: u64,
    ) -> Result<(), StoreError> {
        if spec.id != access.volume
            || access.strict != (spec.privacy == VolumePrivacy::Strict)
            || self.volumes.get(&spec.id).is_some_and(|previous| {
                !previous.hub_authority()
                    || previous.spec != spec
                    || previous.authority != access.authority
                    || previous.device != access.device
            })
        {
            return Err(StoreError::Unauthorized);
        }
        let writer = self
            .engine
            .open_hub_volume_writer(access, signer, &spec.archive_policies, transport)
            .map_err(StoreError::from)?;
        if writer
            .refresh_hub()
            .map_err(StoreError::from)?
            .await
            .is_err()
        {
            // The Hub may already authorize the successor while its last
            // committed ref still authenticates against the predecessor.
            // Native lease acquisition advances that ref through the verified
            // roster transition, preserving its historical data and fencing.
            writer
                .lease(None, transition_lease_ms)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)?;
            writer
                .refresh_hub()
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)?;
        }
        self.volumes
            .insert(spec.id, Rc::new(stored_volume(spec, access, Some(writer))));
        Ok(())
    }

    /// Open the verified local replica, including its detached Inbox, without Hub I/O.
    pub async fn open_cached_view(
        &self,
        volume: VolumeId,
    ) -> Result<NativeReadSnapshot, StoreError> {
        self.read_snapshot(self.volume(volume)?).await
    }

    async fn read_snapshot(&self, volume: &Volume) -> Result<NativeReadSnapshot, StoreError> {
        let native = self
            .engine
            .open_volume_view_async(volume.access(), &volume.spec.archive_policies)
            .map_err(StoreError::from)?
            .await
            .map_err(StoreError::from)?;
        NativeReadSnapshot::new(native)
    }

    pub async fn rebase_inbox(&self, volume: VolumeId, cutoff_ms: u64) -> Result<(), StoreError> {
        self.writer(volume)?
            .rebase_inbox(cutoff_ms)
            .map_err(StoreError::from)?
            .await
            .map_err(StoreError::from)
    }

    pub async fn prepare_hub_gc(&self, volume: VolumeId) -> Result<(), StoreError> {
        self.writer(volume)?
            .prepare_hub_gc()
            .map_err(StoreError::from)?
            .await
            .map_err(StoreError::from)
    }

    fn enroll_with(
        &mut self,
        spec: VolumeSpec,
        access: VolumeReadAccess<'_>,
        bind: impl FnOnce(
            &Rc<Engine>,
            VolumeReadAccess<'_>,
            &[crate::volume::ArchivePolicy],
        ) -> Result<Option<NativeVolumeWriter>, Error>,
    ) -> Result<(), StoreError> {
        if spec.id != access.volume || access.strict != (spec.privacy == VolumePrivacy::Strict) {
            return Err(StoreError::IntegrityViolation(
                IntegrityKind::CursorVolumeMismatch,
            ));
        }
        let Entry::Vacant(slot) = self.volumes.entry(spec.id) else {
            return Err(StoreError::InvalidOperation {
                reason: "volume is already enrolled".into(),
            });
        };
        let writer =
            bind(&self.engine, access, &spec.archive_policies).map_err(StoreError::from)?;
        if writer.is_none() {
            self.engine
                .open_volume_view_with_archive(access, &spec.archive_policies)
                .map_err(StoreError::from)?;
        }
        slot.insert(Rc::new(stored_volume(spec, access, writer)));
        Ok(())
    }

    /// Select the writer whose current Admin membership authorizes pack-wide
    /// operations. The native engine checks membership again on every call.
    pub fn configure_admin(
        &mut self,
        volume: VolumeId,
        backup_key: Option<&[u8; 32]>,
    ) -> Result<(), StoreError> {
        self.writer(volume)?;
        self.admin = Some(volume);
        self.backup_key = backup_key.map(|key| Zeroizing::new(*key));
        Ok(())
    }

    fn volume(&self, id: VolumeId) -> Result<&Volume, StoreError> {
        self.volumes
            .get(&id)
            .map(Rc::as_ref)
            .ok_or(StoreError::Unauthorized)
    }

    async fn read_access(&self, id: VolumeId) -> Result<&Volume, StoreError> {
        let volume = self.volume(id)?;
        if volume.hub_authority() {
            self.refresh_hub(id).await?;
        }
        Ok(volume)
    }

    fn writer(&self, id: VolumeId) -> Result<&NativeVolumeWriter, StoreError> {
        self.volume(id)?
            .writer
            .as_ref()
            .ok_or(StoreError::Unauthorized)
    }

    fn administrator(&self) -> Result<&NativeVolumeWriter, StoreError> {
        self.writer(self.admin.ok_or(StoreError::Unauthorized)?)
    }
}

fn stored_volume(
    spec: VolumeSpec,
    access: VolumeReadAccess<'_>,
    writer: Option<NativeVolumeWriter>,
) -> Volume {
    Volume {
        spec,
        authority: access.authority,
        trusted_roster: access.trusted_roster,
        device: access.device,
        recipient_seed: Zeroizing::new(*access.recipient_seed),
        rosters: access.rosters.to_vec(),
        envelopes: access.envelopes.to_vec(),
        writer,
    }
}

/// A volume snapshot with its verified cursor cached before close. Any
/// operation that reads from the backend is still rejected after close.
pub struct NativeReadSnapshot {
    native: NativeVolumeView,
    cursor: Cursor,
}

impl NativeReadSnapshot {
    fn new(native: NativeVolumeView) -> Result<Self, StoreError> {
        let cursor = native.cursor().map_err(StoreError::from)?;
        Ok(Self { native, cursor })
    }
}

impl VolumeReader for NativeVolumeStore {
    type View = NativeReadSnapshot;

    fn open_view(&self, volume: VolumeId) -> LocalFuture<'_, Result<Self::View, StoreError>> {
        Box::pin(async move {
            let volume = self.read_access(volume).await?;
            self.read_snapshot(volume).await
        })
    }

    fn advance<'a>(
        &'a self,
        volume: VolumeId,
        from: &'a Cursor,
    ) -> LocalFuture<'a, Result<AdvanceOutcome<Self::View>, StoreError>> {
        Box::pin(async move {
            let volume = self.read_access(volume).await?;
            let view = self
                .engine
                .open_volume_view_async(volume.access(), &volume.spec.archive_policies)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)?;
            let outcome = self
                .engine
                .advance_view(from, view)
                .map_err(StoreError::from)?;
            Ok(match outcome {
                AdvanceOutcome::UpToDate => AdvanceOutcome::UpToDate,
                AdvanceOutcome::Advanced(view) => {
                    AdvanceOutcome::Advanced(NativeReadSnapshot::new(view)?)
                }
                AdvanceOutcome::ResyncRequired { current } => AdvanceOutcome::ResyncRequired {
                    current: NativeReadSnapshot::new(current)?,
                },
            })
        })
    }

    fn watch_prefixes(
        &self,
        volume: VolumeId,
        from: Option<Cursor>,
        prefixes: Vec<Bytes>,
    ) -> LocalFuture<'_, Result<(Self::View, WatchStream), StoreError>> {
        Box::pin(async move {
            let volume = self.read_access(volume).await?;
            let (view, watch) = self
                .engine
                .watch_volume(
                    volume.access(),
                    &volume.spec.archive_policies,
                    from.as_ref(),
                    &prefixes,
                )
                .map_err(StoreError::from)?;
            let view = NativeReadSnapshot::new(view)?;
            let stream = futures_util::stream::unfold(watch, |mut watch| async move {
                watch
                    .next()
                    .await
                    .map(|result| (result.map_err(StoreError::from), watch))
            });
            Ok((view, Box::pin(stream) as WatchStream))
        })
    }
}

impl ReadView for NativeReadSnapshot {
    fn cursor(&self) -> &Cursor {
        &self.cursor
    }

    fn get<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Option<Bytes>, StoreError>> {
        Box::pin(async move {
            let value = self
                .native
                .get(key)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)?;
            Ok(value.map(Bytes::from_owner))
        })
    }

    fn row_blobs<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Vec<BlobRef>, StoreError>> {
        Box::pin(async move {
            self.native
                .row_blobs(key)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn scan_prefix<'a>(
        &'a self,
        prefix: &'a [u8],
        order: ScanOrder,
        cursor: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalFuture<'a, Result<ScanPage, StoreError>> {
        Box::pin(async move {
            self.native
                .scan_prefix(prefix, order, cursor, limit)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn scan_range<'a>(
        &'a self,
        start: &'a [u8],
        end: &'a [u8],
        order: ScanOrder,
        cursor: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalFuture<'a, Result<ScanPage, StoreError>> {
        Box::pin(async move {
            self.native
                .scan_range(start, end, order, cursor, limit)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn get_blob<'a>(&'a self, blob: &'a BlobRef) -> LocalFuture<'a, Result<Bytes, StoreError>> {
        Box::pin(async move {
            self.native
                .get_blob(blob)
                .map_err(StoreError::from)?
                .await
                .map(Bytes::from_owner)
                .map_err(StoreError::from)
        })
    }

    fn read_inbox_pending(
        &self,
        limit: usize,
    ) -> LocalFuture<'_, Result<Vec<InboxHeadBatch>, StoreError>> {
        Box::pin(async move {
            self.native
                .read_inbox_pending(limit)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }
}

impl VolumeWriter for NativeVolumeStore {
    fn lease_time<'a>(
        &'a self,
        guard: &'a LeaseGuard,
    ) -> LocalFuture<'a, Result<HlcTimestamp, StoreError>> {
        Box::pin(async move {
            self.writer(guard.volume)?
                .lease_time(guard)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn acquire_lease(
        &self,
        volume: VolumeId,
        ttl_ms: u64,
    ) -> LocalFuture<'_, Result<LeaseGuard, StoreError>> {
        Box::pin(async move {
            self.writer(volume)?
                .lease(None, ttl_ms)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn renew_lease<'a>(
        &'a self,
        guard: &'a LeaseGuard,
        ttl_ms: u64,
    ) -> LocalFuture<'a, Result<LeaseGuard, StoreError>> {
        Box::pin(async move {
            self.writer(guard.volume)?
                .lease(Some(guard), ttl_ms)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn commit<'a>(
        &'a self,
        guard: &'a LeaseGuard,
        expected: Option<&'a Cursor>,
        ops: Vec<WriteOp>,
    ) -> LocalFuture<'a, Result<Cursor, StoreError>> {
        Box::pin(async move {
            if expected.is_some_and(|cursor| cursor.volume() != guard.volume) {
                return Err(StoreError::IntegrityViolation(
                    IntegrityKind::CursorVolumeMismatch,
                ));
            }
            self.writer(guard.volume)?
                .commit_optional(guard, expected, ops)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }
}

impl InboxStore for NativeVolumeStore {
    fn enqueue(
        &self,
        volume: VolumeId,
        entry: InboxEntry,
        blobs: Vec<BlobAttach>,
    ) -> LocalFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.writer(volume)?
                .enqueue_inbox(entry, blobs)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }
    fn peek_heads<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        max_heads: usize,
    ) -> LocalFuture<'a, Result<Vec<InboxHeadBatch>, StoreError>> {
        Box::pin(async move {
            self.writer(lease.volume)?
                .peek_inbox_heads(lease, max_heads)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }
}

impl BlobStaging for NativeVolumeStore {
    fn stage_blob(
        &self,
        volume: VolumeId,
        data: Bytes,
    ) -> LocalFuture<'_, Result<StagedBlob, StoreError>> {
        Box::pin(async move {
            self.writer(volume)?
                .stage_blob_async(&data)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }
}

impl VolumeAdmin for NativeVolumeStore {
    fn open_volume(&self, spec: VolumeSpec) -> LocalFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            if self.volume(spec.id)?.spec != spec {
                return Err(StoreError::InvalidOperation {
                    reason: "volume spec differs from its authorized binding".into(),
                });
            }
            self.open_view(spec.id).await.map(drop)
        })
    }

    fn tombstone_volume(&self, volume: VolumeId) -> LocalFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.writer(volume)?
                .tombstone()
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn configure_sync(&self, config: SyncConfig) -> LocalFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.administrator()?
                .configure_sync(config)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn sync_status(&self) -> LocalFuture<'_, Result<SyncStatus, StoreError>> {
        Box::pin(async move {
            self.administrator()?
                .sync_status()
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn run_gc(&self, volume: Option<VolumeId>) -> LocalFuture<'_, Result<GcReport, StoreError>> {
        Box::pin(async move {
            self.administrator()?
                .run_gc(volume)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn export_backup(
        &self,
        path: PathBuf,
        options: BackupOptions,
    ) -> LocalFuture<'_, Result<BackupManifest, StoreError>> {
        Box::pin(async move {
            let key = self.backup_key.as_ref().ok_or(StoreError::Unsupported {
                operation: UnsupportedOperation::Backup,
            })?;
            self.administrator()?
                .export_backup(&path, key, options)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn restore_backup(
        &self,
        path: PathBuf,
        options: RestoreOptions,
    ) -> LocalFuture<'_, Result<BackupManifest, StoreError>> {
        Box::pin(async move {
            let key = self.backup_key.as_ref().ok_or(StoreError::Unsupported {
                operation: UnsupportedOperation::Restore,
            })?;
            self.administrator()?
                .restore_backup(&path, key, options)
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }

    fn metrics_snapshot(&self) -> LocalFuture<'_, Result<StorageMetrics, StoreError>> {
        Box::pin(async move {
            self.administrator()?
                .metrics_snapshot()
                .map_err(StoreError::from)?
                .await
                .map_err(StoreError::from)
        })
    }
}
