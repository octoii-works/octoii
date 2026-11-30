use std::collections::VecDeque;

use bytes::Bytes;
use octoii_client::profile::native_target_profile;
use rand::{RngCore, rngs::OsRng};
use siphon_db::{BlobCap, BlobStore};
use siphon_hub::{HubOperation, HubResponse, MAX_CHUNK_BATCH};
use siphon_store::{
    AuthError, AuthVerifier, CasOutcome, ChunkCrypto, ChunkId, ChunkPin, ChunkStore, CipherSuite,
    Codec, DeviceId, Durability, KeyError, MAX_WIRE_CHUNK_LEN, Padding, Permission, RefHash,
    ScopeId, ScopeKey, ScopeKeyResolver, SignedRefHead, SignedRequest, StoreError, TieredStore,
    VerifiedActor, WatermarkTracker,
};
use siphon_sync::{
    SyncAction, SyncFrame, SyncOptions, SyncPreference, SyncSession, TransferId, TransferPlan,
    WireChunk,
};

use crate::Result;

use super::HubSession;

// Bound by Siphon's 32 MiB ciphertext payload limit in either direction.
const BATCH_SIZE: usize = (32 * 1024 * 1024) / MAX_WIRE_CHUNK_LEN;
const _: () = assert!(BATCH_SIZE > 0 && BATCH_SIZE <= MAX_CHUNK_BATCH);

impl HubSession {
    pub(crate) async fn head(&self) -> Result<Option<SignedRefHead>> {
        let head = self.read_head(HubOperation::Head).await?;
        if let Some(head) = &head {
            head.validate_canonical().map_err(StoreError::from)?;
        }
        Ok(head)
    }

    pub(crate) async fn branch(&self, writer: DeviceId) -> Result<Option<SignedRefHead>> {
        let head = self.read_head(HubOperation::BranchHead { writer }).await?;
        if let Some(head) = &head {
            if head.writer != writer {
                return Err(StoreError::IntegrityMismatch.into());
            }
            head.validate_detached().map_err(StoreError::from)?;
        }
        Ok(head)
    }

    async fn read_head(&self, operation: HubOperation<'_>) -> Result<Option<SignedRefHead>> {
        match self.request(operation).await? {
            HubResponse::Head(head) => Ok(head),
            _ => Err(StoreError::InvalidFormat("expected Hub head").into()),
        }
    }

    pub(crate) async fn cas(&self, expected: Option<RefHash>, next: &SignedRefHead) -> Result<()> {
        let operation = HubOperation::Cas {
            expected,
            next,
            durability: Durability::FullSync,
        };
        self.commit(operation, next).await
    }

    pub(crate) async fn publish_branch(
        &self,
        expected: Option<RefHash>,
        next: &SignedRefHead,
    ) -> Result<()> {
        let operation = HubOperation::BranchCas {
            expected,
            next,
            durability: Durability::FullSync,
        };
        self.commit(operation, next).await
    }

    async fn commit(&self, operation: HubOperation<'_>, next: &SignedRefHead) -> Result<()> {
        match self.request(operation).await? {
            HubResponse::Cas(CasOutcome::Committed(hash)) if next.hash()? == hash => Ok(()),
            HubResponse::Cas(CasOutcome::Conflict { current }) => {
                Err(siphon_db::DbError::conflict(current.as_ref())?.into())
            }
            _ => Err(StoreError::IntegrityMismatch.into()),
        }
    }

    pub(crate) async fn upload(&self, store: &impl ChunkStore, ids: &[ChunkId]) -> Result<()> {
        for ids in ids.chunks(BATCH_SIZE) {
            let values = store.get_batch(ids).await?;
            if values.len() != ids.len() {
                return Err(StoreError::InvalidFormat("invalid local chunk batch").into());
            }
            let chunks = ids
                .iter()
                .zip(values)
                .map(|(&id, wire)| Ok((id, wire.ok_or(StoreError::MissingChunk(id))?)))
                .collect::<siphon_store::Result<Vec<_>>>()?;
            if !matches!(
                self.request(HubOperation::PutChunks {
                    chunks: &chunks,
                    durability: Durability::FullSync,
                })
                .await?,
                HubResponse::Stored
            ) {
                return Err(StoreError::InvalidFormat("expected Hub upload receipt").into());
            }
        }
        Ok(())
    }

