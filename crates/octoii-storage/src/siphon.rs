//! Volume transactions backed by verified, encrypted Siphon scopes.

use std::cmp::Ordering;
use std::collections::{BTreeMap, VecDeque};
use std::num::{NonZeroU32, NonZeroUsize};
use std::ops::{Bound, RangeInclusive};
use std::rc::Rc;

use bytes::Bytes;
use ed25519_dalek::VerifyingKey;
use futures_util::stream;
use siphon_db::archive::ArchivePolicy as DbArchivePolicy;
use siphon_db::inbox::{AckInboxHead, INBOX_PREFIX, InboxLimits};
use siphon_db::{DbError, KeyRange, Scope, ScopeReader, ScopeSnapshot, ScopeTx};
use siphon_store::{
    AuthVerifier, ChunkCap, ChunkId, ChunkKey, ChunkPin, ChunkStore, DeviceId, Durability,
    HlcTimestamp as DbTimestamp, KeyEnvelope, KeyError, Lease, RefHash, RefStore, RefWatch,
    RefWatchUpdate, ScopeId, ScopeKey, ScopeKeyResolver, SignedRefHead, StoreError as DbStoreError,
    WatchFilter,
};
use x25519_dalek::StaticSecret;

mod admin;
pub use admin::VolumeSyncControl;
#[cfg(all(test, unix))]
mod tests;

use crate::volume::*;
use crate::{
    DaemonWriter, FenceState, IntegrityKind, PreconditionKind, ReadOnlyEnvelope, StoreError, Volume,
};

type Result<T> = std::result::Result<T, StoreError>;
const INBOX_LIMITS: InboxLimits = InboxLimits {
    max_entries: 128,
    max_payload_bytes: 4 * 1024 * 1024,
};

/// Only scoped, reader-only handles can enter a desktop store.
pub struct SiphonDesktop {
    envelope: ReadOnlyEnvelope,
}

/// Decryption material for a single authorized desktop volume.
pub struct SiphonReadKeys {
    scope: ScopeId,
    epochs: BTreeMap<u32, ScopeKey>,
}

impl SiphonReadKeys {
    pub fn open_envelopes(
        allowed: &ReadOnlyEnvelope,
        volume: Volume,
        recipient: &StaticSecret,
        envelopes: &[KeyEnvelope],
    ) -> Result<Self> {
        if !allowed.permits(volume) {
            return Err(StoreError::Unauthorized);
        }
        let scope = ScopeId(volume.id(allowed.authority()).0);
        if envelopes.is_empty() || envelopes.iter().any(|key| key.scope_id != scope) {
            return Err(StoreError::Unauthorized);
        }
        let authority = VerifyingKey::from_bytes(&allowed.authority().0)
            .map_err(|_| StoreError::IntegrityViolation(IntegrityKind::SignatureInvalid))?;
        let mut epochs = BTreeMap::new();
        for envelope in envelopes {
            let key = envelope
                .open(recipient, &authority)
                .map_err(|_| StoreError::IntegrityViolation(IntegrityKind::SignatureInvalid))?;
            if let Some(previous) = epochs.insert(envelope.key_epoch, key.clone())
                && previous != key
            {
                return Err(StoreError::IntegrityViolation(
                    IntegrityKind::KeyEpochRollback,
                ));
            }
        }
        Ok(Self { scope, epochs })
    }
}

impl ScopeKeyResolver for SiphonReadKeys {
    fn resolve_scope_key(
        &self,
        scope: ScopeId,
        key_epoch: u32,
    ) -> std::result::Result<ScopeKey, KeyError> {
        if scope == self.scope
            && let Some(key) = self.epochs.get(&key_epoch)
        {
            return Ok(key.clone());
        }
        Err(KeyError::Unavailable { scope, key_epoch })
    }
}

/// Embedded clients can publish detached intents for authorized sessions.
pub struct SiphonEmbedded {
    envelope: ReadOnlyEnvelope,
}

pub struct SiphonVolumeStore<C, R, A, K, Access = DaemonWriter> {
    authority: HostId,
    clock: Rc<dyn Fn() -> HlcTimestamp>,
    access: Access,
    volumes: BTreeMap<VolumeId, Rc<Binding<C, R, A, K>>>,
    admin: admin::Admin,
}

struct Binding<C, R, A, K> {
    scope: ScopeHandle<C, R, A, K>,
    inbox_writers: Vec<DeviceId>,
    archive: Vec<DbArchivePolicy>,
    spec: VolumeSpec,
}

enum ScopeHandle<C, R, A, K> {
    Reader(Box<ScopeReader<C, R, A, K>>),
    Writer(Box<Scope<C, R, A, K>>),
}

impl<C, R, A, K> Binding<C, R, A, K> {
    fn reader(&self) -> &ScopeReader<C, R, A, K> {
        match &self.scope {
            ScopeHandle::Reader(scope) => scope,
            ScopeHandle::Writer(scope) => scope.reader(),
        }
    }

    fn writer(&self) -> Result<&Scope<C, R, A, K>> {
        match &self.scope {
            ScopeHandle::Writer(scope) => Ok(scope),
            ScopeHandle::Reader(_) => Err(StoreError::Unauthorized),
        }
    }
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver>
    SiphonVolumeStore<C, R, A, K, DaemonWriter>
{
    pub fn daemon_writer(authority: HostId, clock: impl Fn() -> HlcTimestamp + 'static) -> Self {
        Self::new(authority, DaemonWriter, clock)
    }

    pub fn enroll(
        &mut self,
        volume: Volume,
        writer: Scope<C, R, A, K>,
        inbox_writers: Vec<DeviceId>,
    ) -> Result<VolumeId> {
        if volume == Volume::Secrets && !writer.reader().strict_encryption() {
            return Err(invalid("Secrets requires strict encryption"));
        }
        self.bind(volume, ScopeHandle::Writer(Box::new(writer)), inbox_writers)
    }
}

impl<C, R, A> SiphonVolumeStore<C, R, A, SiphonReadKeys, SiphonDesktop> {
    pub fn desktop(envelope: ReadOnlyEnvelope) -> Self {
        Self::new(
            envelope.authority(),
            SiphonDesktop { envelope },
            HlcTimestamp::default,
        )
    }

