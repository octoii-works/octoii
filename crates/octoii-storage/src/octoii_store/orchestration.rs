//! Session orchestration records composed under one verified head and lease.

use std::{
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{DaemonWriter, OctoiiStore, Volume, invalid_operation, session_ops};
use crate::{
    Cursor, HostId, LeaseGuard, ReadView, ScanOrder, StoreError, VolumeReader, VolumeWriter,
    WriteOp,
    codec::{RecordFamily, VersionedRecord, decode_record, encode_record, families},
    keys::StoreKey,
};

pub const MAX_MAILBOX_PENDING: usize = 64;
const MAX_MAILBOX_RECORD_BYTES: usize = 64 * 1024;
const MAX_WORKTREE_RECORD_BYTES: usize = 16 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const WORKTREE_BRANCH_PREFIX: &str = "octoii/wt/";

/// The single persisted schema for both mailbox keys. The business layer
/// binds `E` to its canonical mailbox envelope type.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MailboxRecord<E> {
    Head {
        session: [u8; 16],
        proc: [u8; 16],
        instance_gen: NonZeroU64,
        high_water: NonZeroU64,
        pending: Vec<NonZeroU64>,
    },
    Envelope {
        session: [u8; 16],
        proc: [u8; 16],
        instance_gen: NonZeroU64,
        seq: NonZeroU64,
        envelope: E,
    },
    Effect {
        session: [u8; 16],
        proc: [u8; 16],
        instance_gen: NonZeroU64,
        effect: [u8; 32],
        seq: NonZeroU64,
    },
}

impl<E: Serialize + DeserializeOwned> VersionedRecord for MailboxRecord<E> {
    const FAMILY: RecordFamily = families::MAILBOX_ENVELOPE;
}

impl<E: Serialize + DeserializeOwned> MailboxRecord<E> {
    pub fn decode_at(
        session: [u8; 16],
        key: StoreKey<'_>,
        bytes: &[u8],
    ) -> Result<Self, StoreError> {
        let record = read_bounded(bytes, MAX_MAILBOX_RECORD_BYTES)?;
        let matches = match (&record, key) {
            (
                Self::Head {
                    session: stored,
                    proc,
                    high_water,
                    pending,
                    ..
                },
                StoreKey::MailboxHead(owner),
            ) => {
                *stored == session
                    && *proc == owner
                    && pending.len() <= MAX_MAILBOX_PENDING
                    && pending.windows(2).all(|pair| pair[0] < pair[1])
                    && pending.last().is_none_or(|seq| seq <= high_water)
            }
            (
                Self::Envelope {
                    session: stored,
                    proc,
                    seq,
                    ..
                },
                StoreKey::Mailbox {
                    proc: owner,
                    seq: index,
                },
            ) => *stored == session && *proc == owner && *seq == index,
            (
                Self::Effect {
                    session: stored,
                    proc,
                    effect,
                    ..
                },
                StoreKey::MailboxEffect {
                    proc: owner,
                    effect: key_effect,
                },
            ) => *stored == session && *proc == owner && *effect == key_effect,
            _ => false,
        };
        if !matches {
            return Err(corrupt("mailbox record does not match its Session key"));
        }
        Ok(record)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorktreeIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum WorktreeLeaseState {
    Reserved,
    Active,
    Retained {
        published_ms: u64,
        expires_ms: Option<u64>,
    },
    Reclaiming,
}

/// The durable coordinate of a linked checkout owned by a particular Proc generation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorktreeLease {
    pub session: [u8; 16],
    pub proc: [u8; 16],
    pub instance_gen: NonZeroU64,
    pub host: HostId,
    pub workspace: [u8; 16],
    pub workspace_root: PathBuf,
    pub workspace_generation: NonZeroU64,
    pub workspace_identity: WorktreeIdentity,
    pub git_identity: WorktreeIdentity,
    pub checkout_identity: Option<WorktreeIdentity>,
    pub path: PathBuf,
    pub branch: String,
    pub base_commit: String,
    pub created_ms: u64,
    pub state: WorktreeLeaseState,
}

impl VersionedRecord for WorktreeLease {
    const FAMILY: RecordFamily = families::WORKTREE_LEASE;
}

impl WorktreeLease {
    pub fn decode_at(session: [u8; 16], proc: [u8; 16], bytes: &[u8]) -> Result<Self, StoreError> {
        let lease: Self = read_bounded(bytes, MAX_WORKTREE_RECORD_BYTES)?;
        if lease.session != session || lease.proc != proc || !lease.valid() {
            return Err(corrupt(
                "worktree lease does not match its Session key or coordinate",
            ));
        }
        Ok(lease)
    }