    pub(crate) async fn receive(
        &self,
        scope: ScopeId,
        store: &impl ChunkStore,
        (auth, keys): (&impl AuthVerifier, &impl ScopeKeyResolver),
        head: SignedRefHead,
    ) -> Result<(SignedRefHead, ChunkPin)> {
        receive_verified_graph(scope, store, (auth, keys), head, async |ids| {
            self.chunks(ids).await
        })
        .await
    }

    async fn chunks(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<Option<Bytes>>> {
        let mut result = Vec::with_capacity(ids.len());
        for ids in ids.chunks(BATCH_SIZE) {
            let HubResponse::Chunks(payload) =
                self.request(HubOperation::GetChunks { ids }).await?
            else {
                return Err(StoreError::InvalidFormat("expected Hub chunk batch"));
            };
            if payload.chunks.len() != ids.len() {
                return Err(StoreError::InvalidFormat(
                    "incorrect Hub chunk batch length",
                ));
            }
            for (&id, wire) in ids.iter().zip(&payload.chunks) {
                if let Some(wire) = wire
                    && (wire.len() > MAX_WIRE_CHUNK_LEN || ChunkId::of(wire) != id)
                {
                    return Err(StoreError::IntegrityMismatch);
                }
            }
            result.extend(payload.chunks);
        }
        Ok(result)
    }
}

/// Verify the entire encrypted graph before it becomes visible to a peer.
async fn receive_verified_graph(
    scope: ScopeId,
    store: &impl ChunkStore,
    (auth, keys): (&impl AuthVerifier, &impl ScopeKeyResolver),
    head: SignedRefHead,
    fetch_missing: impl AsyncFn(&[ChunkId]) -> siphon_store::Result<Vec<Option<Bytes>>>,
) -> Result<(SignedRefHead, ChunkPin)> {
    let mut relay_salt = [0; 32];
    OsRng.fill_bytes(&mut relay_salt);
    let mut session = SyncSession::for_scope(
        scope,
        BorrowedMembership(auth),
        BorrowedMembership(keys),
        WatermarkTracker::new(),
        None,
        SyncOptions {
            preference: SyncPreference::Merkle,
            suite: CipherSuite::default(),
            codec: Codec::None,
            padding: Padding::None,
            relay_salt,
        },
    )?;
    session.set_transfer_window(native_target_profile().transfer_window());
    let transfer = TransferId {
        scope,
        head: head.hash()?,
    };
    let offer = SyncFrame::Head {
        transfer,
        head: head.encode()?.into(),
    };
    let mut actions: VecDeque<_> = session.handle_frame(offer)?.into();
    let mut retention = ChunkPin::default();
    loop {
        if let Some(action) = actions.pop_front() {
            actions.extend(match action {
                SyncAction::Read { transfer, ids } => {
                    retention.extend(store.pin_batch(&ids).await?);
                    let values = store.get_batch(&ids).await?;
                    if values.len() != ids.len() {
                        return Err(StoreError::InvalidFormat("invalid local chunk batch").into());
                    }
                    session.provide_local(transfer, ids.into_iter().zip(values).collect())?
                }
                SyncAction::Store { transfer, chunks } => {
                    let ids: Vec<_> = chunks.iter().map(|chunk| chunk.id).collect();
                    let batch: Vec<_> = chunks
                        .into_iter()
                        .map(|chunk| (chunk.id, chunk.wire))
                        .collect();
                    retention.extend(store.pin_batch(&ids).await?);
                    store.put_batch(&batch, Durability::FullSync).await?;
                    session.confirm_stored(transfer, &ids)?
                }
                SyncAction::Apply { head, .. } => return Ok((*head, retention)),
                _ => {
                    return Err(
                        StoreError::InvalidFormat("unexpected Siphon transfer action").into(),
                    );
                }
            });
        } else if let Some(frame) = session.poll_frame() {
            match frame {
                SyncFrame::Fetch { transfer, .. } => {
                    actions.extend(session.handle_frame(SyncFrame::Start {
                        transfer,
                        plan: TransferPlan::Merkle { commit: None },
                    })?);
                }
                SyncFrame::Want { transfer, chunks } => {
                    for requests in chunks.chunks(BATCH_SIZE) {
                        let ids: Vec<_> = requests.iter().map(|request| request.id).collect();
                        let values = fetch_missing(&ids).await?;
                        if values.len() != ids.len() {
                            return Err(
                                StoreError::InvalidFormat("invalid peer chunk batch").into()
                            );
                        }
                        let mut accepted = Vec::new();
                        let mut oversized = Vec::new();
                        for (request, wire) in requests.iter().zip(values) {
                            let wire = wire.ok_or(StoreError::MissingChunk(request.id))?;
                            if wire.len() > request.bytes as usize {
                                oversized.push(siphon_sync::ChunkBytes {
                                    id: request.id,
                                    bytes: wire
                                        .len()
                                        .try_into()
                                        .map_err(|_| StoreError::Overflow)?,
                                });
                            } else {
                                accepted.push(WireChunk {
                                    id: request.id,
                                    wire,
                                });
                            }
                        }
                        if !accepted.is_empty() {
                            actions.extend(session.handle_frame(SyncFrame::Chunks {
                                transfer,
                                chunks: accepted,
                            })?);
                        }
                        if !oversized.is_empty() {
                            actions.extend(session.handle_frame(SyncFrame::ChunkSizes {
                                transfer,
                                chunks: oversized,
                            })?);
                        }
                    }
                }
                _ => {
                    return Err(
                        StoreError::InvalidFormat("unexpected Siphon transfer frame").into(),
                    );
                }
            }
        } else {
            return Err(StoreError::InvalidFormat("incomplete Siphon transfer").into());
        }
    }
}

pub(crate) struct HubBlobAccess<'a, S> {
    local: &'a S,
    hub: &'a HubSession,
    reader: TieredStore<S, HubReadStore<'a>>,
}