    pub fn enroll(
        &mut self,
        volume: Volume,
        reader: ScopeReader<C, R, A, SiphonReadKeys>,
        inbox_writers: Vec<DeviceId>,
    ) -> Result<VolumeId> {
        if !self.access.envelope.permits(volume) {
            return Err(StoreError::Unauthorized);
        }
        self.bind(volume, ScopeHandle::Reader(Box::new(reader)), inbox_writers)
    }
}

impl<C, R, A, K> SiphonVolumeStore<C, R, A, K, SiphonEmbedded> {
    pub fn embedded(
        envelope: ReadOnlyEnvelope,
        clock: impl Fn() -> HlcTimestamp + 'static,
    ) -> Self {
        Self::new(envelope.authority(), SiphonEmbedded { envelope }, clock)
    }

    pub fn enroll_session(
        &mut self,
        session: [u8; 16],
        scope: Scope<C, R, A, K>,
        inbox_writers: Vec<DeviceId>,
    ) -> Result<VolumeId> {
        let volume = Volume::Session(session);
        if !self.access.envelope.permits(volume) {
            return Err(StoreError::Unauthorized);
        }
        self.bind(volume, ScopeHandle::Writer(Box::new(scope)), inbox_writers)
    }
}

impl<C, R, A, K, Access> SiphonVolumeStore<C, R, A, K, Access> {
    fn new(authority: HostId, access: Access, clock: impl Fn() -> HlcTimestamp + 'static) -> Self {
        Self {
            authority,
            clock: Rc::new(clock),
            access,
            volumes: BTreeMap::new(),
            admin: admin::Admin::default(),
        }
    }