    pub fn validate(&self) -> Result<(), StoreError> {
        if !self.valid() {
            return Err(invalid_operation("invalid worktree lease coordinate"));
        }
        Ok(())
    }

    fn valid(&self) -> bool {
        let valid_scope = self.host.0 != [0; 32]
            && self.workspace_identity.inode != 0
            && self.git_identity.inode != 0
            && self.checkout_identity.is_none_or(|id| id.inode != 0)
            && self.path != self.workspace_root
            && absolute_path(&self.path)
            && absolute_path(&self.workspace_root)
            && worktree_branch(&self.branch)
            && matches!(self.base_commit.len(), 40 | 64)
            && self
                .base_commit
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && self.base_commit.bytes().any(|byte| byte != b'0');
        valid_scope
            && match self.state {
                WorktreeLeaseState::Reserved | WorktreeLeaseState::Reclaiming => true,
                WorktreeLeaseState::Active => self.checkout_identity.is_some(),
                WorktreeLeaseState::Retained {
                    published_ms,
                    expires_ms,
                } => {
                    self.checkout_identity.is_some()
                        && published_ms >= self.created_ms
                        && expires_ms.is_none_or(|expires| expires >= published_ms)
                }
            }
    }

    fn updates(&self, previous: &Self) -> bool {
        self.session == previous.session
            && self.proc == previous.proc
            && self.instance_gen == previous.instance_gen
            && self.host == previous.host
            && self.workspace == previous.workspace
            && self.workspace_root == previous.workspace_root
            && self.workspace_generation == previous.workspace_generation
            && self.workspace_identity == previous.workspace_identity
            && self.git_identity == previous.git_identity
            && previous
                .checkout_identity
                .is_none_or(|id| self.checkout_identity == Some(id))
            && self.path == previous.path
            && self.branch == previous.branch
            && self.base_commit == previous.base_commit
            && self.created_ms == previous.created_ms
    }
}

fn absolute_path(path: &Path) -> bool {
    path.to_str().is_some_and(|path| {
        path.len() <= MAX_PATH_BYTES
            && !path.chars().any(char::is_control)
            && path.strip_prefix('/').is_some_and(|relative| {
                relative
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
            })
    })
}

fn worktree_branch(branch: &str) -> bool {
    branch
        .strip_prefix(WORKTREE_BRANCH_PREFIX)
        .is_some_and(|suffix| {
            matches!(suffix.as_bytes().first(), Some(b'a'..=b'z' | b'0'..=b'9'))
                && suffix.len() <= 64
                && suffix
                    .bytes()
                    .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
        })
}

/// A write plan scoped to one Session snapshot. Its orchestration operations
/// can commit atomically with ordinary Session metadata changes.
pub struct OrchestrationBatch<'a, V, E> {
    session: [u8; 16],
    view: &'a V,
    heads: BTreeMap<[u8; 16], StagedHead>,
    effects: BTreeMap<([u8; 16], [u8; 32]), (NonZeroU64, NonZeroU64)>,
    writes: Vec<WriteOp>,
    worktrees: BTreeSet<[u8; 16]>,
    worktree_host: Option<HostId>,
    envelope: PhantomData<fn() -> E>,
}

