use async_lock::RwLock;
use bytes::{Buf, BufMut, Bytes, BytesMut};
#[cfg(not(target_arch = "wasm32"))]
use ed25519_dalek::SigningKey;
use siphon_db::sync::{MAX_SYNC_FRAME_LEN, SyncFrame, TransferId, TransferPlan, WireChunk};
use siphon_store::{
    AuthVerifier, AuthorizedRefStore, CasOutcome, ChunkId, ChunkStore, CipherSuite, DeviceId,
    DeviceRoster, Durability, Permission, RefHash, RefStore, ScopeId, SignedRefHead, StoreError,
};
#[cfg(not(target_arch = "wasm32"))]
use siphon_store::{HlcTimestamp, Lease};

use crate::{EdgeError, Result};

pub(crate) const MAX_MESSAGE: usize = MAX_SYNC_FRAME_LEN + 4096;
const MAX_CLOCK_SKEW_MS: u64 = 60_000;
const REQUEST_DOMAIN: &str = "octoii/v2/hub-request";
// Siphon v0.0.3 seals a 64-byte ChunkCap with a 12-byte nonce and a 16-byte tag.
const SEALED_COMMIT_CAP_LEN: usize = 92;

#[derive(Clone)]
#[cfg(not(target_arch = "wasm32"))]
pub struct HubCredential {
    signer: SigningKey,
    roster: Option<ChunkId>,
    key_epoch: u32,
}

#[cfg(not(target_arch = "wasm32"))]
impl HubCredential {
    pub fn new(signer: SigningKey, roster: Option<ChunkId>, key_epoch: u32) -> Self {
        Self {
            signer,
            roster,
            key_epoch,
        }
    }

    pub(crate) fn encode(&self, scope: ScopeId, body: Bytes, now_ms: u64) -> Result<Bytes> {
        let writer = DeviceId(self.signer.verifying_key().to_bytes());
        let time = HlcTimestamp {
            physical_ms: now_ms,
            logical: 0,
            node_id: 0,
        };
        let mut proof = SignedRefHead {
            version: SignedRefHead::VERSION,
            kind: siphon_store::RefHeadKind::Canonical,
            scope_id: scope,
            epoch: 0,
            seq: 0,
            key_epoch: self.key_epoch,
            auth_ref: self.roster,
            hlc: time,
            // The expired lease makes the proof ineligible for any RefStore CAS.
            lease: Some(Lease {
                owner: writer,
                epoch: 0,
                expires_at: time,
            }),
            parents: Default::default(),
            commit_cap_enc: request_digest(&body).to_vec(),
            writer,
            signature: [0; 64],
        };
        proof.sign(&self.signer)?;
        let proof = proof.encode()?;
        let mut message = BytesMut::with_capacity(3 + proof.len() + body.len());
        message.put_u8(1);
        message.put_u16(proof.len().try_into().map_err(|_| EdgeError::Oversized)?);
        message.extend_from_slice(&proof);
        message.extend_from_slice(&body);
        Ok(message.freeze())
    }
}

fn request_digest(body: &[u8]) -> [u8; 32] {
    blake3::derive_key(REQUEST_DOMAIN, body)
}

/// A keyless relay over Siphon's ciphertext store and authorized ref CAS.
///
/// Connections supply a signed scope request each time. Refs are authorized
/// per scope. The Siphon chunk store has a global namespace of opaque
/// ciphertext addresses, so a device with an authorized scope request and a
/// known chunk ID can download that ciphertext. The relay cannot verify which
/// encrypted graph owns an address. Devices need the chunk capability and
/// scope key to open it. Deploy separate chunk stores for separate tenants
/// when ciphertext address visibility also needs isolation.
///
/// The caller supplies Unix time in milliseconds for native services and
/// Durable Objects.
pub struct SyncHubHandler<S, A> {
    store: AuthorizedRefStore<S, A>,
    install_roster: Option<fn(&A, DeviceRoster) -> Result<()>>,
    membership: RwLock<()>,
}