    fn bind(
        &mut self,
        volume: Volume,
        scope: ScopeHandle<C, R, A, K>,
        inbox_writers: Vec<DeviceId>,
    ) -> Result<VolumeId> {
        let spec = volume.spec(self.authority);
        let archive = spec
            .archive_policies
            .iter()
            .map(|policy| {
                Ok(DbArchivePolicy {
                    prefix: policy.prefix.clone(),
                    stream_prefix_len: NonZeroUsize::new(policy.stream_prefix_len)
                        .ok_or_else(|| invalid("empty archive stream ID"))?,
                    hot_tail_keys: policy.hot_tail_keys as usize,
                    segment_keys: NonZeroUsize::new(policy.segment_keys as usize)
                        .ok_or_else(|| invalid("empty archive segment"))?,
                    segment_max_bytes: NonZeroU32::new(policy.segment_max_bytes)
                        .ok_or_else(|| invalid("empty archive byte budget"))?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let binding = Binding {
            scope,
            inbox_writers,
            archive,
            spec,
        };
        let id = binding.spec.id;
        if binding.reader().id() != ScopeId(id.0) {
            return Err(StoreError::IntegrityViolation(
                IntegrityKind::CursorVolumeMismatch,
            ));
        }
        let std::collections::btree_map::Entry::Vacant(slot) = self.volumes.entry(id) else {
            return Err(invalid("volume already enrolled"));
        };
        slot.insert(Rc::new(binding));
        Ok(id)
    }

    fn binding(&self, volume: VolumeId) -> Result<&Rc<Binding<C, R, A, K>>> {
        self.volumes.get(&volume).ok_or(StoreError::Unauthorized)
    }
}

pub struct SiphonReadView<C, R, A, K> {
    binding: Rc<Binding<C, R, A, K>>,
    view: Rc<ScopeSnapshot>,
    cursor: Cursor,
    _pin: ChunkPin,
}

fn head_cursor(scope: ScopeId, head: Option<&SignedRefHead>, hash: Option<RefHash>) -> Cursor {
    Cursor {
        volume: VolumeId(scope.0),
        epoch: head.map_or(0, |head| head.epoch),
        seq: head.map_or(0, |head| head.seq),
        key_epoch: head.map_or(0, |head| head.key_epoch),
        head_hash: hash.map_or([0; 32], |hash| hash.0),
    }
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver> SiphonReadView<C, R, A, K> {
    async fn open(binding: Rc<Binding<C, R, A, K>>) -> Result<Self> {
        let view = binding.reader().snapshot().await.map_err(db_error)?;
        let cursor = head_cursor(binding.reader().id(), view.head(), view.ref_hash());
        let pin = binding
            .reader()
            .pin_read_view(&view)
            .await
            .map_err(db_error)?;
        Ok(Self {
            binding,
            view: Rc::new(view),
            cursor,
            _pin: pin,
        })
    }

    fn reader(&self) -> &ScopeReader<C, R, A, K> {
        self.binding.reader()
    }

    fn arch_key(&self, key: &[u8]) -> Option<(&DbArchivePolicy, Vec<u8>, u64)> {
        self.binding.archive.iter().find_map(|policy| {
            let (stream, sequence) = policy.parse_key(key).ok()?;
            Some((policy, stream.to_vec(), sequence))
        })
    }

    async fn require_live(&self) -> Result<()> {
        let head = self
            .reader()
            .verified_current_head()
            .await
            .map_err(db_error)?;
        if head.as_ref().is_some_and(siphon_store::is_scope_tombstone) {
            return Err(StoreError::VolumeTombstoned);
        }
        Ok(())
    }

    async fn pending(&self, limit: usize) -> Result<Vec<InboxHeadBatch>> {
        self.require_live().await?;
        self.reader()
            .read_inbox_pending(&self.view, &self.binding.inbox_writers, limit, INBOX_LIMITS)
            .await
            .map_err(db_error)?
            .into_iter()
            .map(|batch| {
                let ack = batch.acknowledgement;
                let writer = HostId(ack.writer.0);
                let entries = batch
                    .entries
                    .into_iter()
                    .map(|row| {
                        let mut entry: InboxEntry =
                            postcard::from_bytes(&row.intent).map_err(|_| {
                                StoreError::IntegrityViolation(IntegrityKind::SignatureInvalid)
                            })?;
                        if entry.id != row.id || entry.sender != writer {
                            return Err(StoreError::IntegrityViolation(
                                IntegrityKind::SignatureInvalid,
                            ));
                        }
                        entry.blobs = row.blobs.iter().map(from_blob).collect();
                        Ok(entry)
                    })
                    .collect::<Result<_>>()?;
                Ok(InboxHeadBatch {
                    writer,
                    head_hash: ack.head_hash.0,
                    batch_digest: ack.batch_digest,
                    entries,
                })
            })
            .collect()
    }

    async fn scan_hot(
        &self,
        range: KeyRange,
        order: ScanOrder,
        cursor: Option<&[u8]>,
        limit: usize,
    ) -> Result<ScanPage> {
        let mut rows = self
            .reader()
            .scan(&self.view, range)
            .await
            .map_err(db_error)?;
        rows.retain(|(key, _)| {
            visible(key)
                && cursor.is_none_or(|mark| match order {
                    ScanOrder::Asc => key.as_ref() > mark,
                    ScanOrder::Desc => key.as_ref() < mark,
                })
        });
        if order == ScanOrder::Desc {
            rows.reverse();
        }
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next_cursor = rows.last().filter(|_| more).map(|row| row.0.clone());
        Ok(ScanPage {
            entries: rows,
            next_cursor,
            cold_gap: None,
        })
    }

    async fn scan_logical(
        &self,
        range: KeyRange,
        order: ScanOrder,
        cursor: Option<&[u8]>,
        limit: usize,
    ) -> Result<ScanPage> {
        let capacity = limit.saturating_add(1);
        let mut page = self
            .scan_hot(range.clone(), order, cursor, capacity)
            .await?;
        let mut missing = None;
        for policy in &self.binding.archive {
            for (stream, through) in self
                .reader()
                .archive_boundaries(&self.view, policy)
                .await
                .map_err(db_error)?
            {
                let stem = [policy.prefix.as_ref(), &stream, b"/"].concat();
                let Some(selected) = clip_stream(&stem, through, &range, order, cursor) else {
                    continue;
                };
                let cold = self
                    .reader()
                    .read_archive_page(
                        &self.view,
                        policy,
                        &stream,
                        selected,
                        order == ScanOrder::Desc,
                        capacity,
                    )
                    .await
                    .map_err(db_error)?;
                page.entries.extend(
                    cold.rows
                        .into_iter()
                        .map(|row| (stream_key(&stem, row.sequence), row.data)),
                );
                if let Some(blob) = cold.cold_gap {
                    let seq = cold
                        .next_sequence
                        .ok_or_else(|| invalid("cold gap has no sequence"))?;
                    let key = stream_key(&stem, seq);
                    if missing
                        .as_ref()
                        .is_none_or(|(prior, _): &(Bytes, BlobRef)| {
                            scan_order(order, &key, prior).is_lt()
                        })
                    {
                        missing = Some((key, from_blob(&blob)));
                    }
                }
            }
        }
        page.entries
            .sort_by(|left, right| scan_order(order, &left.0, &right.0));
        if let Some((key, blob)) = missing {
            let before_gap = page
                .entries
                .partition_point(|(entry, _)| scan_order(order, entry, &key).is_lt());
            if before_gap <= limit {
                page.entries.truncate(before_gap);
                page.cold_gap = Some(blob);
            }
        }
        let more = page.entries.len() > limit || page.cold_gap.is_some();
        page.entries.truncate(limit);
        page.next_cursor = page
            .entries
            .last()
            .filter(|_| more)
            .map(|row| row.0.clone());
        Ok(page)
    }

    async fn scan_stream(
        &self,
        policy: &DbArchivePolicy,
        stream: &[u8],
        range: RangeInclusive<u64>,
        order: ScanOrder,
        cursor: Option<&[u8]>,
        limit: usize,
    ) -> Result<ScanPage> {
        let (mut low, mut high) = range.into_inner();
        if let Some(cursor) = cursor {
            let (cursor_stream, sequence) = policy.parse_key(cursor).map_err(db_error)?;
            if cursor_stream != stream {
                return Err(invalid("continuation key is from a different stream"));
            }
            match order {
                ScanOrder::Asc => {
                    let Some(next) = sequence.checked_add(1) else {
                        return Ok(ScanPage {
                            entries: Vec::new(),
                            next_cursor: None,
                            cold_gap: None,
                        });
                    };
                    low = low.max(next);
                }
                ScanOrder::Desc => high = high.min(sequence - 1),
            }
        }
        let page = self
            .reader()
            .read_archive_page(
                &self.view,
                policy,
                stream,
                low..=high,
                order == ScanOrder::Desc,
                limit,
            )
            .await
            .map_err(db_error)?;
        let stem = [policy.prefix.as_ref(), stream, b"/"].concat();
        let entries: Vec<(Bytes, Bytes)> = page
            .rows
            .into_iter()
            .map(|row| (stream_key(&stem, row.sequence), row.data))
            .collect();
        let next_cursor = entries
            .last()
            .filter(|_| page.next_sequence.is_some())
            .map(|row| row.0.clone());
        Ok(ScanPage {
            entries,
            next_cursor,
            cold_gap: page.cold_gap.as_ref().map(from_blob),
        })
    }
}

impl<
    C: ChunkStore + 'static,
    R: RefStore + 'static,
    A: AuthVerifier + 'static,
    K: ScopeKeyResolver + 'static,
    Access,
> VolumeReader for SiphonVolumeStore<C, R, A, K, Access>
{
    type View = SiphonReadView<C, R, A, K>;

    fn open_view(&self, volume: VolumeId) -> LocalFuture<'_, Result<Self::View>> {
        Box::pin(async move { SiphonReadView::open(self.binding(volume)?.clone()).await })
    }

    fn advance<'a>(
        &'a self,
        volume: VolumeId,
        from: &'a Cursor,
    ) -> LocalFuture<'a, Result<AdvanceOutcome<Self::View>>> {
        Box::pin(async move {
            require_volume(volume, from)?;
            let current = self.open_view(volume).await?;
            check_progress(from, &current.cursor)?;
            if from == &current.cursor {
                return Ok(AdvanceOutcome::UpToDate);
            }
            if consecutive(current.view.head(), from) {
                Ok(AdvanceOutcome::Advanced(current))
            } else {
                Ok(AdvanceOutcome::ResyncRequired { current })
            }
        })
    }

    fn watch_prefixes(
        &self,
        volume: VolumeId,
        from: Option<Cursor>,
        prefixes: Vec<Bytes>,
    ) -> LocalFuture<'_, Result<(Self::View, WatchStream)>> {
        Box::pin(async move {
            if let Some(from) = &from {
                require_volume(volume, from)?;
            }
            let binding = self.binding(volume)?.clone();
            let reader = binding.reader();
            let source = reader
                .refs()
                .watch_refs(WatchFilter::ScopeWithBranches(reader.id()));
            let initial = self.open_view(volume).await?;
            if let Some(from) = &from {
                check_progress(from, &initial.cursor)?;
            }
            let state = WatchState {
                source,
                binding,
                pending_reset: from.is_some_and(|from| from != initial.cursor),
                previous: initial.cursor.clone(),
                previous_view: initial.view.clone(),
                pending_inbox: VecDeque::new(),
                ended: false,
                prefixes,
            };
            let events = stream::unfold(state, |mut state| async move {
                state.next().await.map(|result| (result, state))
            });
            Ok((initial, Box::pin(events) as WatchStream))
        })
    }
}

struct WatchState<C, R, A, K> {
    source: RefWatch,
    binding: Rc<Binding<C, R, A, K>>,
    previous: Cursor,
    previous_view: Rc<ScopeSnapshot>,
    pending_inbox: VecDeque<WatchEvent>,
    prefixes: Vec<Bytes>,
    pending_reset: bool,
    ended: bool,
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver> WatchState<C, R, A, K> {
    async fn next(&mut self) -> Option<Result<WatchEvent>> {
        if self.ended {
            return None;
        }
        if let Some(event) = self.pending_inbox.pop_front() {
            return Some(Ok(event));
        }
        if std::mem::take(&mut self.pending_reset) {
            return Some(Ok(WatchEvent::ResyncRequired {
                current: self.previous.clone(),
            }));
        }
        loop {
            let update = self.source.recv().await?;
            if let Some(result) = self.project(update).await.transpose() {
                return Some(result);
            }
        }
    }

    async fn project(&mut self, update: RefWatchUpdate) -> Result<Option<WatchEvent>> {
        let reader = self.binding.reader();
        if let RefWatchUpdate::Head(head) = &update
            && head.is_detached()
        {
            if self.binding.inbox_writers.contains(&head.writer) {
                reader
                    .snapshot_at(Some((**head).clone()))
                    .await
                    .map_err(db_error)?;
                return Ok(Some(WatchEvent::InboxChanged {
                    volume: self.previous.volume,
                    writer: HostId(head.writer.0),
                }));
            }
            return Ok(None);
        }
        let head = reader.verified_current_head().await.map_err(db_error)?;
        if head.as_ref().is_some_and(siphon_store::is_scope_tombstone) {
            self.ended = true;
            return Ok(Some(WatchEvent::Tombstoned {
                volume: self.previous.volume,
            }));
        }
        let current = reader.snapshot_at(head).await.map_err(db_error)?;
        let cursor = head_cursor(reader.id(), current.head(), current.ref_hash());
        if cursor == self.previous && matches!(update, RefWatchUpdate::Head(_)) {
            return Ok(None);
        }
        let previous = std::mem::replace(&mut self.previous, cursor.clone());
        let previous_view = std::mem::replace(&mut self.previous_view, Rc::new(current));
        if consecutive(self.previous_view.head(), &previous)
            && matches!(update, RefWatchUpdate::Head(_))
            && let Some(changes) = reader
                .key_changes_between(&previous_view, &self.previous_view)
                .await
                .map_err(db_error)?
        {
            let mut keys = Vec::new();
            for change in changes {
                let key = change.key();
                if let Some(writer) = siphon_db::inbox::drain_writer(key) {
                    self.pending_inbox.push_back(WatchEvent::InboxChanged {
                        volume: cursor.volume,
                        writer: HostId(writer.0),
                    });
                }
                if visible(key)
                    && (self.prefixes.is_empty()
                        || self.prefixes.iter().any(|prefix| key.starts_with(prefix)))
                {
                    keys.push(Bytes::copy_from_slice(key));
                }
            }
            return Ok(if keys.is_empty() {
                self.pending_inbox.pop_front()
            } else {
                Some(WatchEvent::Changed { cursor, keys })
            });
        }
        Ok(Some(WatchEvent::ResyncRequired { current: cursor }))
    }
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver>
    SiphonVolumeStore<C, R, A, K, DaemonWriter>
{
    /// The caller schedules archival at low priority after reading its current lease.
    pub async fn archive_stream(
        &self,
        lease: &LeaseGuard,
        prefix: &[u8],
        stream: &[u8],
    ) -> Result<Option<Cursor>> {
        let binding = self.binding(lease.volume)?;
        let scope = binding.writer()?;
        let head = scope
            .reader()
            .verified_current_head()
            .await
            .map_err(db_error)?;
        let at = at_after(head.as_ref(), (self.clock)())?;
        require_lease(head.as_ref(), scope.writer(), at, lease)?;
        let policy = binding
            .archive
            .iter()
            .find(|policy| policy.prefix == prefix)
            .ok_or_else(|| invalid("unconfigured archive prefix"))?;
        let publication = scope
            .archive_stream(policy, stream, at, Durability::FullSync)
            .await
            .map_err(db_error)?;
        Ok(publication
            .map(|published| head_cursor(scope.id(), Some(&published.head), Some(published.hash))))
    }

    pub async fn tombstone(&self, volume: VolumeId) -> Result<()> {
        let scope = self.binding(volume)?.writer()?;
        let head = scope
            .reader()
            .verified_current_head()
            .await
            .map_err(db_error)?;
        let at = at_after(head.as_ref(), (self.clock)())?;
        scope.tombstone_scope(at).await.map_err(db_error)?;
        Ok(())
    }

    async fn lease(
        &self,
        volume: VolumeId,
        previous: Option<&LeaseGuard>,
        ttl_ms: u64,
    ) -> Result<LeaseGuard> {
        let binding = self.binding(volume)?;
        let scope = binding.writer()?;
        let tx = scope.begin().await.map_err(db_error)?;
        let head = tx.snapshot().head();
        let at = at_after(head, (self.clock)())?;
        let active = head
            .and_then(|head| head.lease)
            .filter(|lease| at < lease.expires_at);
        let epoch = match (previous, active) {
            (Some(previous), Some(live))
                if lease_guard(volume, live) == *previous && live.owner == scope.writer() =>
            {
                live.epoch
            }
            (Some(_), _) => return Err(fence(head, at)),
            (None, Some(live)) if live.owner == scope.writer() => {
                return Ok(lease_guard(volume, live));
            }
            (None, Some(_)) => return Err(fence(head, at)),
            (None, None) => head
                .map_or(0, |head| head.epoch)
                .checked_add(1)
                .ok_or_else(|| invalid("lease epoch exhausted"))?,
        };
        if ttl_ms == 0 {
            return Err(invalid("lease requires a nonzero TTL"));
        }
        let physical_ms = at
            .physical_ms
            .checked_add(ttl_ms)
            .ok_or_else(|| invalid("lease deadline overflow"))?;
        let mut expires_at = DbTimestamp {
            physical_ms,
            logical: 0,
            node_id: at.node_id,
        };
        if let Some(active) = active {
            expires_at = expires_at.max(active.expires_at);
        }
        let next = Lease {
            owner: scope.writer(),
            epoch,
            expires_at,
        };
        scope
            .commit_lease(tx, at, next, Durability::FullSync)
            .await
            .map_err(db_error)?;
        Ok(lease_guard(volume, next))
    }
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver> VolumeWriter
    for SiphonVolumeStore<C, R, A, K, DaemonWriter>
{
    fn lease_time<'a>(&'a self, lease: &'a LeaseGuard) -> LocalFuture<'a, Result<HlcTimestamp>> {
        Box::pin(async move {
            let scope = self.binding(lease.volume)?.writer()?;
            let head = scope
                .reader()
                .verified_current_head()
                .await
                .map_err(db_error)?;
            let now = at_after(head.as_ref(), (self.clock)())?;
            require_lease(head.as_ref(), scope.writer(), now, lease)?;
            Ok(from_time(now))
        })
    }

    fn acquire_lease(&self, volume: VolumeId, ttl_ms: u64) -> LocalFuture<'_, Result<LeaseGuard>> {
        Box::pin(self.lease(volume, None, ttl_ms))
    }

    fn renew_lease<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        ttl_ms: u64,
    ) -> LocalFuture<'a, Result<LeaseGuard>> {
        Box::pin(self.lease(lease.volume, Some(lease), ttl_ms))
    }

