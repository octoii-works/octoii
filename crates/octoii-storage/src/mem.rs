use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::marker::PhantomData;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use bytes::Bytes;
use futures_util::stream;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::error::{FenceState, IntegrityKind, PreconditionKind, StoreError, UnsupportedOperation};
use crate::local::Disk;
use crate::volume::*;

const CURSOR_HISTORY: usize = 256;
const WATCH_QUEUE: usize = 128;
const INBOX_LIMIT: usize = 128;
const INBOX_BYTE_LIMIT: usize = 4 * 1024 * 1024;
const INBOX_PREFIX: &[u8] = b"_inbox/";

type Result<T> = std::result::Result<T, StoreError>;
pub(crate) type Clock = Arc<dyn Fn() -> HlcTimestamp + Send + Sync>;

/// A deterministic backend for local tests and multi-principal simulations.
pub type MemVolumeStore = Store<Memory>;

#[doc(hidden)]
pub enum Memory {}

/// Shared storage transactions for the memory and local-file backends.
pub struct Store<K> {
    engine: Arc<Mutex<Engine>>,
    host: HostId,
    clock: Clock,
    kind: PhantomData<K>,
}

impl<K> Clone for Store<K> {
    fn clone(&self) -> Self {
        Self {
            engine: Arc::clone(&self.engine),
            host: self.host,
            clock: Arc::clone(&self.clock),
            kind: PhantomData,
        }
    }
}

impl MemVolumeStore {
    pub fn new(host: HostId, clock: impl Fn() -> HlcTimestamp + Send + Sync + 'static) -> Self {
        Self::from_image(host, Arc::new(clock), Image::default(), None)
    }

    /// Shares the simulated volumes with a different authorized host.
    pub fn for_host(
        &self,
        host: HostId,
        clock: impl Fn() -> HlcTimestamp + Send + Sync + 'static,
    ) -> Self {
        Self {
            host,
            clock: Arc::new(clock),
            ..self.clone()
        }
    }

    /// The next publication fails after validation and before any visibility change.
    pub fn fail_next_publication(&self) -> Result<()> {
        self.lock()?.fail_next = true;
        Ok(())
    }
}