#[derive(Clone)]
struct StagedHead {
    previous: Option<Bytes>,
    instance_gen: NonZeroU64,
    high_water: Option<NonZeroU64>,
    pending: Vec<NonZeroU64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MailboxAppend {
    pub seq: NonZeroU64,
    pub appended: bool,
}

impl<S: VolumeReader> OctoiiStore<S, DaemonWriter> {
    pub fn orchestration_batch<'a, E>(
        &self,
        session: [u8; 16],
        view: &'a S::View,
    ) -> Result<OrchestrationBatch<'a, S::View, E>, StoreError> {
        if view.cursor().volume() != self.volume_id(Volume::Session(session)) {
            return Err(StoreError::Unauthorized);
        }
        Ok(OrchestrationBatch {
            session,
            view,
            heads: BTreeMap::new(),
            effects: BTreeMap::new(),
            writes: Vec::new(),
            worktrees: BTreeSet::new(),
            worktree_host: None,
            envelope: PhantomData,
        })
    }
}

impl<S: VolumeReader + VolumeWriter> OctoiiStore<S, DaemonWriter> {
    /// Publish the entire batch or none of it. A head conflict leaves sequence
    /// allocation uncommitted and the caller may rebuild from a fresh view.
    pub async fn commit_orchestration<E: Serialize + DeserializeOwned>(
        &self,
        lease: &LeaseGuard,
        batch: OrchestrationBatch<'_, S::View, E>,
        session_writes: Vec<WriteOp>,
    ) -> Result<Cursor, StoreError> {
        let volume = self.volume_id(Volume::Session(batch.session));
        let cursor = batch.view.cursor();
        if volume != lease.volume
            || volume != cursor.volume()
            || batch.worktree_host.is_some_and(|host| host != lease.holder)
        {
            return Err(StoreError::Unauthorized);
        }
        let mut ops = session_ops(session_writes, Some(cursor))?;
        ops.extend(batch.writes);
        for (proc, head) in batch.heads {
            let key = StoreKey::MailboxHead(proc).encode();
            ops.push(expect(key.clone(), head.previous.as_deref()));
            let value = MailboxRecord::<E>::Head {
                session: batch.session,
                proc,
                instance_gen: head.instance_gen,
                high_water: head
                    .high_water
                    .expect("a staged mailbox head has allocated a sequence"),
                pending: head.pending,
            };
            ops.push(put(key, write_bounded(&value, MAX_MAILBOX_RECORD_BYTES)?));
        }
        self.substrate.commit(lease, Some(cursor), ops).await
    }
}