    fn commit<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        expected: Option<&'a Cursor>,
        ops: Vec<WriteOp>,
    ) -> LocalFuture<'a, Result<Cursor>> {
        Box::pin(async move {
            let volume = lease.volume;
            if let Some(expected) = expected {
                require_volume(volume, expected)?;
            }
            let binding = self.binding(volume)?;
            let scope = binding.writer()?;
            let mut tx = scope.begin().await.map_err(db_error)?;
            let head = tx.snapshot().head();
            let supplied = (self.clock)();
            let mut at = at_after(head, supplied)?;
            require_lease(head, scope.writer(), at, lease)?;
            let current = head_cursor(scope.id(), head, tx.snapshot().ref_hash());
            if let Some(expected) = expected {
                check_progress(expected, &current)?;
                if expected != &current {
                    return Err(StoreError::HeadConflict {
                        current_hash: tx.snapshot().ref_hash().map(|hash| hash.0),
                        current_epoch: head.map(|head| head.epoch),
                        current_seq: head.map(|head| head.seq),
                    });
                }
            }
            for op in &ops {
                check_expectation(binding, &tx, op).await?;
                if let WriteOp::AckInboxHead {
                    writer, head_hash, ..
                } = op
                {
                    let writer = DeviceId(writer.0);
                    if !binding.inbox_writers.contains(&writer) {
                        return Err(StoreError::Unauthorized);
                    }
                    let branch = scope
                        .reader()
                        .refs()
                        .get_branch_ref(scope.id(), writer)
                        .await
                        .map_err(DbError::from)
                        .map_err(db_error)?
                        .ok_or_else(|| inbox_head_changed(writer))?;
                    if branch.hash().map_err(DbError::from).map_err(db_error)?.0 != *head_hash {
                        return Err(inbox_head_changed(writer));
                    }
                    if branch.hlc.physical_ms > supplied.physical_ms {
                        return Err(invalid("inbox head is ahead of the trusted clock"));
                    }
                    at = at
                        .observe(branch.hlc, supplied.physical_ms)
                        .map_err(DbError::from)
                        .map_err(db_error)?;
                }
            }
            require_lease(head, scope.writer(), at, lease)?;
            for op in ops {
                match op {
                    WriteOp::Put { key, value, blobs } => {
                        let blobs = attachments(volume, blobs)?;
                        if let Some(policy) = binding
                            .archive
                            .iter()
                            .find(|policy| key.starts_with(&policy.prefix))
                        {
                            let archive_key = key.clone();
                            scope
                                .append_archive_row(&mut tx, policy, key, value, blobs)
                                .await
                                .map_err(|error| match error {
                                    DbError::PreconditionFailed => StoreError::PreconditionFailed {
                                        key: archive_key,
                                        kind: PreconditionKind::ArchiveSequenceMismatch,
                                    },
                                    error => db_error(error),
                                })?;
                        } else {
                            scope
                                .put_with_blobs(&mut tx, key, value, blobs)
                                .await
                                .map_err(db_error)?;
                        }
                    }
                    WriteOp::Delete { key } => {
                        if binding
                            .archive
                            .iter()
                            .any(|policy| key.starts_with(&policy.prefix))
                        {
                            return Err(StoreError::ArchivedKeyImmutable);
                        }
                        scope
                            .delete_with_blobs(&mut tx, key)
                            .await
                            .map_err(db_error)?;
                    }
                    WriteOp::AckInboxHead {
                        writer,
                        head_hash,
                        batch_digest,
                    } => scope
                        .ack_inbox_head(
                            &mut tx,
                            AckInboxHead {
                                writer: DeviceId(writer.0),
                                head_hash: RefHash(head_hash),
                                batch_digest,
                            },
                            INBOX_LIMITS,
                            at,
                        )
                        .await
                        .map_err(|error| match error {
                            DbError::PreconditionFailed => inbox_head_changed(DeviceId(writer.0)),
                            error => db_error(error),
                        })?,
                    WriteOp::ExpectAbsent { .. } | WriteOp::ExpectHash { .. } => {}
                }
            }
            let published = scope
                .commit(tx, at, Durability::FullSync)
                .await
                .map_err(db_error)?;
            Ok(head_cursor(
                scope.id(),
                Some(&published.head),
                Some(published.hash),
            ))
        })
    }
}