impl<S, A> SyncHubHandler<S, A> {
    pub fn new(store: S, auth: A) -> Self {
        Self {
            store: AuthorizedRefStore { store, auth },
            install_roster: None,
            membership: RwLock::new(()),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<S> SyncHubHandler<S, crate::HubRosterVerifier> {
    /// Enable durable authority-signed roster updates.
    pub fn with_rosters(store: S, auth: crate::HubRosterVerifier) -> Self {
        Self {
            store: AuthorizedRefStore { store, auth },
            install_roster: Some(crate::HubRosterVerifier::install),
            membership: RwLock::new(()),
        }
    }
}

impl<S: ChunkStore + RefStore, A: AuthVerifier> SyncHubHandler<S, A> {
    /// Process a complete binary request, returning a complete binary response.
    pub async fn handle_bytes(&self, message: Bytes, now_ms: u64) -> Bytes {
        self.handle_with_clock(message, || Ok(now_ms)).await
    }

    pub(crate) async fn handle_with_clock(
        &self,
        message: Bytes,
        clock: impl Fn() -> Result<u64>,
    ) -> Bytes {
        encode_response(self.handle(message, &clock).await)
    }

    async fn handle(&self, mut message: Bytes, clock: &impl Fn() -> Result<u64>) -> Result<Bytes> {
        if message.len() > MAX_MESSAGE {
            return Err(EdgeError::Oversized);
        }
        match message.first().copied() {
            Some(1) if message.len() >= 3 => message.advance(1),
            Some(2) => {
                message.advance(1);
                return self.publish_roster(message).await;
            }
            _ => return Err(EdgeError::Protocol("invalid hub request header")),
        }
        let proof_len = message.get_u16() as usize;
        if proof_len >= message.len() || proof_len > 1024 {
            return Err(EdgeError::Protocol(
                "invalid hub authorization proof length",
            ));
        }
        let proof = SignedRefHead::decode(&message.split_to(proof_len))?;
        if proof.hlc.physical_ms.abs_diff(clock()?) > MAX_CLOCK_SKEW_MS
            || proof.commit_cap_enc != request_digest(&message)
        {
            return Err(EdgeError::Unauthorized);
        }
        let scope = proof.scope_id;
        let op = message.get_u8();
        let permission = match op {
            GET_HEAD | GET_BRANCH | FRAME | GET_CHUNK | HAS_CHUNKS | GET_REF_HISTORY => {
                Permission::Read
            }
            CAS_HEAD | CAS_BRANCH | PUT_CHUNK => Permission::Write,
            _ => return Err(EdgeError::Protocol("unknown hub operation")),
        };
        let _membership = self.membership.read().await;
        self.store
            .auth
            .verify_head(scope, &proof, permission)
            .map_err(|_| EdgeError::Unauthorized)?;

        match op {
            GET_HEAD if message.is_empty() => {
                let head = self.store.get_ref(scope).await?;
                Ok(head
                    .map(|head| head.encode())
                    .transpose()?
                    .unwrap_or_default()
                    .into())
            }
            CAS_HEAD => self.cas_head(scope, message, clock).await,
            GET_BRANCH => {
                let writer = DeviceId(
                    message
                        .as_ref()
                        .try_into()
                        .map_err(|_| EdgeError::Protocol("branch writer must be 32 bytes"))?,
                );
                Ok(self
                    .store
                    .get_branch_ref(scope, writer)
                    .await?
                    .map(|head| head.encode())
                    .transpose()?
                    .unwrap_or_default()
                    .into())
            }
            CAS_BRANCH => self.cas_branch(scope, proof.writer, message).await,
            GET_REF_HISTORY => self.history(scope, &message).await,
            FRAME => self.sync_frame(scope, SyncFrame::decode(message)?).await,
            PUT_CHUNK => {
                check_encrypted_chunk(&message)?;
                let id = ChunkId::of(&message);
                self.store
                    .store
                    .put_batch(&[(id, message)], Durability::FullSync)
                    .await?;
                Ok(Bytes::new())
            }
            GET_CHUNK => {
                let id = ChunkId(
                    message
                        .as_ref()
                        .try_into()
                        .map_err(|_| EdgeError::Protocol("invalid chunk address"))?,
                );
                let mut chunks = self.store.store.get_batch(&[id]).await?;
                if chunks.len() != 1 {
                    return Err(EdgeError::Protocol(
                        "chunk store returned an incorrect batch",
                    ));
                }
                Ok(chunks.pop().flatten().unwrap_or_default())
            }
            HAS_CHUNKS => {
                if !message.len().is_multiple_of(32) || message.len() > 128 * 32 {
                    return Err(EdgeError::Protocol("invalid chunk inventory"));
                }
                let ids: Vec<_> = message
                    .as_chunks::<32>()
                    .0
                    .iter()
                    .copied()
                    .map(ChunkId)
                    .collect();
                let present = self.store.store.has_batch(&ids).await?;
                Ok(present.into_iter().map(u8::from).collect::<Vec<_>>().into())
            }
            _ => Err(EdgeError::Protocol("unexpected hub operation payload")),
        }
    }

    async fn publish_roster(&self, bytes: Bytes) -> Result<Bytes> {
        let install = self.install_roster.ok_or(EdgeError::Unauthorized)?;
        let roster = DeviceRoster::decode(&bytes)
            .map_err(|_| EdgeError::Protocol("invalid signed roster"))?;
        let _membership = self.membership.write().await;
        install(&self.store.auth, roster)?;
        Ok(Bytes::new())
    }

    async fn cas_branch(&self, scope: ScopeId, writer: DeviceId, body: Bytes) -> Result<Bytes> {
        let (expected, head) = decode_cas(body)?;
        if head.writer != writer
            || head.scope_id != scope
            || head.commit_cap_enc.len() != SEALED_COMMIT_CAP_LEN
        {
            return Err(EdgeError::Unauthorized);
        }
        head.validate_detached()?;
        self.store
            .auth
            .verify_head(scope, &head, Permission::Write)
            .map_err(|_| EdgeError::Unauthorized)?;
        let encoded = Bytes::from(head.encode()?);
        self.store
            .store
            .put_batch(&[(ChunkId::of(&encoded), encoded)], Durability::FullSync)
            .await?;
        match self
            .store
            .cas_branch_ref(scope, expected, head, Durability::FullSync)
            .await?
        {
            CasOutcome::Committed(_) => Ok(Bytes::new()),
            CasOutcome::Conflict { .. } => Err(EdgeError::Conflict),
        }
    }

    async fn cas_head(
        &self,
        scope: ScopeId,
        body: Bytes,
        clock: &impl Fn() -> Result<u64>,
    ) -> Result<Bytes> {
        let (expected, head) = decode_cas(body)?;
        if head.commit_cap_enc.len() != SEALED_COMMIT_CAP_LEN {
            return Err(EdgeError::Protocol("invalid encrypted commit capability"));
        }
        self.store
            .auth
            .verify_head(scope, &head, Permission::Write)
            .map_err(|_| EdgeError::Unauthorized)?;
        let current = self.store.get_ref(scope).await?;
        if current.as_ref().map(SignedRefHead::hash).transpose()? != expected {
            return Err(EdgeError::Conflict);
        }
        if let Some(current) = &current {
            if current.lease.is_some() && !head.parents.contains(&current.hash()?) {
                return Err(EdgeError::Conflict);
            }
            // Preserve only previously accepted heads. The current head stays
            // readable as the latest ref until this history write is durable.
            let encoded = Bytes::from(current.encode()?);
            self.store
                .store
                .put_batch(&[(ChunkId::of(&encoded), encoded)], Durability::FullSync)
                .await?;
        }
        let now_ms = clock()?;
        if let Some(current) = &current
            && let Some(lease) = current.lease
            && (head.epoch == current.epoch && now_ms >= lease.expires_at.physical_ms
                || head.epoch > current.epoch && now_ms < lease.expires_at.physical_ms)
        {
            return Err(StoreError::EpochFenced.into());
        }
        if expected.is_some()
            && head
                .lease
                .is_some_and(|lease| now_ms >= lease.expires_at.physical_ms)
        {
            return Err(StoreError::EpochFenced.into());
        }
        match self
            .store
            .cas_ref(scope, expected, head, Durability::FullSync)
            .await?
        {
            CasOutcome::Committed(_) => Ok(Bytes::new()),
            CasOutcome::Conflict { .. } => Err(EdgeError::Conflict),
        }
    }

    async fn history(&self, scope: ScopeId, hash: &[u8]) -> Result<Bytes> {
        let id = ChunkId(
            hash.try_into()
                .map_err(|_| EdgeError::Protocol("invalid ref history address"))?,
        );
        let mut chunks = self.store.store.get_batch(&[id]).await?;
        if chunks.len() != 1 {
            return Err(EdgeError::Protocol("invalid ref history batch"));
        }
        let Some(encoded) = chunks.pop().flatten() else {
            return Ok(Bytes::new());
        };
        if ChunkId::of(&encoded) != id {
            return Err(StoreError::IntegrityMismatch.into());
        }
        let head = SignedRefHead::decode(&encoded)?;
        if head.scope_id != scope {
            return Err(EdgeError::Unauthorized);
        }
        Ok(encoded)
    }

    async fn sync_frame(&self, scope: ScopeId, frame: SyncFrame) -> Result<Bytes> {
        let transfer = match &frame {
            SyncFrame::Fetch { transfer, .. } | SyncFrame::Want { transfer, .. } => *transfer,
            SyncFrame::HeadWant(transfer) => *transfer,
            _ => {
                return Err(EdgeError::Protocol(
                    "hub expects a head or ciphertext request",
                ));
            }
        };
        let head = self.current_head(scope, transfer).await?;
        let response = match frame {
            SyncFrame::HeadWant(_) => SyncFrame::Head {
                transfer,
                head: head.encode()?.into(),
            },
            // The keys live on the endpoint, which drives the authenticated graph walk.
            SyncFrame::Fetch { .. } => SyncFrame::Start {
                transfer,
                plan: TransferPlan::Merkle { commit: None },
            },
            SyncFrame::Want { ids, .. } => {
                let values = self.store.store.get_batch(&ids).await?;
                if values.len() != ids.len() {
                    return Err(EdgeError::Protocol(
                        "chunk store returned an incorrect batch",
                    ));
                }
                let chunks = ids
                    .into_iter()
                    .zip(values)
                    .map(|(id, wire)| {
                        let wire = wire.ok_or(StoreError::MissingChunk(id))?;
                        Ok(WireChunk { id, wire })
                    })
                    .collect::<Result<Vec<_>>>()?;
                SyncFrame::Chunks { transfer, chunks }
            }
            _ => unreachable!("frame kind was checked"),
        };
        Ok(response.encode()?)
    }

    async fn current_head(&self, scope: ScopeId, transfer: TransferId) -> Result<SignedRefHead> {
        if scope != transfer.scope {
            return Err(EdgeError::Unauthorized);
        }
        if let Some(head) = self.store.get_ref(scope).await?
            && head.hash()? == transfer.head
        {
            return Ok(head);
        }
        let encoded = self.history(scope, &transfer.head.0).await?;
        if encoded.is_empty() {
            return Err(EdgeError::Conflict);
        }
        let head = SignedRefHead::decode(&encoded)?;
        if head.hash()? != transfer.head {
            return Err(EdgeError::Conflict);
        }
        Ok(head)
    }
}

fn decode_cas(mut body: Bytes) -> Result<(Option<RefHash>, SignedRefHead)> {
    let expected = match body.first() {
        Some(0) => {
            body.advance(1);
            None
        }
        Some(1) if body.len() >= 33 => {
            body.advance(1);
            Some(RefHash(
                body.split_to(32)[..].try_into().expect("32-byte hash"),
            ))
        }
        _ => return Err(EdgeError::Protocol("invalid head CAS expectation")),
    };
    let head = SignedRefHead::decode(&body)?;
    Ok((expected, head))
}

// Siphon v0.0.3 wire chunks advertise their version and cipher suite before ciphertext.
pub(crate) fn check_encrypted_chunk(wire: &[u8]) -> Result<()> {
    let Some(&[1, suite]) = wire.first_chunk() else {
        return Err(EdgeError::Protocol("invalid Siphon ciphertext header"));
    };
    if CipherSuite::try_from(suite)? == CipherSuite::Plaintext {
        return Err(EdgeError::Protocol("keyless hub requires encrypted chunks"));
    }
    Ok(())
}

pub(crate) const GET_BRANCH: u8 = 7;
pub(crate) const CAS_BRANCH: u8 = 8;
pub(crate) const GET_HEAD: u8 = 0;
pub(crate) const CAS_HEAD: u8 = 1;
pub(crate) const FRAME: u8 = 2;
pub(crate) const PUT_CHUNK: u8 = 3;
pub(crate) const HAS_CHUNKS: u8 = 4;
pub(crate) const GET_CHUNK: u8 = 5;
pub(crate) const GET_REF_HISTORY: u8 = 6;

fn encode_response(result: Result<Bytes>) -> Bytes {
    let (status, body) = match result {
        Ok(body) => (0, body),
        Err(error) => {
            let code = match error {
                EdgeError::Unauthorized | EdgeError::Store(StoreError::Unauthorized) => 1,
                EdgeError::Conflict | EdgeError::Store(StoreError::RollbackAttack) => 2,
                EdgeError::Oversized => 3,
                EdgeError::Protocol(_)
                | EdgeError::Store(StoreError::InvalidFormat(_) | StoreError::IntegrityMismatch)
                | EdgeError::Database(siphon_db::DbError::Format(_)) => 4,
                EdgeError::Store(StoreError::EpochFenced) => 6,
                _ => 5,
            };
            (code, Bytes::new())
        }
    };
    let mut response = BytesMut::with_capacity(1 + body.len());
    response.put_u8(status);
    response.extend_from_slice(&body);
    response.freeze()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn decode_response(mut message: Bytes) -> Result<Bytes> {
    match message.first().copied() {
        Some(0) => {
            message.advance(1);
            Ok(message)
        }
        Some(1) => Err(EdgeError::Unauthorized),
        Some(2) => Err(EdgeError::Conflict),
        Some(3) => Err(EdgeError::Oversized),
        Some(4) => Err(EdgeError::Protocol("hub rejected request")),
        Some(5) => Err(EdgeError::PeerFailure),
        Some(6) => Err(StoreError::EpochFenced.into()),
        _ => Err(EdgeError::Protocol("invalid hub response status")),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use siphon_store::{MemStore, StaticMembership};

    use super::*;

    fn timestamp(physical_ms: u64) -> HlcTimestamp {
        HlcTimestamp {
            physical_ms,
            logical: 0,
            node_id: 0,
        }
    }

    #[tokio::test]
    async fn rejects_untrusted_expired_or_modified_requests() {
        let scope = ScopeId([1; 16]);
        let signer = SigningKey::from_bytes(&[2; 32]);
        let credential = HubCredential::new(signer.clone(), None, 0);
        let mut verifier = StaticMembership::new();
        verifier.set_permissions(
            scope,
            DeviceId(signer.verifying_key().to_bytes()),
            [Permission::Read],
        );
        let hub = SyncHubHandler::new(MemStore::new(), verifier);
        let now = 100_000;
        let request = credential
            .encode(scope, Bytes::from_static(&[GET_HEAD]), now)
            .unwrap();
        assert!(
            decode_response(hub.handle_bytes(request.clone(), now).await)
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            decode_response(
                hub.handle_bytes(request.clone(), now + MAX_CLOCK_SKEW_MS + 1)
                    .await
            ),
            Err(EdgeError::Unauthorized)
        ));
        let mut modified = request.to_vec();
        *modified.last_mut().unwrap() = PUT_CHUNK;
        assert!(matches!(
            decode_response(hub.handle_bytes(modified.into(), now).await),
            Err(EdgeError::Unauthorized)
        ));
        let other = HubCredential::new(SigningKey::from_bytes(&[3; 32]), None, 0);
        let request = other
            .encode(scope, Bytes::from_static(&[GET_HEAD]), now)
            .unwrap();
        assert!(matches!(
            decode_response(hub.handle_bytes(request, now).await),
            Err(EdgeError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn stale_owner_cannot_extend_a_lease_after_hub_expiry() {
        let scope = ScopeId([3; 16]);
        let signer = SigningKey::from_bytes(&[30; 32]);
        let writer = DeviceId(signer.verifying_key().to_bytes());
        let mut verifier = StaticMembership::new();
        verifier.set_permissions(scope, writer, [Permission::Write, Permission::AcquireLease]);
        let store = MemStore::new();
        let mut previous = SignedRefHead {
            version: SignedRefHead::VERSION,
            kind: siphon_store::RefHeadKind::Canonical,
            scope_id: scope,
            epoch: 1,
            seq: 0,
            key_epoch: 0,
            auth_ref: None,
            hlc: timestamp(100),
            lease: Some(Lease {
                owner: writer,
                epoch: 1,
                expires_at: timestamp(200),
            }),
            parents: Default::default(),
            commit_cap_enc: vec![1; SEALED_COMMIT_CAP_LEN],
            writer,
            signature: [0; 64],
        };
        previous.sign(&signer).unwrap();
        let hash = previous.hash().unwrap();
        store
            .cas_ref(scope, None, previous.clone(), Durability::FullSync)
            .await
            .unwrap();
        let hub = SyncHubHandler::new(store, verifier);
        let mut next = previous;
        next.seq += 1;
        next.hlc = timestamp(150);
        next.lease.as_mut().unwrap().expires_at = timestamp(300);
        next.parents.push(hash);
        next.sign(&signer).unwrap();
        let mut body = BytesMut::from(&[CAS_HEAD, 1][..]);
        body.extend_from_slice(&hash.0);
        body.extend_from_slice(&next.encode().unwrap());
        let request = HubCredential::new(signer, None, 0)
            .encode(scope, body.freeze(), 200)
            .unwrap();
        assert!(matches!(
            decode_response(hub.handle_bytes(request, 200).await),
            Err(EdgeError::Store(StoreError::EpochFenced))
        ));
        let kept = hub.store.get_ref(scope).await.unwrap().unwrap();
        assert_eq!(kept.hash().unwrap(), hash);
    }
}
