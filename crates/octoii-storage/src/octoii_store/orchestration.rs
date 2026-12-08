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
        high_water: NonZeroU64,
    },
    Envelope {
        session: [u8; 16],
        proc: [u8; 16],
        seq: NonZeroU64,
        envelope: E,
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
                    ..
                },
                StoreKey::MailboxHead(owner),
            ) => *stored == session && *proc == owner,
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
    writes: Vec<WriteOp>,
    worktrees: BTreeSet<[u8; 16]>,
    worktree_host: Option<HostId>,
    envelope: PhantomData<fn() -> E>,
}

struct StagedHead {
    previous: Option<Bytes>,
    high_water: NonZeroU64,
    value: Bytes,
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
    pub async fn commit_orchestration<E>(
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
            ops.push(put(key, head.value));
        }
        self.substrate.commit(lease, Some(cursor), ops).await
    }
}

impl<V: ReadView, E: Serialize + DeserializeOwned> OrchestrationBatch<'_, V, E> {
    /// Reserve the next sequence and build the envelope in this batch.
    /// Consecutive appends to one Proc share the same initial head precondition.
    pub async fn append_mailbox(
        &mut self,
        proc: [u8; 16],
        build: impl FnOnce(NonZeroU64) -> Result<E, StoreError>,
    ) -> Result<NonZeroU64, StoreError> {
        let (last, previous) = if let Some(staged) = self.heads.get(&proc) {
            (staged.high_water.get(), None)
        } else {
            self.read_head(proc).await?
        };
        let seq = last
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(|| invalid_operation("mailbox sequence exhausted"))?;
        let key = StoreKey::Mailbox { proc, seq }.encode();
        let envelope = MailboxRecord::Envelope {
            session: self.session,
            proc,
            seq,
            envelope: build(seq)?,
        };
        let value = write_bounded(&envelope, MAX_MAILBOX_RECORD_BYTES)?;
        let head = MailboxRecord::<E>::Head {
            session: self.session,
            proc,
            high_water: seq,
        };
        let head_value = write_bounded(&head, MAX_MAILBOX_RECORD_BYTES)?;
        self.writes.push(expect(key.clone(), None));
        self.writes.push(put(key, value));
        if let Some(staged) = self.heads.get_mut(&proc) {
            staged.high_water = seq;
            staged.value = head_value;
        } else {
            self.heads.insert(
                proc,
                StagedHead {
                    high_water: seq,
                    previous,
                    value: head_value,
                },
            );
        }
        Ok(seq)
    }

    async fn read_head(&self, proc: [u8; 16]) -> Result<(u64, Option<Bytes>), StoreError> {
        let key = StoreKey::MailboxHead(proc);
        let previous = self.view.get(&key.encode()).await?;
        let last = match &previous {
            Some(bytes) => match MailboxRecord::<E>::decode_at(self.session, key, bytes)? {
                MailboxRecord::Head { high_water, .. } => high_water.get(),
                MailboxRecord::Envelope { .. } => {
                    return Err(corrupt("mailbox head contains an envelope"));
                }
            },
            None => 0,
        };
        // The record remains authoritative even after every envelope was reclaimed.
        // Reject an inconsistent live tail instead of reconstructing a lower head.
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
                if owner == proc && seq.get() <= last)
        {
            return Err(corrupt(
                "mailbox tail exceeds its persisted high-water mark",
            ));
        }
        Ok((last, previous))
    }
}

impl<V, E> OrchestrationBatch<'_, V, E> {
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