async fn check_expectation<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver>(
    binding: &Binding<C, R, A, K>,
    tx: &ScopeTx,
    op: &WriteOp,
) -> Result<()> {
    let (key, hash) = match op {
        WriteOp::ExpectAbsent { key } => (key, None),
        WriteOp::ExpectHash { key, blake3 } => (key, Some(*blake3)),
        WriteOp::Put { key, .. } | WriteOp::Delete { key } => {
            return if visible(key) {
                Ok(())
            } else {
                Err(StoreError::Unauthorized)
            };
        }
        WriteOp::AckInboxHead { .. } => return Ok(()),
    };
    if !visible(key) {
        return Err(StoreError::Unauthorized);
    }
    let reader = binding.reader();
    let archive = binding.archive.iter().find_map(|policy| {
        let (stream, seq) = policy.parse_key(key).ok()?;
        Some((policy, stream, seq))
    });
    let actual = match archive {
        Some((policy, stream, seq)) => {
            let page = reader
                .read_archive_page(tx.snapshot(), policy, stream, seq..=seq, false, 1)
                .await
                .map_err(db_error)?;
            if let Some(blob) = page.cold_gap {
                return Err(StoreError::ColdSegmentUnavailable {
                    blob: from_blob(&blob),
                });
            }
            page.rows
                .first()
                .map(|row| *blake3::hash(&row.data).as_bytes())
        }
        None => reader
            .get(tx.snapshot(), key)
            .await
            .map_err(db_error)?
            .map(|value| *blake3::hash(value.as_ref()).as_bytes()),
    };
    if actual != hash {
        let kind = if hash.is_none() {
            PreconditionKind::AlreadyExists
        } else {
            PreconditionKind::HashMismatch
        };
        return Err(StoreError::PreconditionFailed {
            key: key.clone(),
            kind,
        });
    }
    Ok(())
}