impl<'a, S: ChunkStore + Clone> HubBlobAccess<'a, S> {
    pub(crate) fn new(local: &'a S, hub: &'a HubSession) -> Self {
        Self {
            local,
            hub,
            reader: TieredStore::new(local.clone(), HubReadStore(hub)),
        }
    }

    pub(super) fn chunks(&self) -> &impl ChunkStore {
        &self.reader
    }

    pub(crate) async fn upload_blob(&self, cap: &BlobCap, crypto: &ChunkCrypto) -> Result<()> {
        let ids: Vec<_> = BlobStore::new(&self.reader, crypto)
            .reachable_ids(cap)
            .await?
            .into_iter()
            .collect();
        let _pin = self.local.pin_batch(&ids).await?;
        // Resolve lazy blocks retained by an already-published capability.
        self.hub.upload(&self.reader, &ids).await
    }

    pub(crate) async fn read_blob_range(
        &self,
        cap: &BlobCap,
        crypto: &ChunkCrypto,
        offset: u64,
        len: usize,
    ) -> Result<Bytes> {
        Ok(BlobStore::new(&self.reader, crypto)
            .read_range(cap, offset, len)
            .await?)
    }
}

struct HubReadStore<'a>(&'a HubSession);

impl ChunkStore for HubReadStore<'_> {
    async fn get_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<Option<Bytes>>> {
        self.0.chunks(ids).await
    }

    async fn has_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<bool>> {
        Ok(self
            .0
            .chunks(ids)
            .await?
            .iter()
            .map(Option::is_some)
            .collect())
    }

    async fn put_batch(&self, _: &[(ChunkId, Bytes)], _: Durability) -> siphon_store::Result<()> {
        Err(StoreError::ReadOnly)
    }

    async fn delete_batch(&self, _: &[ChunkId]) -> siphon_store::Result<()> {
        Err(StoreError::ReadOnly)
    }
}

struct BorrowedMembership<'a, M>(&'a M);

impl<M: AuthVerifier> AuthVerifier for BorrowedMembership<'_, M> {
    fn verify_head(
        &self,
        scope: ScopeId,
        head: &SignedRefHead,
        permission: Permission,
    ) -> std::result::Result<VerifiedActor, AuthError> {
        self.0.verify_head(scope, head, permission)
    }

    fn verify_request(
        &self,
        scope: ScopeId,
        request: &SignedRequest,
        permission: Permission,
        now_ms: u64,
        max_skew_ms: u64,
    ) -> std::result::Result<VerifiedActor, AuthError> {
        self.0
            .verify_request(scope, request, permission, now_ms, max_skew_ms)
    }
}

impl<M: ScopeKeyResolver> ScopeKeyResolver for BorrowedMembership<'_, M> {
    fn resolve_scope_key(
        &self,
        scope: ScopeId,
        epoch: u32,
    ) -> std::result::Result<ScopeKey, KeyError> {
        self.0.resolve_scope_key(scope, epoch)
    }
}