impl<K> Store<K> {
    pub(crate) fn from_image(host: HostId, clock: Clock, image: Image, disk: Option<Disk>) -> Self {
        let open = image
            .volumes
            .iter()
            .map(|(&id, volume)| (id, Arc::new(AtomicBool::new(volume.tombstoned))))
            .collect();
        Self {
            engine: Arc::new(Mutex::new(Engine {
                image,
                disk,
                open,
                watch: BTreeMap::new(),
                snapshots: Vec::new(),
                staged: BTreeMap::new(),
                fail_next: false,
                uncertain: false,
            })),
            host,
            clock,
            kind: PhantomData,
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Engine>> {
        let engine = self
            .engine
            .lock()
            .map_err(|_| persistence("lock", "volume state lock poisoned"))?;
        if engine.uncertain {
            return Err(persistence(
                "open",
                "publication is uncertain; reopen the local store",
            ));
        }
        Ok(engine)
    }

    fn with_volume<T>(
        &self,
        id: VolumeId,
        action: impl FnOnce(&Engine, &mut Volume, HlcTimestamp) -> Result<(T, Vec<WatchEvent>)>,
    ) -> Result<T> {
        let now = (self.clock)();
        let mut engine = self.lock()?;
        let mut image = engine.image.clone();
        let volume = image
            .volumes
            .get_mut(&id)
            .ok_or(StoreError::UnknownVolume { volume: id })?;
        let volume = Arc::make_mut(volume);
        volume.check_live()?;
        let now = now.max(volume.clock_floor);
        let (result, events) = action(&engine, volume, now)?;
        volume.clock_floor = now;
        engine.publish(image)?;
        for event in events {
            engine.notify(id, event);
        }
        Ok(result)
    }

    fn current_view(&self, engine: &mut Engine, id: VolumeId) -> Result<StoreReadView> {
        let snapshot = Arc::clone(engine.volume(id)?);
        engine.snapshots.retain(|(_, hold)| hold.strong_count() > 0);
        if !engine
            .snapshots
            .iter()
            .any(|(_, hold)| hold.ptr_eq(&Arc::downgrade(&snapshot)))
        {
            engine.snapshots.push((id, Arc::downgrade(&snapshot)));
        }
        Ok(StoreReadView {
            snapshot,
            revoked: Arc::clone(
                engine
                    .open
                    .get(&id)
                    .ok_or(StoreError::UnknownVolume { volume: id })?,
            ),
        })
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Image {
    volumes: BTreeMap<VolumeId, Arc<Volume>>,
}

struct Engine {
    image: Image,
    disk: Option<Disk>,
    open: BTreeMap<VolumeId, Arc<AtomicBool>>,
    watch: BTreeMap<VolumeId, broadcast::Sender<WatchEvent>>,
    snapshots: Vec<(VolumeId, Weak<Volume>)>,
    staged: BTreeMap<(VolumeId, BlobRef), Stage>,
    fail_next: bool,
    uncertain: bool,
}

struct Stage {
    bytes: Bytes,
    pin: Weak<()>,
}

impl Engine {
    fn volume(&self, id: VolumeId) -> Result<&Arc<Volume>> {
        let volume = self
            .image
            .volumes
            .get(&id)
            .ok_or(StoreError::UnknownVolume { volume: id })?;
        volume.check_live()?;
        Ok(volume)
    }

    fn publish(&mut self, image: Image) -> Result<()> {
        if std::mem::take(&mut self.fail_next) {
            return Err(StoreError::InjectedFault);
        }
        if let Some(disk) = &self.disk
            && let Err(failure) = disk.save(&image)
        {
            self.uncertain = failure.uncertain;
            return Err(failure.error);
        }
        self.image = image;
        Ok(())
    }

    fn notify(&self, id: VolumeId, event: WatchEvent) {
        if let Some(sender) = self.watch.get(&id) {
            let _ = sender.send(event);
        }
    }

    fn staged_data(&self, staged: &StagedBlob, volume: VolumeId) -> Result<Bytes> {
        let StagingPin::Local(pin) = &staged.pin else {
            return Err(StoreError::Unauthorized);
        };
        if staged.volume != volume {
            return Err(StoreError::Unauthorized);
        }
        self.staged
            .get(&(volume, staged.reference.clone()))
            .filter(|record| record.pin.ptr_eq(&Arc::downgrade(pin)))
            .map(|record| record.bytes.clone())
            .ok_or(StoreError::Unauthorized)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Volume {
    spec: VolumeSpec,
    cursor: Cursor,
    history: VecDeque<Cursor>,
    clock_floor: HlcTimestamp,
    lease: Option<LeaseGuard>,
    tombstoned: bool,
    rows: BTreeMap<Bytes, Row>,
    archives: BTreeMap<Bytes, Vec<ArchiveSegment>>,
    tails: BTreeMap<Bytes, u64>,
    blobs: BTreeMap<BlobRef, Bytes>,
    inbox: BTreeMap<HostId, InboxHeadBatch>,
    seen: BTreeMap<(HostId, [u8; 16]), [u8; 32]>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Row {
    value: Bytes,
    blobs: Vec<BlobRef>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ArchiveSegment {
    start: u64,
    end: u64,
    rows: BTreeMap<Bytes, Row>,
}

impl Volume {
    fn new(spec: VolumeSpec) -> Result<Self> {
        validate_policies(&spec.archive_policies)?;
        let cursor = Cursor {
            volume: spec.id,
            epoch: 0,
            seq: 0,
            key_epoch: 0,
            head_hash: blake3::hash(&encode(&spec)?).into(),
        };
        Ok(Self {
            spec,
            cursor,
            history: VecDeque::new(),
            clock_floor: HlcTimestamp::default(),
            lease: None,
            tombstoned: false,
            rows: BTreeMap::new(),
            archives: BTreeMap::new(),
            tails: BTreeMap::new(),
            blobs: BTreeMap::new(),
            inbox: BTreeMap::new(),
            seen: BTreeMap::new(),
        })
    }

    fn check_live(&self) -> Result<()> {
        if self.tombstoned {
            Err(StoreError::VolumeTombstoned)
        } else {
            Ok(())
        }
    }

    fn row(&self, key: &[u8]) -> Option<&Row> {
        self.rows.get(key).or_else(|| self.archived(key))
    }

    fn archived(&self, key: &[u8]) -> Option<&Row> {
        let (_, stream, seq) = archive_position(&self.spec.archive_policies, key)
            .ok()
            .flatten()?;
        let segments = self.archives.get(stream)?;
        let pos = segments.partition_point(|segment| segment.end < seq);
        segments
            .get(pos)
            .filter(|segment| segment.start <= seq)?
            .rows
            .get(key)
    }

    fn validate_key(&self, key: &[u8]) -> Result<()> {
        if key.starts_with(INBOX_PREFIX) {
            return Err(StoreError::Unauthorized);
        }
        archive_position(&self.spec.archive_policies, key)?;
        Ok(())
    }

    fn live_lease(&self, now: HlcTimestamp) -> Option<&LeaseGuard> {
        self.lease.as_ref().filter(|lease| now < lease.expires_hlc)
    }

    fn fence(&self, now: HlcTimestamp) -> StoreError {
        StoreError::EpochFenced(match self.live_lease(now) {
            Some(lease) => FenceState::Held {
                holder: lease.holder,
                epoch: lease.epoch,
                expires_hlc: lease.expires_hlc,
            },
            None if self.lease.is_some() => FenceState::NoLease {
                observed_epoch: self.lease.as_ref().map(|lease| lease.epoch),
            },
            None => FenceState::Unobserved,
        })
    }

    fn require_lease(&self, lease: &LeaseGuard, host: HostId, now: HlcTimestamp) -> Result<()> {
        if lease.holder != host || self.live_lease(now) != Some(lease) {
            return Err(self.fence(now));
        }
        Ok(())
    }

    fn validate_cursor(&self, cursor: &Cursor) -> Result<()> {
        if cursor.volume != self.cursor.volume {
            return Err(StoreError::IntegrityViolation(
                IntegrityKind::CursorVolumeMismatch,
            ));
        }
        if cursor.key_epoch > self.cursor.key_epoch {
            return Err(StoreError::IntegrityViolation(
                IntegrityKind::KeyEpochRollback,
            ));
        }
        let observed = std::iter::once(&self.cursor)
            .chain(&self.history)
            .find(|candidate| (candidate.epoch, candidate.seq) == (cursor.epoch, cursor.seq));
        if observed.is_some_and(|candidate| candidate != cursor) {
            return Err(StoreError::IntegrityViolation(IntegrityKind::ForkDetected));
        }
        Ok(())
    }

    fn check_preconditions(&self, expected: Option<&Cursor>, ops: &[WriteOp]) -> Result<()> {
        if let Some(expected) = expected {
            self.validate_cursor(expected)?;
        }
        for op in ops {
            match op {
                WriteOp::ExpectAbsent { key } if self.row(key).is_some() => {
                    return Err(StoreError::PreconditionFailed {
                        key: key.clone(),
                        kind: PreconditionKind::AlreadyExists,
                    });
                }
                WriteOp::ExpectHash { key, blake3: hash }
                    if self
                        .row(key)
                        .map(|row| *blake3::hash(&row.value).as_bytes())
                        .as_ref()
                        != Some(hash) =>
                {
                    return Err(StoreError::PreconditionFailed {
                        key: key.clone(),
                        kind: PreconditionKind::HashMismatch,
                    });
                }
                _ => (),
            }
        }
        if expected.is_some_and(|expected| expected != &self.cursor) {
            return Err(self.head_conflict());
        }
        Ok(())
    }

    fn head_conflict(&self) -> StoreError {
        StoreError::HeadConflict {
            current_hash: Some(self.cursor.head_hash),
            current_epoch: Some(self.cursor.epoch),
            current_seq: Some(self.cursor.seq),
        }
    }

    fn publish_head(&mut self, keys: Vec<Bytes>) -> Result<(Cursor, Vec<WatchEvent>)> {
        let prev = self.cursor.clone();
        let seq = prev
            .seq
            .checked_add(1)
            .ok_or_else(|| invalid("volume sequence exhausted"))?;
        let epoch = self.lease.as_ref().map_or(prev.epoch, |lease| lease.epoch);
        let material = encode(&(
            &prev,
            epoch,
            seq,
            &self.lease,
            &self.rows,
            &self.archives,
            &self.seen,
        ))?;
        self.cursor = Cursor {
            epoch,
            seq,
            head_hash: blake3::hash(&material).into(),
            ..prev
        };
        self.history.push_back(prev);
        if self.history.len() > CURSOR_HISTORY {
            self.history.pop_front();
        }
        let cursor = self.cursor.clone();
        Ok((cursor.clone(), vec![WatchEvent::Changed { cursor, keys }]))
    }

    fn install_lease(
        &mut self,
        host: HostId,
        now: HlcTimestamp,
        epoch: u64,
        ttl_ms: u64,
    ) -> Result<(LeaseGuard, Vec<WatchEvent>)> {
        if ttl_ms == 0 {
            return Err(invalid("write lease TTL must be nonzero"));
        }
        let physical_ms = now
            .physical_ms
            .checked_add(ttl_ms)
            .ok_or_else(|| invalid("write lease expiration overflow"))?;
        let lease = LeaseGuard {
            volume: self.spec.id,
            epoch,
            holder: host,
            expires_hlc: HlcTimestamp { physical_ms, ..now },
        };
        self.lease = Some(lease.clone());
        let (_, events) = self.publish_head(Vec::new())?;
        Ok((lease, events))
    }

    fn roots(&self, roots: &mut BTreeSet<BlobRef>) {
        roots.extend(self.rows.values().flat_map(|row| row.blobs.iter().cloned()));
        for segment in self.archives.values().flatten() {
            roots.extend(
                segment
                    .rows
                    .values()
                    .flat_map(|row| row.blobs.iter().cloned()),
            );
        }
        for entry in self.inbox.values().flat_map(|head| &head.entries) {
            roots.extend(entry.blobs.iter().cloned());
        }
    }
}

fn validate_policies(policies: &[ArchivePolicy]) -> Result<()> {
    for (i, policy) in policies.iter().enumerate() {
        if policy.prefix.is_empty()
            || policy.prefix.starts_with(INBOX_PREFIX)
            || policy.stream_prefix_len == 0
            || policy.segment_keys == 0
            || policy.segment_max_bytes == 0
            || policies[..i].iter().any(|previous| {
                previous.prefix.starts_with(&policy.prefix)
                    || policy.prefix.starts_with(&previous.prefix)
            })
        {
            return Err(invalid("invalid or overlapping archive policy"));
        }
    }
    Ok(())
}

fn archive_position<'a, 'key>(
    policies: &'a [ArchivePolicy],
    key: &'key [u8],
) -> Result<Option<(&'a ArchivePolicy, &'key [u8], u64)>> {
    let Some(policy) = policies
        .iter()
        .find(|policy| key.starts_with(&policy.prefix))
    else {
        return Ok(None);
    };
    let read_position = || {
        let stream_end = policy.prefix.len().checked_add(policy.stream_prefix_len)?;
        let (stream, suffix) = key.split_at_checked(stream_end)?;
        let seq = u64::from_be_bytes(suffix.strip_prefix(b"/")?.try_into().ok()?);
        Some((policy, stream, seq))
    };
    read_position()
        .map(Some)
        .ok_or_else(|| invalid("invalid fixed-width archive key"))
}

pub(crate) fn persistence(operation: &str, detail: impl ToString) -> StoreError {
    StoreError::Persistence {
        operation: operation.into(),
        detail: detail.to_string(),
    }
}

fn invalid(reason: &str) -> StoreError {
    StoreError::InvalidOperation {
        reason: reason.into(),
    }
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    postcard::to_stdvec(value).map_err(|error| persistence("serialize", error))
}

impl Volume {
    fn apply_ops(
        &mut self,
        engine: &Engine,
        ops: Vec<WriteOp>,
    ) -> Result<(Cursor, Vec<WatchEvent>)> {
        let mut changed = BTreeSet::new();
        let mut touched_streams = BTreeSet::new();
        let mut detached = BTreeSet::new();
        for op in ops {
            match op {
                WriteOp::Put { key, value, blobs } => {
                    self.put(engine, key.clone(), value, blobs, &mut touched_streams)?;
                    changed.insert(key);
                }
                WriteOp::Delete { key } => {
                    self.validate_key(&key)?;
                    if self.archived(&key).is_some() {
                        return Err(StoreError::ArchivedKeyImmutable);
                    }
                    if archive_position(&self.spec.archive_policies, &key)?.is_some() {
                        return Err(invalid("an append-only row cannot be deleted"));
                    }
                    if self.rows.remove(&key).is_some() {
                        changed.insert(key);
                    }
                }
                WriteOp::AckInboxHead {
                    writer,
                    head_hash,
                    batch_digest,
                } => {
                    self.acknowledge(writer, head_hash, batch_digest)?;
                    detached.insert(writer);
                }
                WriteOp::ExpectAbsent { .. } | WriteOp::ExpectHash { .. } => (),
            }
        }
        for stream in touched_streams {
            self.seal_stream(&stream)?;
        }
        if changed.is_empty() && detached.is_empty() {
            return Ok((self.cursor.clone(), Vec::new()));
        }
        let (cursor, mut events) = self.publish_head(changed.into_iter().collect())?;
        events.extend(detached.into_iter().map(|writer| WatchEvent::InboxChanged {
            volume: self.spec.id,
            writer,
        }));
        Ok((cursor, events))
    }

    fn attach_edges(&mut self, engine: &Engine, blobs: Vec<BlobAttach>) -> Result<Vec<BlobRef>> {
        let mut refs = BTreeSet::new();
        for attach in blobs {
            let reference = match attach {
                BlobAttach::Existing(reference) => {
                    if !self.blobs.contains_key(&reference) {
                        return Err(StoreError::Unauthorized);
                    }
                    reference
                }
                BlobAttach::Staged(staged) => {
                    let bytes = engine.staged_data(&staged, self.spec.id)?;
                    self.blobs.entry(staged.reference.clone()).or_insert(bytes);
                    staged.reference.clone()
                }
            };
            refs.insert(reference);
        }
        Ok(refs.into_iter().collect())
    }

    fn put(
        &mut self,
        engine: &Engine,
        key: Bytes,
        value: Bytes,
        blobs: Vec<BlobAttach>,
        streams: &mut BTreeSet<Bytes>,
    ) -> Result<()> {
        self.validate_key(&key)?;
        let blobs = self.attach_edges(engine, blobs)?;
        let row = Row { value, blobs };
        if let Some((policy, stream, seq)) = archive_position(&self.spec.archive_policies, &key)? {
            if self.archived(&key).is_some() {
                return Err(StoreError::ArchivedKeyImmutable);
            }
            if self
                .tails
                .get(stream)
                .is_some_and(|previous| previous.checked_add(1) != Some(seq))
            {
                return Err(invalid(
                    "append-only sequence is not the next row of its stream",
                ));
            }
            // Measure one complete encoded segment before admitting its first possible row.
            let one = ArchiveSegment {
                start: seq,
                end: seq,
                rows: BTreeMap::from([(key.clone(), row.clone())]),
            };
            if encode(&one)?.len() > policy.segment_max_bytes as usize {
                return Err(invalid("archive row exceeds the segment byte budget"));
            }
            let stream = Bytes::copy_from_slice(stream);
            self.tails.insert(stream.clone(), seq);
            streams.insert(stream);
        }
        self.rows.insert(key, row);
        Ok(())
    }

    fn seal_stream(&mut self, stream: &Bytes) -> Result<()> {
        let policy = self
            .spec
            .archive_policies
            .iter()
            .find(|policy| stream.starts_with(&policy.prefix))
            .ok_or_else(|| invalid("archive stream has no policy"))?;
        let mut prefix = stream.to_vec();
        prefix.push(b'/');
        let keys: Vec<_> = self
            .rows
            .range::<[u8], _>((Bound::Included(prefix.as_slice()), Bound::Unbounded))
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(key, _)| key.clone())
            .collect();
        let eligible = keys.len().saturating_sub(policy.hot_tail_keys as usize);
        if eligible == 0 {
            return Ok(());
        }
        let mut keys = keys[..eligible].iter().peekable();
        while let Some(first) = keys.next() {
            let start = sequence(first)?;
            let mut segment = ArchiveSegment {
                start,
                end: start,
                rows: BTreeMap::from([(
                    first.clone(),
                    self.rows
                        .get(first)
                        .ok_or_else(|| invalid("missing archive row"))?
                        .clone(),
                )]),
            };
            while segment.rows.len() < policy.segment_keys as usize {
                let Some(next) = keys.peek() else {
                    break;
                };
                let seq = sequence(next)?;
                let previous = segment.end;
                if segment.end.checked_add(1) != Some(seq) {
                    return Err(invalid("archive stream contains a sequence gap"));
                }
                let row = self
                    .rows
                    .get(*next)
                    .ok_or_else(|| invalid("missing archive row"))?;
                segment.rows.insert((*next).clone(), row.clone());
                segment.end = seq;
                if encode(&segment)?.len() > policy.segment_max_bytes as usize {
                    segment.rows.remove(*next);
                    segment.end = previous;
                    break;
                }
                keys.next();
            }
            for key in segment.rows.keys() {
                self.rows.remove(key);
            }
            self.archives
                .entry(stream.clone())
                .or_default()
                .push(segment);
        }
        Ok(())
    }

    fn acknowledge(
        &mut self,
        writer: HostId,
        head_hash: [u8; 32],
        batch_digest: [u8; 32],
    ) -> Result<()> {
        let head = self.inbox.get(&writer).ok_or(StoreError::HeadConflict {
            current_hash: None,
            current_epoch: None,
            current_seq: None,
        })?;
        if head.head_hash != head_hash {
            return Err(StoreError::HeadConflict {
                current_hash: Some(head.head_hash),
                current_epoch: None,
                current_seq: None,
            });
        }
        if head.batch_digest != batch_digest {
            return Err(StoreError::IntegrityViolation(
                IntegrityKind::SignatureInvalid,
            ));
        }
        let head = self.inbox.remove(&writer).expect("verified detached head");
        for entry in head.entries {
            let fingerprint = *blake3::hash(&encode(&entry)?).as_bytes();
            self.seen.insert((writer, entry.id), fingerprint);
        }
        Ok(())
    }

    fn enqueue_entry(
        &mut self,
        engine: &Engine,
        host: HostId,
        entry: InboxEntry,
        blobs: Vec<BlobAttach>,
    ) -> Result<((), Vec<WatchEvent>)> {
        if entry.sender != host {
            return Err(StoreError::Unauthorized);
        }
        if let Some(cursor) = &entry.base_cursor {
            self.validate_cursor(cursor)?;
        }
        let mut declared = entry.blobs.clone();
        declared.sort_unstable();
        declared.dedup();
        if declared != self.attach_edges(engine, blobs)? {
            return Err(invalid(
                "inbox blob declarations do not match attached edges",
            ));
        }
        let fingerprint = *blake3::hash(&encode(&entry)?).as_bytes();
        if let Some(existing) = self.seen.get(&(host, entry.id)) {
            return duplicate_inbox(*existing, fingerprint);
        }
        let mut entries = self
            .inbox
            .get(&host)
            .map_or_else(Vec::new, |batch| batch.entries.clone());
        if let Some(existing) = entries.iter().find(|candidate| candidate.id == entry.id) {
            return duplicate_inbox(blake3::hash(&encode(existing)?).into(), fingerprint);
        }
        if entries.len() == INBOX_LIMIT {
            return Err(invalid("inbox branch entry limit exceeded"));
        }
        entries.push(entry);
        let wire = encode(&entries)?;
        if wire.len() > INBOX_BYTE_LIMIT {
            return Err(invalid("inbox branch byte limit exceeded"));
        }
        let batch_digest = blake3::hash(&wire).into();
        let parent = self.inbox.get(&host).map(|head| head.head_hash);
        let head_hash = blake3::hash(&encode(&(self.spec.id, host, parent, batch_digest))?).into();
        self.inbox.insert(
            host,
            InboxHeadBatch {
                writer: host,
                head_hash,
                batch_digest,
                entries,
            },
        );
        Ok((
            (),
            vec![WatchEvent::InboxChanged {
                volume: self.spec.id,
                writer: host,
            }],
        ))
    }
}

fn duplicate_inbox(old: [u8; 32], new: [u8; 32]) -> Result<((), Vec<WatchEvent>)> {
    if old == new {
        Ok(((), Vec::new()))
    } else {
        Err(StoreError::IntegrityViolation(IntegrityKind::ForkDetected))
    }
}

fn sequence(key: &[u8]) -> Result<u64> {
    key.last_chunk::<8>()
        .copied()
        .map(u64::from_be_bytes)
        .ok_or_else(|| invalid("invalid archive sequence"))
}

impl<K> VolumeReader for Store<K> {
    type View = StoreReadView;

    fn open_view(&self, volume: VolumeId) -> LocalFuture<'_, Result<Self::View>> {
        Box::pin(async move { self.current_view(&mut *self.lock()?, volume) })
    }

    fn advance<'a>(
        &'a self,
        volume: VolumeId,
        from: &'a Cursor,
    ) -> LocalFuture<'a, Result<AdvanceOutcome<Self::View>>> {
        Box::pin(async move {
            let mut engine = self.lock()?;
            let state = engine.volume(volume)?;
            state.validate_cursor(from)?;
            if from == &state.cursor {
                return Ok(AdvanceOutcome::UpToDate);
            }
            let continuous = state.history.contains(from);
            let current = self.current_view(&mut engine, volume)?;
            Ok(if continuous {
                AdvanceOutcome::Advanced(current)
            } else {
                AdvanceOutcome::ResyncRequired { current }
            })
        })
    }

    fn watch_prefixes(
        &self,
        volume: VolumeId,
        from: Option<Cursor>,
        prefixes: Vec<Bytes>,
    ) -> LocalFuture<'_, Result<(Self::View, WatchStream)>> {
        Box::pin(async move {
            let mut engine = self.lock()?;
            let view = self.current_view(&mut engine, volume)?;
            if let Some(ref from) = from {
                view.snapshot.validate_cursor(from)?;
            }
            let initial =
                from.filter(|from| from != view.cursor())
                    .map(|_| WatchEvent::ResyncRequired {
                        current: view.cursor().clone(),
                    });
            let receiver = engine
                .watch
                .entry(volume)
                .or_insert_with(|| broadcast::channel(WATCH_QUEUE).0)
                .subscribe();
            let watch = Watch {
                engine: Arc::downgrade(&self.engine),
                receiver,
                volume,
                prefixes,
                initial,
                ended: false,
            };
            Ok((
                view,
                Box::pin(stream::unfold(watch, Watch::next)) as WatchStream,
            ))
        })
    }
}

struct Watch {
    engine: Weak<Mutex<Engine>>,
    receiver: broadcast::Receiver<WatchEvent>,
    volume: VolumeId,
    prefixes: Vec<Bytes>,
    initial: Option<WatchEvent>,
    ended: bool,
}

impl Watch {
    async fn next(mut self) -> Option<(Result<WatchEvent>, Self)> {
        if self.ended {
            return None;
        }
        if let Some(initial) = self.initial.take() {
            return Some((Ok(initial), self));
        }
        let event = match self.receiver.recv().await {
            Ok(WatchEvent::Changed { cursor, mut keys }) => {
                if !self.prefixes.is_empty() {
                    keys.retain(|key| self.prefixes.iter().any(|prefix| key.starts_with(prefix)));
                }
                Ok(WatchEvent::Changed { cursor, keys })
            }
            Ok(event) => Ok(event),
            Err(broadcast::error::RecvError::Closed) => return None,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                let engine = self.engine.upgrade()?;
                let engine = engine.lock().ok()?;
                let current = engine.image.volumes.get(&self.volume)?;
                if current.tombstoned {
                    Ok(WatchEvent::Tombstoned {
                        volume: self.volume,
                    })
                } else {
                    self.receiver = engine.watch.get(&self.volume)?.subscribe();
                    Ok(WatchEvent::ResyncRequired {
                        current: current.cursor.clone(),
                    })
                }
            }
        };
        self.ended = matches!(event, Ok(WatchEvent::Tombstoned { .. }));
        Some((event, self))
    }
}

pub struct StoreReadView {
    snapshot: Arc<Volume>,
    revoked: Arc<AtomicBool>,
}

impl StoreReadView {
    fn require_read(&self) -> Result<()> {
        if self.revoked.load(Ordering::Acquire) {
            Err(StoreError::VolumeTombstoned)
        } else {
            Ok(())
        }
    }

    fn scan(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        order: ScanOrder,
        cursor: Option<&[u8]>,
        limit: usize,
        stream: Option<&[u8]>,
    ) -> Result<ScanPage> {
        self.require_read()?;
        let mut selected = BTreeMap::new();
        if limit != 0
            && let Some(bounds) = scan_bounds(start, end, order, cursor)
        {
            let capacity = limit.saturating_add(1);
            collect_rows(&self.snapshot.rows, bounds, order, capacity, &mut selected);
            if let Some(stream) = stream {
                // In one append-only stream, all archived keys precede the hot keys.
                if !(order == ScanOrder::Desc && selected.len() == capacity)
                    && let Some(segments) = self.snapshot.archives.get(stream)
                {
                    for segment in segments {
                        collect_rows(&segment.rows, bounds, order, capacity, &mut selected);
                    }
                }
            } else {
                for segment in self.snapshot.archives.values().flatten() {
                    collect_rows(&segment.rows, bounds, order, capacity, &mut selected);
                }
            }
        }
        let more = selected.len() > limit;
        let entries: Vec<_> = match order {
            ScanOrder::Desc => selected.into_iter().rev().take(limit).collect(),
            ScanOrder::Asc => selected.into_iter().take(limit).collect(),
        };
        let next_cursor = entries
            .last()
            .filter(|_| more)
            .map(|(key, _)| (*key).clone());
        let entries = entries
            .into_iter()
            .map(|(key, row)| (key.clone(), row.value.clone()))
            .collect();
        Ok(ScanPage {
            entries,
            next_cursor,
            cold_gap: None,
        })
    }
}

type ScanBounds<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);

fn scan_bounds<'a>(
    start: &'a [u8],
    end: Option<&'a [u8]>,
    order: ScanOrder,
    cursor: Option<&'a [u8]>,
) -> Option<ScanBounds<'a>> {
    if end.is_some_and(|end| end <= start) {
        return None;
    }
    let upper = end.map_or(Bound::Unbounded, Bound::Excluded);
    let lower = Bound::Included(start);
    match (order, cursor) {
        (ScanOrder::Asc, Some(cursor)) if end.is_some_and(|end| cursor >= end) => None,
        (ScanOrder::Asc, Some(cursor)) if cursor >= start => Some((Bound::Excluded(cursor), upper)),
        (ScanOrder::Desc, Some(cursor)) if cursor <= start => None,
        (ScanOrder::Desc, Some(cursor)) if end.is_none_or(|end| cursor < end) => {
            Some((lower, Bound::Excluded(cursor)))
        }
        _ => Some((lower, upper)),
    }
}