fn at_after(head: Option<&SignedRefHead>, now: HlcTimestamp) -> Result<DbTimestamp> {
    let mut at = to_time(now);
    if let Some(head) = head {
        at = at
            .observe(head.hlc, now.physical_ms)
            .map_err(DbError::from)
            .map_err(db_error)?;
    }
    Ok(at)
}

fn lease_guard(volume: VolumeId, lease: Lease) -> LeaseGuard {
    LeaseGuard {
        volume,
        epoch: lease.epoch,
        holder: HostId(lease.owner.0),
        expires_hlc: from_time(lease.expires_at),
    }
}

fn inbox_head_changed(writer: DeviceId) -> StoreError {
    StoreError::PreconditionFailed {
        key: siphon_db::inbox::drain_key(writer),
        kind: PreconditionKind::InboxHeadChanged,
    }
}

fn require_lease(
    head: Option<&SignedRefHead>,
    writer: DeviceId,
    at: DbTimestamp,
    expected: &LeaseGuard,
) -> Result<()> {
    if !head.and_then(|head| head.lease).is_some_and(|actual| {
        actual.owner == writer
            && at < actual.expires_at
            && lease_guard(expected.volume, actual) == *expected
    }) {
        return Err(fence(head, at));
    }
    Ok(())
}

fn fence(head: Option<&SignedRefHead>, at: DbTimestamp) -> StoreError {
    StoreError::EpochFenced(match head {
        None => FenceState::Unobserved,
        Some(head) => match head.lease.filter(|lease| lease.expires_at > at) {
            Some(lease) => FenceState::Held {
                holder: HostId(lease.owner.0),
                epoch: lease.epoch,
                expires_hlc: from_time(lease.expires_at),
            },
            None => FenceState::NoLease {
                observed_epoch: Some(head.epoch),
            },
        },
    })
}

fn attachments(
    volume: VolumeId,
    attachments: Vec<BlobAttach>,
) -> Result<Vec<siphon_db::BlobAttach>> {
    attachments
        .into_iter()
        .map(|attachment| match attachment {
            BlobAttach::Existing(blob) => Ok(siphon_db::BlobAttach::Existing(to_blob(
                ScopeId(volume.0),
                &blob,
            ))),
            BlobAttach::Staged(staged) if staged.volume == volume => match staged.pin {
                StagingPin::Siphon(pin) => Ok(siphon_db::BlobAttach::Staged(pin)),
                StagingPin::Local(_) => Err(StoreError::Unauthorized),
            },
            BlobAttach::Staged(_) => Err(StoreError::Unauthorized),
        })
        .collect()
}

