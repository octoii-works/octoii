//! Drive the Siphon sync engine against the profile's verified scope reader.

use std::{
    collections::{HashSet, VecDeque},
    io,
    time::Duration,
};

use bytes::Bytes;
use octoii_client::profile::ScopeVerifier;
use octoii_core::{
    catalog::catalog_policies,
    memory::{memory_policies, memory_scope_id},
    schema::thread_policies,
    secrets::{secrets_policies, secrets_scope_id},
};
use rand::{RngCore as _, rngs::OsRng};
use siphon_db::{BlobStore, DbError, MergePolicies, ScopeSnapshot};
use siphon_store::{
    ChunkId, ChunkPin, ChunkStore, CipherSuite, Codec, Durability, FramingProfile,
    MAX_WIRE_CHUNK_LEN, PackStore, Padding, PersonalMembership, RefHash, RefStore, ScopeId,
    SignedRefHead, StoreError, WatermarkTracker,
};
use siphon_sync::{
    ApplyOutcome, ChunkBytes, SyncAction, SyncFrame, SyncOptions, SyncPreference, SyncSession,
    TransferId, TransferPlan, WireChunk,
};

use super::wire::{BULK_CREDIT, SyncStream};
use crate::{
    Error, LocalProfile, LocalScope, Result, storage_gc::blob_references, sync::wrong_epoch,
};
use tokio::sync::Mutex;

type Session = SyncSession<ScopeVerifier, PersonalMembership>;

pub(super) enum Side {
    Initiator,
    Acceptor,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Control,
    Bulk,
}

enum Progress {
    Transferring,
    Applied,
}

enum Role {
    Read,
    Write,
}

pub(super) async fn exchange_scope(
    profile: &LocalProfile,
    id: ScopeId,
    authorize: impl Fn() -> Result<()>,
    control: &mut SyncStream,
    bulk: &mut SyncStream,
    side: Side,
) -> Result<()> {
    let scope = profile.scope(id)?;
    let policies = policies(profile, id);
    let mut transfer = Transfer {
        profile,
        scope: &scope,
        policies: &policies,
        authorize,
        control,
        bulk,
    };
    let roles = match side {
        Side::Initiator => [Role::Read, Role::Write],
        Side::Acceptor => [Role::Write, Role::Read],
    };
    for role in roles {
        match role {
            Role::Read => Box::pin(transfer.receive()).await?,
            Role::Write => Box::pin(transfer.offer()).await?,
        }
    }
    Ok(())
}

struct Transfer<'a, A> {
    profile: &'a LocalProfile,
    scope: &'a LocalScope,
    policies: &'a MergePolicies,
    authorize: A,
    control: &'a mut SyncStream,
    bulk: &'a mut SyncStream,
}