fn collect_rows<'a>(
    rows: &'a BTreeMap<Bytes, Row>,
    bounds: ScanBounds<'_>,
    order: ScanOrder,
    capacity: usize,
    selected: &mut BTreeMap<&'a Bytes, &'a Row>,
) {
    let rows = rows.range::<[u8], _>(bounds);
    match order {
        ScanOrder::Desc => {
            selected.extend(rows.rev().take(capacity));
            while selected.len() > capacity {
                selected.pop_first();
            }
        }
        ScanOrder::Asc => {
            selected.extend(rows.take(capacity));
            while selected.len() > capacity {
                selected.pop_last();
            }
        }
    }
}

fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let stop = prefix.iter().rposition(|byte| *byte != u8::MAX)?;
    let mut upper = prefix[..=stop].to_vec();
    upper[stop] += 1;
    Some(upper)
}

impl ReadView for StoreReadView {
    fn cursor(&self) -> &Cursor {
        &self.snapshot.cursor
    }

    fn get<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Option<Bytes>>> {
        Box::pin(async move {
            self.require_read()?;
            Ok(self.snapshot.row(key).map(|row| row.value.clone()))
        })
    }

    fn row_blobs<'a>(&'a self, key: &'a [u8]) -> LocalFuture<'a, Result<Vec<BlobRef>>> {
        Box::pin(async move {
            self.require_read()?;
            Ok(self
                .snapshot
                .row(key)
                .map(|row| row.blobs.clone())
                .unwrap_or_default())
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
            let end = prefix_end(prefix);
            let stream = self
                .snapshot
                .spec
                .archive_policies
                .iter()
                .find_map(|policy| {
                    let suffix = prefix.strip_prefix(policy.prefix.as_ref())?;
                    let (_, separator) = suffix.split_at_checked(policy.stream_prefix_len)?;
                    (separator == b"/").then(|| &prefix[..prefix.len() - 1])
                });
            self.scan(prefix, end.as_deref(), order, cursor, limit, stream)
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
        Box::pin(async move { self.scan(start, Some(end), order, cursor, limit, None) })
    }

    fn get_blob<'a>(&'a self, blob: &'a BlobRef) -> LocalFuture<'a, Result<Bytes>> {
        Box::pin(async move {
            self.require_read()?;
            self.snapshot
                .blobs
                .get(blob)
                .cloned()
                .ok_or(StoreError::Unauthorized)
        })
    }

    fn read_inbox_pending(&self, limit: usize) -> LocalFuture<'_, Result<Vec<InboxHeadBatch>>> {
        Box::pin(async move {
            self.require_read()?;
            Ok(self.snapshot.inbox.values().take(limit).cloned().collect())
        })
    }
}

impl<K> VolumeWriter for Store<K> {
    fn lease_time<'a>(&'a self, lease: &'a LeaseGuard) -> LocalFuture<'a, Result<HlcTimestamp>> {
        Box::pin(async move {
            let clock = (self.clock)();
            let engine = self.lock()?;
            let volume = engine.volume(lease.volume)?;
            let now = clock.max(volume.clock_floor);
            volume.require_lease(lease, self.host, now)?;
            Ok(now)
        })
    }