impl<V: ReadView, E: Serialize + DeserializeOwned> OrchestrationBatch<'_, V, E> {
    /// Reserve a sequence in one exact Proc generation. Starting a newer
    /// generation drops older pending indexes while retaining the high-watermark.
    pub async fn append_mailbox(
        &mut self,
        proc: [u8; 16],
        instance_gen: NonZeroU64,
        effect: Option<[u8; 32]>,
        build: impl FnOnce(NonZeroU64) -> Result<E, StoreError>,
    ) -> Result<MailboxAppend, StoreError> {
        if let Some(effect) = effect
            && let Some(seq) = self.effect_seq(proc, instance_gen, effect).await?
        {
            if Some(seq) > self.read_head(proc, instance_gen).await?.high_water {
                return Err(corrupt(
                    "mailbox effect exceeds its persisted high-watermark",
                ));
            }
            return Ok(MailboxAppend {
                seq,
                appended: false,
            });
        }
        let mut head = self.read_head(proc, instance_gen).await?;
        if instance_gen < head.instance_gen {
            return Err(invalid_operation("mailbox target generation is stale"));
        }
        if instance_gen > head.instance_gen {
            if self.heads.contains_key(&proc) {
                return Err(invalid_operation(
                    "one batch cannot append to multiple Proc generations",
                ));
            }
            head.instance_gen = instance_gen;
            head.pending.clear();
        }
        if head.pending.len() == MAX_MAILBOX_PENDING {
            return Err(invalid_operation("mailbox pending limit reached"));
        }
        let seq = head
            .high_water
            .map_or(0, NonZeroU64::get)
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(|| invalid_operation("mailbox sequence exhausted"))?;
        let envelope = MailboxRecord::Envelope {
            session: self.session,
            proc,
            instance_gen,
            seq,
            envelope: build(seq)?,
        };
        let value = write_bounded(&envelope, MAX_MAILBOX_RECORD_BYTES)?;
        if let Some(effect) = effect {
            let record = MailboxRecord::<E>::Effect {
                session: self.session,
                proc,
                instance_gen,
                effect,
                seq,
            };
            let value = write_bounded(&record, MAX_MAILBOX_RECORD_BYTES)?;
            let key = StoreKey::MailboxEffect { proc, effect }.encode();
            self.writes
                .extend([expect(key.clone(), None), put(key, value)]);
            self.effects.insert((proc, effect), (instance_gen, seq));
        }
        let key = StoreKey::Mailbox { proc, seq }.encode();
        self.writes
            .extend([expect(key.clone(), None), put(key, value)]);
        head.pending.push(seq);
        head.high_water = Some(seq);
        self.heads.insert(proc, head);
        Ok(MailboxAppend {
            seq,
            appended: true,
        })
    }

    /// Replace one exact pending envelope and remove its index in this head CAS.
    /// The envelope owner validates the business-level consumed state.
    pub async fn consume_mailbox(
        &mut self,
        proc: [u8; 16],
        instance_gen: NonZeroU64,
        seq: NonZeroU64,
        previous: E,
        consumed: E,
    ) -> Result<(), StoreError> {
        let mut head = self.read_head(proc, instance_gen).await?;
        if instance_gen != head.instance_gen {
            return Err(invalid_operation("mailbox target generation is stale"));
        }
        let index = head
            .pending
            .binary_search(&seq)
            .map_err(|_| invalid_operation("mailbox envelope is not pending"))?;
        let record = |envelope| MailboxRecord::Envelope {
            session: self.session,
            proc,
            instance_gen,
            seq,
            envelope,
        };
        let previous = write_bounded(&record(previous), MAX_MAILBOX_RECORD_BYTES)?;
        let consumed = write_bounded(&record(consumed), MAX_MAILBOX_RECORD_BYTES)?;
        let key = StoreKey::Mailbox { proc, seq }.encode();
        self.writes
            .extend([expect(key.clone(), Some(&previous)), put(key, consumed)]);
        head.pending.remove(index);
        self.heads.insert(proc, head);
        Ok(())
    }

    async fn effect_seq(
        &self,
        proc: [u8; 16],
        instance_gen: NonZeroU64,
        effect: [u8; 32],
    ) -> Result<Option<NonZeroU64>, StoreError> {
        let key = StoreKey::MailboxEffect { proc, effect };
        let observed = if let Some(effect) = self.effects.get(&(proc, effect)) {
            *effect
        } else {
            let Some(wire) = self.view.get(&key.encode()).await? else {
                return Ok(None);
            };
            let MailboxRecord::Effect {
                instance_gen, seq, ..
            } = MailboxRecord::<E>::decode_at(self.session, key, &wire)?
            else {
                return Err(corrupt("mailbox effect has the wrong record kind"));
            };
            (instance_gen, seq)
        };
        if observed.0 != instance_gen {
            return Err(invalid_operation(
                "mailbox effect belongs to a different Proc generation",
            ));
        }
        Ok(Some(observed.1))
    }

    async fn read_head(
        &self,
        proc: [u8; 16],
        instance_gen: NonZeroU64,
    ) -> Result<StagedHead, StoreError> {
        if let Some(staged) = self.heads.get(&proc) {
            return Ok(staged.clone());
        }
        let key = StoreKey::MailboxHead(proc);
        let previous = self.view.get(&key.encode()).await?;
        let mut head = StagedHead {
            previous,
            instance_gen,
            high_water: None,
            pending: Vec::new(),
        };
        if let Some(bytes) = &head.previous {
            let MailboxRecord::Head {
                instance_gen,
                high_water,
                pending,
                ..
            } = MailboxRecord::<E>::decode_at(self.session, key, bytes)?
            else {
                return Err(corrupt("mailbox head has the wrong record kind"));
            };
            head.instance_gen = instance_gen;
            head.high_water = Some(high_water);
            head.pending = pending;
        }
        // Reject a live tail without its authoritative high-watermark.
        let prefix = StoreKey::mailbox_prefix(proc);
        let tail = self
            .view
            .scan_prefix(&prefix, ScanOrder::Desc, None, 1)
            .await?;
        if let Some(blob) = tail.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob });
        }
        if let Some((key, _)) = tail.entries.first()
            && !matches!(StoreKey::decode(key), Some(StoreKey::Mailbox { proc: owner, seq })
                if owner == proc && Some(seq) <= head.high_water)
        {
            return Err(corrupt(
                "mailbox tail exceeds its persisted high-water mark",
            ));
        }
        Ok(head)
    }
}