impl<A: Fn() -> Result<()>> Transfer<'_, A> {
    async fn offer(&mut self) -> Result<()> {
        let known = self.control.message().await?;
        if !known.is_empty() && known.len() != size_of::<RefHash>() {
            return Err(StoreError::InvalidFormat("invalid peer canonical ref").into());
        }
        let scope = self.scope;
        let current = scope.reader().snapshot().await?;
        if current
            .ref_hash()
            .is_some_and(|hash| known.as_ref() != hash.0)
        {
            Box::pin(self.offer_snapshot(&current)).await?;
        }
        let detached = scope.reader().snapshot_non_fenced(scope.writer()).await?;
        if detached.head().is_some_and(SignedRefHead::is_detached) {
            Box::pin(self.offer_snapshot(&detached)).await?;
        }
        (self.authorize)()?;
        self.control.send(Bytes::new()).await?;
        Ok(())
    }

    async fn offer_snapshot(&mut self, snapshot: &ScopeSnapshot) -> Result<()> {
        let head = snapshot
            .head()
            .cloned()
            .ok_or(StoreError::InvalidFormat("missing offered snapshot head"))?;
        let expected = TransferId {
            scope: self.scope.id(),
            head: head.hash()?,
        };
        let mut session = if head.is_detached() {
            let mut session = self.session(None)?;
            session.offer_detached(head)?;
            session
        } else {
            let mut session = self.session(Some(head))?;
            session.offer_head(expected)?;
            session
        };
        let mut served = HashSet::new();
        let mut pins = ChunkPin::default();
        loop {
            self.flush(&mut session).await?;
            let frame = self.control_frame().await?;
            let complete = matches!(frame, SyncFrame::TransferDone(id) if id == expected);
            let actions = session.handle_frame(frame)?;
            Box::pin(self.perform(
                &mut session,
                actions,
                &mut served,
                &mut pins,
                Some(snapshot),
            ))
            .await?;
            if complete {
                return Ok(());
            }
        }
    }

    async fn receive(&mut self) -> Result<()> {
        let current = self.scope.reader().snapshot().await?;
        let known = current
            .ref_hash()
            .map_or_else(Bytes::new, |hash| Bytes::copy_from_slice(&hash.0));
        (self.authorize)()?;
        self.control.send(known).await?;
        loop {
            let head = self.control.message().await?;
            if head.is_empty() {
                return Ok(());
            }
            let frame = self.validate_frame(head, Lane::Control)?;
            if !matches!(frame, SyncFrame::Head { .. }) {
                return Err(StoreError::InvalidFormat(
                    "peer transfer did not open with a signed head",
                )
                .into());
            }
            Box::pin(self.receive_snapshot(frame)).await?;
        }
    }

    async fn receive_snapshot(&mut self, first: SyncFrame) -> Result<()> {
        // The profile merge validates divergence and fencing against the latest
        // durable local head. The remote head can be behind an independent local
        // edit, so the incoming transfer cannot use that edit as a remote watermark.
        let mut session = self.session(None)?;
        session.handle_frame(first)?;
        let mut served = HashSet::new();
        let mut pins = ChunkPin::default();
        self.flush(&mut session).await?;
        let mut credit_refresh = tokio::time::interval(Duration::from_millis(50));
        credit_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let (lane, raw) = tokio::select! {
                biased;
                control = self.control.message() => (Lane::Control, control?),
                data = self.bulk.message() => (Lane::Bulk, data?),
                _ = credit_refresh.tick() => {
                    session.set_receive_credit(self.receive_credit());
                    self.flush(&mut session).await?;
                    continue;
                }
            };
            let frame = self.validate_frame(raw, lane)?;
            let actions = session.handle_frame(frame)?;
            let progress =
                Box::pin(self.perform(&mut session, actions, &mut served, &mut pins, None)).await?;
            self.flush(&mut session).await?;
            if matches!(progress, Progress::Applied) {
                return Ok(());
            }
        }
    }

    fn session(&self, head: Option<SignedRefHead>) -> Result<Session> {
        let authority = self.profile.scope_authority(self.scope.id())?;
        let mut salt = [0; 32];
        OsRng.fill_bytes(&mut salt);
        let codec = if self.scope.id() == secrets_scope_id(self.profile.authority_id()) {
            FramingProfile::HighSensitivity.codec()
        } else {
            Codec::Lz4
        };
        let mut session = Session::for_scope(
            self.scope.id(),
            authority.verifier,
            authority.membership,
            WatermarkTracker::new(),
            head,
            SyncOptions {
                preference: SyncPreference::Merkle,
                suite: CipherSuite::XChaCha20Poly1305,
                codec,
                padding: Padding::Padme,
                relay_salt: salt,
            },
        )?;
        session.set_receive_credit(self.receive_credit());
        Ok(session)
    }

    fn receive_credit(&self) -> usize {
        BULK_CREDIT.saturating_sub(self.scope.reader().chunks().pending_write_bytes())
    }

    async fn control_frame(&mut self) -> Result<SyncFrame> {
        let raw = self.control.message().await?;
        self.validate_frame(raw, Lane::Control)
    }

    fn validate_frame(&self, raw: Bytes, lane: Lane) -> Result<SyncFrame> {
        (self.authorize)()?;
        let frame = SyncFrame::decode(raw).map_err(io::Error::other)?;
        if !frame.belongs_to_scope(self.scope.id()) || frame.is_bulk() != (lane == Lane::Bulk) {
            return Err(StoreError::Unauthorized.into());
        }
        Ok(frame)
    }

    async fn flush(&mut self, session: &mut Session) -> Result<()> {
        (self.authorize)()?;
        let control = drain(
            &mut *self.control,
            std::iter::from_fn(|| session.poll_control_frame()).collect(),
        );
        let bulk = drain(
            &mut *self.bulk,
            std::iter::from_fn(|| session.poll_bulk_frame()).collect(),
        );
        tokio::try_join!(control, bulk)?;
        Ok(())
    }

    async fn perform(
        &mut self,
        session: &mut Session,
        actions: Vec<SyncAction>,
        served: &mut HashSet<ChunkId>,
        pins: &mut ChunkPin,
        offered: Option<&ScopeSnapshot>,
    ) -> Result<Progress> {
        let reader = self.scope.reader();
        let store = reader.chunks();
        let mut pending = VecDeque::from(actions);
        let mut progress = Progress::Transferring;
        while let Some(action) = pending.pop_front() {
            (self.authorize)()?;
            match action {
                SyncAction::Prepare {
                    transfer, commit, ..
                } => {
                    let snapshot = offered
                        .filter(|snapshot| snapshot.commit_cap() == Some(commit))
                        .ok_or(StoreError::Unauthorized)?;
                    *served = reader.reachable_ids(snapshot, usize::MAX).await?;
                    Box::pin(mark_blobs(self.profile, self.scope, snapshot, served)).await?;
                    let ids: Vec<_> = served.iter().copied().collect();
                    pins.extend(store.pin_batch(&ids).await?);
                    session.start_transfer(transfer, TransferPlan::Merkle { commit: None })?;
                }
                SyncAction::Read { transfer, ids } => {
                    pins.extend(store.pin_batch(&ids).await?);
                    let wires = store.get_batch(&ids).await?;
                    pending.extend(
                        session.provide_local(transfer, ids.into_iter().zip(wires).collect())?,
                    );
                }
                SyncAction::Serve { transfer, ids } => {
                    if !ids.iter().all(|id| served.contains(id)) {
                        return Err(StoreError::Unauthorized.into());
                    }
                    let wires = store.get_batch(&ids).await?;
                    let chunks = ids
                        .into_iter()
                        .zip(wires)
                        .map(|(id, wire)| {
                            Ok(WireChunk {
                                id,
                                wire: wire.ok_or(StoreError::MissingChunk(id))?,
                            })
                        })
                        .collect::<siphon_store::Result<Vec<_>>>()?;
                    session.provide_chunks(transfer, chunks)?;
                }
                SyncAction::Store { transfer, chunks } => {
                    let chunks: Vec<_> = chunks
                        .into_iter()
                        .map(|chunk| (chunk.id, chunk.wire))
                        .collect();
                    let ids: Vec<_> = chunks.iter().map(|(id, _)| *id).collect();
                    pins.extend(store.pin_batch(&ids).await?);
                    store.put_batch(&chunks, Durability::FullSync).await?;
                    pending.extend(session.confirm_stored(transfer, &ids)?);
                }
                SyncAction::Apply { transfer, head, .. } => {
                    Box::pin(self.receive_blobs(transfer, &head, pins)).await?;
                    (self.authorize)()?;
                    let outcome = Box::pin(self.apply(*head)).await?;
                    pending.extend(session.confirm_apply(transfer, outcome)?);
                    progress = Progress::Applied;
                }
                SyncAction::ServeSnapshot { .. } | SyncAction::Rebuild { .. } => {
                    return Err(StoreError::InvalidFormat("unexpected snapshot sync action").into());
                }
            }
        }
        Ok(progress)
    }

    async fn receive_blobs(
        &mut self,
        transfer: TransferId,
        head: &SignedRefHead,
        pins: &mut ChunkPin,
    ) -> Result<()> {
        let reader = self.scope.reader();
        let snapshot = reader.snapshot_at(Some(head.clone())).await?;
        let scope = self.scope;
        let authority = self.profile.scope_authority(scope.id())?;
        let fetch = BlobChunks {
            local: reader.chunks(),
            transfer,
            authorize: &self.authorize,
            lane: Mutex::new(BlobLane {
                control: self.control,
                bulk: self.bulk,
                pins,
            }),
        };
        for cap in blob_references(scope, &snapshot).await? {
            let mut failure = DbError::Store(StoreError::MissingChunk(cap.id()));
            let mut authenticated = false;
            for epoch in (0..=authority.roster.key_epoch).rev() {
                let Ok(crypto) = authority.crypto(epoch) else {
                    continue;
                };
                let blobs = BlobStore::new(&fetch, &crypto);
                let read = async {
                    let mut stream = blobs.reader(&cap).await?;
                    while stream.next_chunk().await?.is_some() {}
                    Ok::<_, DbError>(())
                };
                match Box::pin(read).await {
                    Ok(()) => {
                        authenticated = true;
                        break;
                    }
                    Err(error) if wrong_epoch(&error) => failure = error,
                    Err(error) => return Err(error.into()),
                }
            }
            if !authenticated {
                return Err(failure.into());
            }
        }
        Ok(())
    }

    async fn apply(&self, head: SignedRefHead) -> Result<ApplyOutcome> {
        if head.is_detached() {
            // The local actor decides which proposed effects to accept. Stage
            // the verified branch without letting a peer publish canonical state.
            self.scope.reader().snapshot_at(Some(head.clone())).await?;
            let refs = self.scope.reader().refs();
            let previous = refs.get_branch_ref(head.scope_id, head.writer).await?;
            if previous
                .as_ref()
                .is_none_or(|previous| (head.epoch, head.seq) > (previous.epoch, previous.seq))
            {
                let expected = previous.as_ref().map(SignedRefHead::hash).transpose()?;
                refs.cas_branch_ref(head.scope_id, expected, head, Durability::FullSync)
                    .await?;
            }
            return Ok(ApplyOutcome::Rejected);
        }
        let hash = head.hash()?;
        let local = self.scope.reader().snapshot().await?;
        let mut at = self.profile.commit_time(&local)?;
        at.observe(head.hlc, at.physical_ms)
            .map_err(StoreError::from)?;
        match self
            .scope
            .merge_head(head.clone(), at, self.policies, Durability::FullSync)
            .await
        {
            Ok(Some(published)) if published.hash == hash => Ok(ApplyOutcome::Published),
            Ok(_) => Ok(ApplyOutcome::Rejected),
            Err(DbError::Store(StoreError::EpochFenced)) if local.head().is_some() => {
                let candidate = self.scope.reader().snapshot_at(Some(head.clone())).await?;
                if self
                    .scope
                    .reader()
                    .lowest_common_ancestor(&local, &candidate)
                    .await?
                    != local.commit_cap()
                {
                    return Err(StoreError::EpochFenced.into());
                }
                crate::coordination::persist_authoritative_ref(self.scope.reader().chunks(), head)
                    .await?;
                Ok(ApplyOutcome::Published)
            }
            Err(error) => Err(error.into()),
        }
    }
}