    fn acquire_lease(&self, volume: VolumeId, ttl_ms: u64) -> LocalFuture<'_, Result<LeaseGuard>> {
        Box::pin(async move {
            self.with_volume(volume, |_, volume, now| {
                if volume
                    .live_lease(now)
                    .is_some_and(|lease| lease.holder != self.host)
                {
                    return Err(volume.fence(now));
                }
                let epoch = volume
                    .lease
                    .as_ref()
                    .map_or(0, |lease| lease.epoch)
                    .checked_add(1)
                    .ok_or_else(|| invalid("lease epoch exhausted"))?;
                volume.install_lease(self.host, now, epoch, ttl_ms)
            })
        })
    }

    fn renew_lease<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        ttl_ms: u64,
    ) -> LocalFuture<'a, Result<LeaseGuard>> {
        Box::pin(async move {
            self.with_volume(lease.volume, |_, volume, now| {
                volume.require_lease(lease, self.host, now)?;
                volume.install_lease(self.host, now, lease.epoch, ttl_ms)
            })
        })
    }

    fn commit<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        expected: Option<&'a Cursor>,
        ops: Vec<WriteOp>,
    ) -> LocalFuture<'a, Result<Cursor>> {
        Box::pin(async move {
            self.with_volume(lease.volume, |engine, volume, now| {
                volume.require_lease(lease, self.host, now)?;
                volume.check_preconditions(expected, &ops)?;
                volume.apply_ops(engine, ops)
            })
        })
    }
}