impl<V, E> OrchestrationBatch<'_, V, E> {
    pub fn session(&self) -> [u8; 16] {
        self.session
    }

    pub fn view(&self) -> &V {
        self.view
    }

    /// Stage a new worktree lease or replace exactly the supplied previous lease.
    pub fn put_worktree(
        &mut self,
        previous: Option<&WorktreeLease>,
        next: &WorktreeLease,
    ) -> Result<(), StoreError> {
        next.validate()?;
        if let Some(previous) = previous {
            previous.validate()?;
            if !next.updates(previous) {
                return Err(invalid_operation("worktree lease scope cannot change"));
            }
        }
        let value = write_bounded(next, MAX_WORKTREE_RECORD_BYTES)?;
        let previous = previous
            .map(|lease| write_bounded(lease, MAX_WORKTREE_RECORD_BYTES))
            .transpose()?;
        self.stage_worktree(next, previous.as_deref(), Some(value))
    }

    /// Remove exactly the lease verified for the checkout being reclaimed.
    pub fn remove_worktree(&mut self, previous: &WorktreeLease) -> Result<(), StoreError> {
        previous.validate()?;
        let wire = write_bounded(previous, MAX_WORKTREE_RECORD_BYTES)?;
        self.stage_worktree(previous, Some(&wire), None)
    }

    fn stage_worktree(
        &mut self,
        lease: &WorktreeLease,
        previous: Option<&[u8]>,
        value: Option<Bytes>,
    ) -> Result<(), StoreError> {
        if lease.session != self.session
            || self.worktree_host.is_some_and(|host| host != lease.host)
        {
            return Err(StoreError::Unauthorized);
        }
        if !self.worktrees.insert(lease.proc) {
            return Err(invalid_operation(
                "duplicate worktree lease mutation in one batch",
            ));
        }
        self.worktree_host = Some(lease.host);
        let key = StoreKey::WorktreeLease(lease.proc).encode();
        self.writes.push(expect(key.clone(), previous));
        self.writes.push(match value {
            Some(value) => put(key, value),
            None => WriteOp::Delete { key },
        });
        Ok(())
    }
}

fn read_bounded<T: VersionedRecord>(bytes: &[u8], limit: usize) -> Result<T, StoreError> {
    if bytes.len() > limit {
        return Err(corrupt("orchestration record exceeds its byte limit"));
    }
    decode_record(bytes)
}

fn write_bounded(value: &impl VersionedRecord, limit: usize) -> Result<Bytes, StoreError> {
    let bytes = encode_record(value)?;
    if bytes.len() > limit {
        return Err(invalid_operation(
            "orchestration record exceeds its byte limit",
        ));
    }
    Ok(bytes.into())
}

fn expect(key: Bytes, previous: Option<&[u8]>) -> WriteOp {
    match previous {
        Some(bytes) => WriteOp::ExpectHash {
            key,
            blake3: *blake3::hash(bytes).as_bytes(),
        },
        None => WriteOp::ExpectAbsent { key },
    }
}

fn put(key: Bytes, value: Bytes) -> WriteOp {
    WriteOp::Put {
        key,
        value,
        blobs: Vec::new(),
    }
}

fn corrupt(detail: &'static str) -> StoreError {
    StoreError::Corrupt {
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests;
