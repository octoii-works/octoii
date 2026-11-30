//! Drive the Siphon sync engine against the profile's verified scope reader.

use octoii_client::profile::{ScopeAuthority, ScopeVerifier, native_target_profile};
use octoii_core::{
    catalog::catalog_policies,
    memory::{memory_policies, memory_scope_id},
    schema::thread_policies,
    secrets::{secrets_policies, secrets_scope_id},
};
use rand::{RngCore as _, rngs::OsRng};
use siphon_db::{BlobStore, DbError, MergePolicies, ScopeSnapshot};
use siphon_durable::Clock;
use siphon_store::{
    CasOutcome, ChunkId, ChunkStore, CipherSuite, Codec, DeviceId, Durability, FramingProfile,
    HlcTimestamp, KeyError, Padding, Permission, PersonalMembership, RefStore, ScopeId, ScopeKey,
    ScopeKeyResolver, SignedRefHead, StoreError, WatermarkTracker,
};
use siphon_sync::{ApplyOutcome, MAX_TRANSFER_WINDOW, SyncOptions, SyncPreference, SyncSession};
use std::collections::HashSet;

use crate::{LocalProfile, LocalScope, Result, storage_gc::blob_references, sync::wrong_epoch};
use siphon_tokio::TokioClock;

pub(super) type Session<'a> = SyncSession<ScopeVerifier, SessionKeys<'a>>;

pub(super) struct SessionKeys<'a>(&'a PersonalMembership);

impl ScopeKeyResolver for SessionKeys<'_> {
    fn resolve_scope_key(
        &self,
        scope: ScopeId,
        epoch: u32,
    ) -> std::result::Result<ScopeKey, KeyError> {
        self.0.resolve_scope_key(scope, epoch)
    }
}

pub(super) struct PeerScope {
    pub(super) scope: LocalScope,
    pub(super) authority: ScopeAuthority,
    policies: MergePolicies,
    codec: Codec,
    clock: TokioClock,
    peer: DeviceId,
}

impl PeerScope {
    pub(super) fn new(profile: &LocalProfile, id: ScopeId, peer: DeviceId) -> Result<Self> {
        let codec = if id == secrets_scope_id(profile.authority_id()) {
            FramingProfile::HighSensitivity.codec()
        } else {
            Codec::Lz4
        };
        Ok(Self {
            scope: profile.scope(id)?,
            authority: profile.scope_authority(id)?,
            policies: policies(profile, id),
            codec,
            clock: profile.clock(),
            peer,
        })
    }
}

pub(super) async fn verify_blobs(
    authority: &ScopeAuthority,
    scope: &LocalScope,
    snapshot: &ScopeSnapshot,
    chunks: &impl ChunkStore,
) -> Result<()> {
    for cap in blob_references(scope, snapshot).await? {
        let mut failure = DbError::Store(StoreError::MissingChunk(cap.id()));
        let mut authenticated = false;
        for epoch in (0..=authority.roster.key_epoch).rev() {
            let Ok(crypto) = authority.crypto(epoch) else {
                continue;
            };
            let blobs = BlobStore::new(chunks, &crypto);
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

#[derive(Clone, Copy)]
pub(super) enum MergeMode {
    Bootstrap,
    Live,
}

impl PeerScope {
    pub(super) fn session(&self) -> Result<Session<'_>> {
        let mut salt = [0; 32];
        OsRng.fill_bytes(&mut salt);
        let mut session = Session::for_scope(
            self.scope.id(),
            self.authority.verifier.clone(),
            SessionKeys(&self.authority.membership),
            WatermarkTracker::new(),
            None,
            SyncOptions {
                preference: SyncPreference::Merkle,
                suite: CipherSuite::XChaCha20Poly1305,
                codec: self.codec,
                padding: Padding::Padme,
                relay_salt: salt,
            },
        )?;
        session.set_transfer_window(native_target_profile().transfer_window());
        session.set_receive_credit(self.receive_credit());
        Ok(session)
    }

    pub(super) fn receive_credit(&self) -> usize {
        MAX_TRANSFER_WINDOW.saturating_sub(self.scope.reader().chunks().pending_write_bytes())
    }

    pub(super) async fn apply(&self, head: SignedRefHead, mode: MergeMode) -> Result<ApplyOutcome> {
        if head.is_detached() {
            // The local actor decides which proposed effects to accept. Stage
            // the verified branch without letting a peer publish canonical state.
            self.scope.reader().snapshot_at(Some(head.clone())).await?;
            let refs = self.scope.reader().refs();
            loop {
                let previous = refs.get_branch_ref(head.scope_id, head.writer).await?;
                if previous.as_ref().is_some_and(|previous| {
                    (head.epoch, head.hlc) <= (previous.epoch, previous.hlc)
                        || head.key_epoch < previous.key_epoch
                }) {
                    break;
                }
                let expected = previous.as_ref().map(SignedRefHead::hash).transpose()?;
                let outcome = refs
                    .cas_branch_ref(head.scope_id, expected, head.clone(), Durability::FullSync)
                    .await?;
                if matches!(outcome, CasOutcome::Committed(_)) {
                    break;
                }
            }
            return Ok(ApplyOutcome::Rejected);
        }
        let hash = head.hash()?;
        loop {
            let local = self.scope.reader().snapshot().await?;
            // Equal-position live forks can reach both sides concurrently. Let
            // one writer merge so the peers do not race to publish sibling merges.
            if matches!(mode, MergeMode::Live)
                && local.head().is_some_and(|current| {
                    (current.epoch, current.seq) == (head.epoch, head.seq) && current != &head
                })
                && self.scope.writer() > self.peer
                && self
                    .authority
                    .roster
                    .devices
                    .get(&self.peer)
                    .is_some_and(|member| member.permissions.contains(&Permission::Write))
            {
                return Ok(ApplyOutcome::Rejected);
            }
            let now = self.clock.now_ms();
            let mut at = HlcTimestamp {
                physical_ms: now,
                node_id: u32::from_be_bytes(*self.scope.writer().0.first_chunk().unwrap()),
                ..HlcTimestamp::default()
            };
            if let Some(current) = local.head() {
                at.observe(current.hlc, now).map_err(StoreError::from)?;
            }
            at.observe(head.hlc, at.physical_ms)
                .map_err(StoreError::from)?;
            let result = match self
                .scope
                .merge_head(head.clone(), at, &self.policies, Durability::FullSync)
                .await
            {
                Ok(Some(published)) if published.hash == hash => Ok(ApplyOutcome::Published),
                Ok(_) => Ok(ApplyOutcome::Rejected),
                Err(error @ DbError::Store(StoreError::EpochFenced(_)))
                    if local.head().is_some() =>
                {
                    let candidate = self.scope.reader().snapshot_at(Some(head.clone())).await?;
                    if self
                        .scope
                        .reader()
                        .lowest_common_ancestor(&local, &candidate)
                        .await?
                        != local.commit_cap()
                    {
                        return Err(error.into());
                    }
                    crate::coordination::persist_authoritative_ref(
                        self.scope.reader().chunks(),
                        head,
                    )
                    .await?;
                    Ok(ApplyOutcome::Published)
                }
                Err(DbError::Conflict(_)) => continue,
                Err(error) => Err(error.into()),
            };
            return result;
        }
    }
}

pub(super) async fn mark_blobs(
    authority: &ScopeAuthority,
    scope: &LocalScope,
    snapshot: &ScopeSnapshot,
    chunks: &mut HashSet<ChunkId>,
) -> Result<()> {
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