impl<K> InboxStore for Store<K> {
    fn enqueue(
        &self,
        volume: VolumeId,
        entry: InboxEntry,
        blobs: Vec<BlobAttach>,
    ) -> LocalFuture<'_, Result<()>> {
        Box::pin(async move {
            self.with_volume(volume, |engine, volume, _| {
                volume.enqueue_entry(engine, self.host, entry, blobs)
            })
        })
    }

    fn peek_heads<'a>(
        &'a self,
        lease: &'a LeaseGuard,
        max_heads: usize,
    ) -> LocalFuture<'a, Result<Vec<InboxHeadBatch>>> {
        Box::pin(async move {
            let now = (self.clock)();
            let engine = self.lock()?;
            let volume = engine.volume(lease.volume)?;
            volume.require_lease(lease, self.host, now.max(volume.clock_floor))?;
            Ok(volume.inbox.values().take(max_heads).cloned().collect())
        })
    }
}

impl<K> BlobStaging for Store<K> {
    fn stage_blob(&self, volume: VolumeId, data: Bytes) -> LocalFuture<'_, Result<StagedBlob>> {
        Box::pin(async move {
            let mut engine = self.lock()?;
            let key_epoch = engine.volume(volume)?.cursor.key_epoch;
            let mut hash = blake3::Hasher::new_derive_key("octoii v1 local blob identity");
            hash.update(&volume.0);
            hash.update(&key_epoch.to_be_bytes());
            hash.update(&data);
            let id = *hash.finalize().as_bytes();
            let key = blake3::derive_key("octoii v1 local blob capability", &id);
            let reference = BlobRef {
                id,
                key,
                key_epoch,
                size: data.len() as u64,
            };
            let slot = engine
                .staged
                .entry((volume, reference.clone()))
                .or_insert(Stage {
                    bytes: data,
                    pin: Weak::new(),
                });
            let pin = slot.pin.upgrade().unwrap_or_else(|| {
                let pin = Arc::new(());
                slot.pin = Arc::downgrade(&pin);
                pin
            });
            Ok(StagedBlob {
                volume,
                reference,
                pin: StagingPin::Local(pin),
            })
        })
    }
}