trait CanStageBlob {}
impl CanStageBlob for DaemonWriter {}
impl CanStageBlob for SiphonEmbedded {}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver, Access: CanStageBlob>
    BlobStaging for SiphonVolumeStore<C, R, A, K, Access>
{
    fn stage_blob(&self, volume: VolumeId, data: Bytes) -> LocalFuture<'_, Result<StagedBlob>> {
        Box::pin(async move {
            let scope = self.binding(volume)?.writer()?;
            let view = scope.reader().snapshot().await.map_err(db_error)?;
            let pin = scope.stage_row_blob(&view, data).await.map_err(db_error)?;
            Ok(StagedBlob {
                volume,
                reference: from_blob(pin.blob_ref()),
                pin: StagingPin::Siphon(pin),
            })
        })
    }
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver>
    SiphonVolumeStore<C, R, A, K, SiphonEmbedded>
{
    /// Retry a publication that the relay fenced at the given physical cutoff.
    pub async fn rebase_inbox(&self, volume: VolumeId, cutoff_ms: u64) -> Result<bool> {
        let writer = self.binding(volume)?.writer()?;
        let now = (self.clock)().physical_ms;
        Ok(writer
            .rebase_inbox(INBOX_LIMITS, now, cutoff_ms)
            .await
            .map_err(db_error)?
            .is_some())
    }
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver, Access: CanStageBlob>
    InboxStore for SiphonVolumeStore<C, R, A, K, Access>
{
    fn enqueue(
        &self,
        volume: VolumeId,
        mut entry: InboxEntry,
        blobs: Vec<BlobAttach>,
    ) -> LocalFuture<'_, Result<()>> {
        Box::pin(async move {
            let scope = self.binding(volume)?.writer()?;
            if entry.sender.0 != scope.writer().0 {
                return Err(StoreError::Unauthorized);
            }
            if let Some(cursor) = &entry.base_cursor {
                require_volume(volume, cursor)?;
            }
            let now = (self.clock)().physical_ms;
            if entry.expires_ms.is_some_and(|expires| expires <= now) {
                return Err(StoreError::Expired);
            }
            let blobs = attachments(volume, blobs)?;
            entry.blobs.clear();
            let intent =
                postcard::to_allocvec(&entry).map_err(|error| invalid(&error.to_string()))?;
            scope
                .enqueue_inbox(entry.id, intent.into(), blobs, INBOX_LIMITS, now)
                .await
                .map_err(db_error)?;
            Ok(())
        })
    }

    fn peek_heads<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        max_heads: usize,
    ) -> LocalFuture<'a, Result<Vec<InboxHeadBatch>>> {
        Box::pin(async move {
            let binding = self.binding(lease.volume)?.clone();
            let view = SiphonReadView::open(binding.clone()).await?;
            let at = at_after(view.view.head(), (self.clock)())?;
            require_lease(view.view.head(), binding.writer()?.writer(), at, lease)?;
            view.pending(max_heads).await
        })
    }
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver> ReadView
    for SiphonReadView<C, R, A, K>
{
    fn cursor(&self) -> &Cursor {
        &self.cursor
    }

    fn get<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Option<Bytes>>> {
        Box::pin(async move {
            self.require_live().await?;
            if !visible(key) {
                return Ok(None);
            }
            if let Some((policy, stream, seq)) = self.arch_key(key) {
                let page = self
                    .scan_stream(policy, &stream, seq..=seq, ScanOrder::Asc, None, 1)
                    .await?;
                if let Some(blob) = page.cold_gap {
                    return Err(StoreError::ColdSegmentUnavailable { blob });
                }
                return Ok(page.entries.into_iter().next().map(|(_, value)| value));
            }
            Ok(self
                .reader()
                .get(&self.view, key)
                .await
                .map_err(db_error)?
                .map(|value| Bytes::copy_from_slice(value.as_ref())))
        })
    }

    fn row_blobs<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Vec<BlobRef>>> {
        Box::pin(async move {
            self.require_live().await?;
            if !visible(key) {
                return Ok(Vec::new());
            }
            if let Some((policy, stream, sequence)) = self.arch_key(key) {
                let page = self
                    .reader()
                    .read_archive_page(&self.view, policy, &stream, sequence..=sequence, false, 1)
                    .await
                    .map_err(db_error)?;
                if let Some(blob) = page.cold_gap.as_ref() {
                    return Err(StoreError::ColdSegmentUnavailable {
                        blob: from_blob(blob),
                    });
                }
                return Ok(page
                    .rows
                    .first()
                    .map(|row| row.blobs.iter().map(from_blob).collect())
                    .unwrap_or_default());
            }
            Ok(self
                .reader()
                .row_blobs(&self.view, key)
                .await
                .map_err(db_error)?
                .iter()
                .map(from_blob)
                .collect())
        })
    }

    fn scan_prefix<'a>(
        &'a self,
        prefix: &'a [u8],
        order: ScanOrder,
        cursor: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalFuture<'a, Result<ScanPage>> {
        Box::pin(async move {
            self.require_live().await?;
            for policy in &self.binding.archive {
                if let Some((stream, SeqRange(low, high))) = archive_prefix(policy, prefix) {
                    return self
                        .scan_stream(policy, stream, low..=high, order, cursor, limit)
                        .await;
                }
            }
            let range = KeyRange::prefix(prefix);
            if limit == 0
                || self.binding.archive.iter().all(|policy| {
                    !prefix.starts_with(&policy.prefix) && !policy.prefix.starts_with(prefix)
                })
            {
                self.scan_hot(range, order, cursor, limit).await
            } else {
                self.scan_logical(range, order, cursor, limit).await
            }
        })
    }

    fn scan_range<'a>(
        &'a self,
        start: &'a [u8],
        end: &'a [u8],
        order: ScanOrder,
        cursor: Option<&'a [u8]>,
        limit: usize,
    ) -> LocalFuture<'a, Result<ScanPage>> {
        Box::pin(async move {
            self.require_live().await?;
            if let Some((policy, stream, low)) = self.arch_key(start)
                && let Ok((candidate, end_seq)) = policy.parse_key(end)
                && candidate == stream
            {
                return self
                    .scan_stream(policy, &stream, low..=end_seq - 1, order, cursor, limit)
                    .await;
            }
            let range = KeyRange {
                lower: Bound::Included(Bytes::copy_from_slice(start)),
                upper: Bound::Excluded(Bytes::copy_from_slice(end)),
            };
            if self.binding.archive.is_empty() || limit == 0 {
                self.scan_hot(range, order, cursor, limit).await
            } else {
                self.scan_logical(range, order, cursor, limit).await
            }
        })
    }

    fn get_blob<'a>(&'a self, blob: &'a BlobRef) -> LocalFuture<'a, Result<Bytes>> {
        Box::pin(async move {
            self.require_live().await?;
            let blob = to_blob(self.reader().id(), blob);
            let len =
                usize::try_from(blob.len).map_err(|_| invalid("blob exceeds address space"))?;
            self.reader()
                .read_blob_ref(&self.view, &blob, 0, len)
                .await
                .map_err(db_error)
        })
    }

    fn read_inbox_pending(&self, limit: usize) -> LocalFuture<'_, Result<Vec<InboxHeadBatch>>> {
        Box::pin(self.pending(limit))
    }
}

struct SeqRange(u64, u64);

fn stream_key(stem: &[u8], sequence: u64) -> Bytes {
    [stem, &sequence.to_be_bytes()].concat().into()
}

fn scan_order(order: ScanOrder, left: &[u8], right: &[u8]) -> Ordering {
    match order {
        ScanOrder::Asc => left.cmp(right),
        ScanOrder::Desc => right.cmp(left),
    }
}