pub(super) async fn mark_blobs(
    profile: &LocalProfile,
    scope: &LocalScope,
    snapshot: &ScopeSnapshot,
    chunks: &mut HashSet<ChunkId>,
) -> Result<()> {
    let authority = profile.scope_authority(scope.id())?;
    for cap in blob_references(scope, snapshot).await? {
        for epoch in (0..=authority.roster.key_epoch).rev() {
            let Ok(crypto) = authority.crypto(epoch) else {
                continue;
            };
            let blobs = BlobStore::new(scope.reader().chunks(), &crypto);
            match blobs.reachable_ids(&cap).await {
                Ok(ids) => {
                    chunks.extend(ids);
                    break;
                }
                Err(error) if wrong_epoch(&error) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

/// Product blob references are discovered only after authenticating the
/// snapshot. Request each missing ciphertext node with a one-node credit
/// grant on the same transfer and verify it before persisting the ref.
struct BlobChunks<'a, A> {
    local: &'a PackStore,
    transfer: TransferId,
    authorize: &'a A,
    lane: Mutex<BlobLane<'a>>,
}

struct BlobLane<'a> {
    control: &'a mut SyncStream,
    bulk: &'a mut SyncStream,
    pins: &'a mut ChunkPin,
}

impl<A: Fn() -> Result<()>> ChunkStore for BlobChunks<'_, A> {
    async fn get_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<Option<Bytes>>> {
        let mut batch = self.local.get_batch(ids).await?;
        if batch.len() != ids.len() {
            return Err(StoreError::IntegrityMismatch);
        }
        let mut lane = self.lane.lock().await;
        lane.pins.extend(self.local.pin_batch(ids).await?);
        for (&id, wire) in ids.iter().zip(&mut batch) {
            if wire.is_some() {
                continue;
            }
            (self.authorize)().map_err(store_error)?;
            let want = SyncFrame::Want {
                transfer: self.transfer,
                chunks: vec![ChunkBytes {
                    id,
                    bytes: MAX_WIRE_CHUNK_LEN as u32,
                }],
            };
            lane.control
                .send(want.encode().map_err(io::Error::other)?)
                .await
                .map_err(store_error)?;
            let payload = lane.bulk.message().await.map_err(store_error)?;
            (self.authorize)().map_err(store_error)?;
            let frame = SyncFrame::decode(payload).map_err(io::Error::other)?;
            let SyncFrame::Chunks {
                transfer,
                mut chunks,
            } = frame
            else {
                return Err(StoreError::InvalidFormat("expected blob ciphertext chunk"));
            };
            if transfer != self.transfer || chunks.len() != 1 {
                return Err(StoreError::Unauthorized);
            }
            let chunk = chunks.pop().unwrap();
            if chunk.id != id
                || chunk.wire.len() > MAX_WIRE_CHUNK_LEN
                || ChunkId::of(&chunk.wire) != id
            {
                return Err(StoreError::IntegrityMismatch);
            }
            self.local
                .put_batch(&[(id, chunk.wire.clone())], Durability::FullSync)
                .await?;
            *wire = Some(chunk.wire);
        }
        Ok(batch)
    }

    async fn put_batch(&self, _: &[(ChunkId, Bytes)], _: Durability) -> siphon_store::Result<()> {
        Err(StoreError::ReadOnly)
    }

    async fn has_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<bool>> {
        self.local.has_batch(ids).await
    }

    async fn delete_batch(&self, _: &[ChunkId]) -> siphon_store::Result<()> {
        Err(StoreError::ReadOnly)
    }
}

fn store_error(error: Error) -> StoreError {
    match error {
        Error::Store(error) => error,
        Error::Io(error) => error.into(),
        error => io::Error::other(error).into(),
    }
}

async fn drain(stream: &mut SyncStream, frames: Vec<SyncFrame>) -> Result<()> {
    for frame in frames {
        stream
            .send(frame.encode().map_err(io::Error::other)?)
            .await?;
    }
    Ok(())
}

fn policies(profile: &LocalProfile, id: ScopeId) -> MergePolicies {
    if id == profile.catalog().id() {
        catalog_policies()
    } else if id == memory_scope_id(profile.authority_id()) {
        memory_policies()
    } else if id == secrets_scope_id(profile.authority_id()) {
        secrets_policies()
    } else {
        thread_policies()
    }
}