impl<K> VolumeAdmin for Store<K> {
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
            if engine.disk.is_some() && spec.privacy == VolumePrivacy::Strict {
                return Err(unsupported(UnsupportedOperation::StrictVolume));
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

fn unsupported(operation: UnsupportedOperation) -> StoreError {
    StoreError::Unsupported { operation }
}

#[cfg(test)]
mod tests {
    use futures_util::{FutureExt, StreamExt};

    use super::*;

    const VOLUME: VolumeId = VolumeId([9; 16]);
    const HOST: HostId = HostId([12; 32]);

    fn clock() -> HlcTimestamp {
        HlcTimestamp {
            physical_ms: 50,
            logical: 11,
            node_id: 7,
        }
    }

    async fn fixture() -> (MemVolumeStore, LeaseGuard) {
        let store = MemVolumeStore::new(HOST, clock);
        store
            .open_volume(VolumeSpec {
                id: VOLUME,
                privacy: VolumePrivacy::Standard,
                merge_rule: MergeRule::Fenced,
                archive_policies: Vec::new(),
            })
            .await
            .unwrap();
        let lease = store.acquire_lease(VOLUME, 20).await.unwrap();
        (store, lease)
    }

    fn put(blobs: Vec<BlobAttach>) -> WriteOp {
        WriteOp::Put {
            key: Bytes::from_static(b"record"),
            value: Bytes::from_static(b"value"),
            blobs,
        }
    }

    #[tokio::test]
    async fn staged_pins_and_exact_row_edges_keep_only_reachable_data() {
        let (store, lease) = fixture().await;
        let first = Bytes::from_static(b"first");
        let second = Bytes::from_static(b"second");
        let abandoned = store
            .stage_blob(VOLUME, Bytes::from_static(b"abandoned"))
            .await
            .unwrap();
        assert_eq!(store.metrics_snapshot().await.unwrap().pinned_blobs, 1);
        drop(abandoned);
        assert_eq!(store.metrics_snapshot().await.unwrap().pinned_blobs, 0);
        let staged = store.stage_blob(VOLUME, first.clone()).await.unwrap();
        let reference = staged.blob_ref().clone();
        store.run_gc(None).await.unwrap();
        store
            .commit(&lease, None, vec![put(vec![BlobAttach::Staged(staged)])])
            .await
            .unwrap();
        assert_eq!(store.metrics_snapshot().await.unwrap().pinned_blobs, 0);
        let pinned = store.open_view(VOLUME).await.unwrap();
        store
            .commit(
                &lease,
                None,
                vec![put(vec![BlobAttach::Existing(reference.clone())])],
            )
            .await
            .unwrap();
        assert_eq!(store.run_gc(None).await.unwrap().blobs_removed, 0);
        let staged = store.stage_blob(VOLUME, second.clone()).await.unwrap();
        let second_ref = staged.blob_ref().clone();
        store
            .commit(&lease, None, vec![put(vec![BlobAttach::Staged(staged)])])
            .await
            .unwrap();
        assert_eq!(
            store
                .open_view(VOLUME)
                .await
                .unwrap()
                .get_blob(&second_ref)
                .await
                .unwrap(),
            second
        );
        store
            .commit(
                &lease,
                None,
                vec![WriteOp::Delete {
                    key: Bytes::from_static(b"record"),
                }],
            )
            .await
            .unwrap();
        assert_eq!(store.run_gc(None).await.unwrap().blobs_removed, 1);
        assert_eq!(pinned.get_blob(&reference).await.unwrap(), first);
        drop(pinned);
        assert_eq!(store.run_gc(Some(VOLUME)).await.unwrap().blobs_removed, 1);
        assert_eq!(
            store
                .open_view(VOLUME)
                .await
                .unwrap()
                .get_blob(&reference)
                .await,
            Err(StoreError::Unauthorized)
        );
    }

    #[tokio::test]
    async fn publish_failure_is_invisible_and_inbox_ack_transfers_attachment_edges() {
        let (store, lease) = fixture().await;
        let (initial, mut watch) = store.watch_prefixes(VOLUME, None, vec![]).await.unwrap();
        store.fail_next_publication().unwrap();
        assert_eq!(
            store
                .commit(&lease, Some(initial.cursor()), vec![put(Vec::new())])
                .await,
            Err(StoreError::InjectedFault)
        );
        assert!(matches!(
            store.advance(VOLUME, initial.cursor()).await.unwrap(),
            AdvanceOutcome::UpToDate
        ));
        assert!(watch.next().now_or_never().is_none());

        let writer = HostId([33; 32]);
        let detached = store.for_host(writer, clock);
        let staged = detached
            .stage_blob(VOLUME, Bytes::from_static(b"attachment"))
            .await
            .unwrap();
        let reference = staged.blob_ref().clone();
        let entry = InboxEntry {
            id: [22; 16],
            sender: writer,
            hlc_ms: 50,
            base_cursor: Some(initial.cursor().clone()),
            expires_ms: None,
            payload: Bytes::from_static(b"original-payload"),
            blobs: vec![reference.clone()],
        };
        detached
            .enqueue(VOLUME, entry.clone(), vec![BlobAttach::Staged(staged)])
            .await
            .unwrap();
        assert_eq!(
            watch.next().await.unwrap().unwrap(),
            WatchEvent::InboxChanged {
                volume: VOLUME,
                writer
            }
        );
        assert!(initial.read_inbox_pending(2).await.unwrap().is_empty());
        let batch = store.peek_heads(&lease, 1).await.unwrap().pop().unwrap();
        assert_eq!(batch.entries, vec![entry.clone()]);
        let ack = WriteOp::AckInboxHead {
            writer,
            head_hash: batch.head_hash,
            batch_digest: batch.batch_digest,
        };
        let cursor = store
            .commit(
                &lease,
                Some(initial.cursor()),
                vec![ack, put(vec![BlobAttach::Existing(reference.clone())])],
            )
            .await
            .unwrap();
        assert_eq!(
            watch.next().await.unwrap().unwrap(),
            WatchEvent::Changed {
                cursor,
                keys: vec![Bytes::from_static(b"record")]
            }
        );
        assert_eq!(
            watch.next().await.unwrap().unwrap(),
            WatchEvent::InboxChanged {
                volume: VOLUME,
                writer
            }
        );
        assert!(store.peek_heads(&lease, 1).await.unwrap().is_empty());
        detached
            .enqueue(VOLUME, entry, vec![BlobAttach::Existing(reference.clone())])
            .await
            .unwrap();
        assert!(store.peek_heads(&lease, 1).await.unwrap().is_empty());
        assert_eq!(store.run_gc(None).await.unwrap().blobs_removed, 0);
        assert_eq!(
            store
                .open_view(VOLUME)
                .await
                .unwrap()
                .get_blob(&reference)
                .await
                .unwrap(),
            Bytes::from_static(b"attachment")
        );
    }

    #[tokio::test]
    async fn cross_volume_cursors_and_stale_leases_fail_closed() {
        let (store, lease) = fixture().await;
        let view = store.open_view(VOLUME).await.unwrap();
        let other = VolumeId([77; 16]);
        store
            .open_volume(VolumeSpec {
                id: other,
                privacy: VolumePrivacy::Standard,
                merge_rule: MergeRule::Fenced,
                archive_policies: Vec::new(),
            })
            .await
            .unwrap();
        assert!(matches!(
            store.advance(other, view.cursor()).await,
            Err(StoreError::IntegrityViolation(
                IntegrityKind::CursorVolumeMismatch
            ))
        ));
        let next_host = HostId([91; 32]);
        let late = store.for_host(next_host, || HlcTimestamp {
            physical_ms: 71,
            logical: 13,
            node_id: 9,
        });
        let current = late.acquire_lease(VOLUME, 20).await.unwrap();
        assert_eq!(current.epoch, lease.epoch + 1);
        assert_eq!(
            current.expires_hlc,
            HlcTimestamp {
                physical_ms: 91,
                logical: 13,
                node_id: 9
            }
        );
        assert_eq!(
            store.commit(&lease, None, vec![put(vec![])]).await,
            Err(StoreError::EpochFenced(FenceState::Held {
                holder: next_host,
                epoch: current.epoch,
                expires_hlc: current.expires_hlc
            }))
        );
    }
}