fn clip_stream(
    stem: &[u8],
    through: u64,
    range: &KeyRange,
    order: ScanOrder,
    cursor: Option<&[u8]>,
) -> Option<RangeInclusive<u64>> {
    // The stem is fixed, so predicates over lexical keys are monotonic in the sequence.
    let above = |seq| {
        let key = stream_key(stem, seq);
        let above_lower = match &range.lower {
            Bound::Included(lower) => key >= *lower,
            Bound::Excluded(lower) => key > *lower,
            Bound::Unbounded => true,
        };
        above_lower
            && (order != ScanOrder::Asc || cursor.is_none_or(|cursor| key.as_ref() > cursor))
    };
    let below = |seq| {
        let key = stream_key(stem, seq);
        let below_upper = match &range.upper {
            Bound::Included(upper) => key <= *upper,
            Bound::Excluded(upper) => key < *upper,
            Bound::Unbounded => true,
        };
        below_upper
            && (order != ScanOrder::Desc || cursor.is_none_or(|cursor| key.as_ref() < cursor))
    };
    let mut low = 1;
    let mut high = through;
    while low < high {
        let mid = low + (high - low) / 2;
        if above(mid) {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    let start = low;
    if !above(start) || !below(start) {
        return None;
    }
    high = through;
    while low < high {
        let mid = high - (high - low) / 2;
        if below(mid) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    Some(start..=low)
}

fn archive_prefix<'a>(policy: &DbArchivePolicy, prefix: &'a [u8]) -> Option<(&'a [u8], SeqRange)> {
    let suffix = prefix.strip_prefix(policy.prefix.as_ref())?;
    let (stream, rest) = suffix.split_at_checked(policy.stream_prefix_len.get())?;
    let sequence = rest.strip_prefix(b"/")?;
    let mut low = [0; 8];
    let mut high = [u8::MAX; 8];
    low.get_mut(..sequence.len())?.copy_from_slice(sequence);
    high.get_mut(..sequence.len())?.copy_from_slice(sequence);
    Some((
        stream,
        SeqRange(u64::from_be_bytes(low), u64::from_be_bytes(high)),
    ))
}

fn consecutive(head: Option<&SignedRefHead>, previous: &Cursor) -> bool {
    head.is_some_and(|head| {
        head.epoch == previous.epoch
            && previous.seq.checked_add(1) == Some(head.seq)
            && head.key_epoch == previous.key_epoch
            && head.parents.contains(&RefHash(previous.head_hash))
    })
}

fn visible(key: &[u8]) -> bool {
    !key.starts_with(siphon_db::SYSTEM_PREFIX) && !key.starts_with(INBOX_PREFIX)
}

fn require_volume(volume: VolumeId, cursor: &Cursor) -> Result<()> {
    if cursor.volume != volume {
        return Err(StoreError::IntegrityViolation(
            IntegrityKind::CursorVolumeMismatch,
        ));
    }
    Ok(())
}

fn check_progress(previous: &Cursor, current: &Cursor) -> Result<()> {
    let before = (previous.epoch, previous.seq);
    let after = (current.epoch, current.seq);
    if previous.head_hash == [0; 32] {
        return Ok(());
    }
    if current.key_epoch < previous.key_epoch {
        return Err(StoreError::IntegrityViolation(
            IntegrityKind::KeyEpochRollback,
        ));
    }
    if after < before || (after == before && previous != current) {
        return Err(StoreError::IntegrityViolation(IntegrityKind::ForkDetected));
    }
    Ok(())
}

fn to_blob(scope: ScopeId, blob: &BlobRef) -> siphon_db::BlobRef {
    siphon_db::BlobRef {
        scope,
        link: siphon_db::BlobLink {
            cap: siphon_db::BlobCap(ChunkCap {
                id: ChunkId(blob.id),
                key: ChunkKey(blob.key),
            }),
            key_epoch: blob.key_epoch,
        },
        len: blob.size,
    }
}

fn from_blob(blob: &siphon_db::BlobRef) -> BlobRef {
    BlobRef {
        id: blob.link.cap.id().0,
        key: blob.link.cap.0.key.0,
        key_epoch: blob.link.key_epoch,
        size: blob.len,
    }
}

fn invalid(reason: &str) -> StoreError {
    StoreError::InvalidOperation {
        reason: reason.to_owned(),
    }
}

fn to_time(at: HlcTimestamp) -> DbTimestamp {
    DbTimestamp {
        physical_ms: at.physical_ms,
        logical: at.logical,
        node_id: at.node_id,
    }
}

fn from_time(at: DbTimestamp) -> HlcTimestamp {
    HlcTimestamp {
        physical_ms: at.physical_ms,
        logical: at.logical,
        node_id: at.node_id,
    }
}

fn db_error(error: DbError) -> StoreError {
    match error {
        DbError::Conflict(current) => StoreError::HeadConflict {
            current_hash: current.current_hash.map(|hash| hash.0),
            current_epoch: current.current_epoch,
            current_seq: current.current_seq,
        },
        DbError::GcPublicationFenced { cutoff_ms }
        | DbError::Store(DbStoreError::PublicationFenced { cutoff_ms }) => {
            StoreError::GcPublicationFenced { cutoff_ms }
        }
        DbError::ArchivedKeyImmutable => StoreError::ArchivedKeyImmutable,
        DbError::Store(DbStoreError::EpochFenced(fence)) => {
            StoreError::EpochFenced(match fence.as_deref() {
                None => FenceState::Unobserved,
                Some(fence) => match fence.lease {
                    Some(lease) => FenceState::Held {
                        holder: HostId(lease.owner.0),
                        epoch: lease.epoch,
                        expires_hlc: from_time(lease.expires_at),
                    },
                    None => FenceState::NoLease {
                        observed_epoch: Some(fence.current_epoch),
                    },
                },
            })
        }
        DbError::Store(DbStoreError::Unauthorized | DbStoreError::ReadOnly) => {
            StoreError::Unauthorized
        }
        DbError::Store(DbStoreError::RollbackAttack) => {
            StoreError::IntegrityViolation(IntegrityKind::ForkDetected)
        }
        DbError::Store(
            DbStoreError::IntegrityMismatch | DbStoreError::Auth(_) | DbStoreError::E2ee(_),
        ) => StoreError::IntegrityViolation(IntegrityKind::SignatureInvalid),
        DbError::Store(DbStoreError::InjectedFault) => StoreError::InjectedFault,
        DbError::Store(DbStoreError::ScopeTombstoned) => StoreError::VolumeTombstoned,
        error => invalid(&error.to_string()),
    }
}
