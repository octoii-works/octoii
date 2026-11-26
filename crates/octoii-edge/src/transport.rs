use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{Bytes, BytesMut};
use futures_util::{FutureExt, SinkExt, StreamExt};
use octoii_tunnel::{PeerAddr, Session, Tunnel};
use rand::RngCore;
use reqwest::Url;
use siphon_db::sync::{
    SyncAction, SyncFrame, SyncOptions, SyncPreference, SyncSession, TransferId,
};
use siphon_db::{BlobCap, DbError, MergePolicies, Scope, ScopeSnapshot, WorkPool};
use siphon_store::{
    AuthError, AuthVerifier, ChunkCrypto, ChunkId, ChunkPin, ChunkStore, CipherSuite, Codec,
    DeviceId, DeviceRoster, Durability, HlcTimestamp, KeyError, Padding, Permission, RefHash,
    RefStore, ScopeId, ScopeKey, ScopeKeyResolver, SignedRefHead, StoreError, VerifiedActor,
    WatermarkTracker,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite};

use crate::coordinated::replay_lease_history;
use crate::hub::{
    CAS_BRANCH, CAS_HEAD, FRAME, GET_BRANCH, GET_CHUNK, GET_HEAD, GET_REF_HISTORY, HAS_CHUNKS,
    MAX_MESSAGE, PUT_CHUNK, check_encrypted_chunk, decode_response,
};
use crate::tunnel::exchange_sync;
use crate::{EdgeError, HubCredential, Result, SYNC_ALPN};

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct EdgeSyncClient {
    endpoint: Endpoint,
}

#[derive(Clone)]
enum Endpoint {
    Http { client: reqwest::Client, url: Url },
    WebSocket(Url),
    Tcp(SocketAddr),
    Tunnel(Arc<TunnelEndpoint>),
}

struct TunnelEndpoint {
    tunnel: Arc<Tunnel>,
    peer: PeerAddr,
    session: Mutex<Option<Session>>,
}

impl TunnelEndpoint {
    async fn session(&self) -> Result<Session> {
        let mut cached = self.session.lock().await;
        if let Some(session) = &*cached
            && session.closed().now_or_never().is_none()
        {
            return Ok(session.clone());
        }
        let session = Box::pin(self.tunnel.connect(self.peer.clone(), SYNC_ALPN)).await?;
        *cached = Some(session.clone());
        Ok(session)
    }
}

enum Connection {
    Http { client: reqwest::Client, url: Url },
    WebSocket(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    Tcp(TcpStream),
    Tunnel(Session),
}

impl EdgeSyncClient {
    pub fn same_endpoint(&self, other: &Self) -> bool {
        match (&self.endpoint, &other.endpoint) {
            (Endpoint::Http { url: left, .. }, Endpoint::Http { url: right, .. })
            | (Endpoint::WebSocket(left), Endpoint::WebSocket(right)) => left == right,
            (Endpoint::Tcp(left), Endpoint::Tcp(right)) => left == right,
            (Endpoint::Tunnel(left), Endpoint::Tunnel(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    /// Use an HTTP(S) hub URL. Its path defaults to `/sync`.
    pub fn http(mut url: Url) -> Self {
        if url.path() == "/" {
            url.set_path("/sync");
        }
        Self {
            endpoint: Endpoint::Http {
                client: reqwest::Client::new(),
                url,
            },
        }
    }

    /// Use a WebSocket hub URL. Its path defaults to `/sync`.
    pub fn websocket(mut url: Url) -> Self {
        if url.path() == "/" {
            url.set_path("/sync");
        }
        Self {
            endpoint: Endpoint::WebSocket(url),
        }
    }

    pub fn tcp(address: SocketAddr) -> Self {
        Self {
            endpoint: Endpoint::Tcp(address),
        }
    }

    /// Use the signed sync protocol over a keyed peer tunnel.
    pub fn tunnel(tunnel: Arc<Tunnel>, peer: PeerAddr) -> Self {
        Self {
            endpoint: Endpoint::Tunnel(Arc::new(TunnelEndpoint {
                tunnel,
                peer,
                session: Mutex::new(None),
            })),
        }
    }

    pub fn is_tunnel(&self) -> bool {
        matches!(self.endpoint, Endpoint::Tunnel(_))
    }

    /// Obtain the shared peer session for path observation.
    pub async fn tunnel_session(&self) -> Result<Option<Session>> {
        let Endpoint::Tunnel(endpoint) = &self.endpoint else {
            return Ok(None);
        };
        with_timeout(CONNECT_TIMEOUT, endpoint.session())
            .await
            .map(Some)
    }

    /// Install the scope authority's signed roster on a provisioned hub.
    pub async fn publish_roster(&self, roster: &DeviceRoster) -> Result<()> {
        let encoded = roster
            .encode()
            .map_err(|_| EdgeError::Protocol("invalid signed roster"))?;
        let mut request = BytesMut::with_capacity(1 + encoded.len());
        request.extend_from_slice(&[2]);
        request.extend_from_slice(&encoded);
        decode_response(self.connect().await?.exchange(request.freeze()).await?)?;
        Ok(())
    }

    /// Open lazy blob access, with fetched ciphertext retained by the local store.
    pub async fn blob_access<'a, S: ChunkStore + Clone>(
        &self,
        scope: ScopeId,
        credential: &'a HubCredential,
        local: &'a S,
    ) -> Result<crate::HubBlobAccess<'a, S>> {
        let hub = self.hub(scope, credential).await?;
        Ok(crate::HubBlobAccess::new(local, hub))
    }

    pub(crate) async fn hub<'a>(
        &self,
        scope: ScopeId,
        credential: &'a HubCredential,
    ) -> Result<ConnectedHub<'a>> {
        Ok(ConnectedHub {
            connection: self.connect().await?,
            scope,
            credential,
        })
    }

    async fn connect(&self) -> Result<Connection> {
        with_timeout(CONNECT_TIMEOUT, async {
            match &self.endpoint {
                Endpoint::Http { client, url } => Ok(Connection::Http {
                    client: client.clone(),
                    url: url.clone(),
                }),
                Endpoint::WebSocket(url) => {
                    let config = tungstenite::protocol::WebSocketConfig::default()
                        .max_message_size(Some(MAX_MESSAGE))
                        .max_frame_size(Some(MAX_MESSAGE));
                    let (socket, _) = tokio_tungstenite::connect_async_with_config(
                        url.as_str(),
                        Some(config),
                        false,
                    )
                    .await
                    .map_err(Box::new)?;
                    Ok(Connection::WebSocket(Box::new(socket)))
                }
                Endpoint::Tcp(address) => {
                    let socket = TcpStream::connect(address).await?;
                    socket.set_nodelay(true)?;
                    Ok(Connection::Tcp(socket))
                }
                Endpoint::Tunnel(endpoint) => Ok(Connection::Tunnel(endpoint.session().await?)),
            }
        })
        .await
    }

    /// Fetch the hub's signed head, verify its graph locally, reconcile it via
    /// Siphon, and publish any newer local result with a durable hub CAS.
    pub async fn sync_scope<C, R, A, K, W>(
        &self,
        scope: &Scope<C, R, A, K, W>,
        credential: &HubCredential,
        membership: (&A, &K),
        merge_at: HlcTimestamp,
        policies: &MergePolicies,
    ) -> Result<()>
    where
        C: ChunkStore + Clone,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
        W: WorkPool,
    {
        self.sync_scope_with_blobs(
            scope,
            credential,
            membership,
            merge_at,
            policies,
            async |_| Ok(Vec::new()),
        )
        .await
    }

    /// Sync a scope and publish blobs referenced by the exact outgoing snapshot.
    /// The caller identifies product-level BlobCaps using Siphon's snapshot.
    pub async fn sync_scope_with_blobs<C, R, A, K, W>(
        &self,
        scope: &Scope<C, R, A, K, W>,
        credential: &HubCredential,
        membership: (&A, &K),
        mut merge_at: HlcTimestamp,
        policies: &MergePolicies,
        blobs: impl AsyncFnOnce(&ScopeSnapshot) -> Result<Vec<BlobCap>>,
    ) -> Result<()>
    where
        C: ChunkStore + Clone,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
        W: WorkPool,
    {
        let mut hub = self.hub(scope.id(), credential).await?;
        let remote = hub.head().await?;
        let remote_hash = remote.as_ref().map(SignedRefHead::hash).transpose()?;
        let local = scope.reader().snapshot().await?;
        if local.ref_hash() == remote_hash {
            return Ok(());
        }
        if let Some(head) = remote {
            if let Some(local) = local.head()
                && merge_at <= local.hlc
            {
                merge_at.observe(local.hlc, merge_at.physical_ms)?;
            }
            if merge_at <= head.hlc {
                merge_at.observe(head.hlc, merge_at.physical_ms)?;
            }
            let (verified, _pin) = hub
                .receive(scope.reader().chunks(), membership, head)
                .await?;
            match scope
                .merge_head(verified.clone(), merge_at, policies, Durability::FullSync)
                .await
            {
                Err(DbError::Store(StoreError::EpochFenced)) if local.head().is_some() => {
                    replay_lease_history(
                        scope,
                        &mut hub,
                        local.head().expect("verified local head"),
                        &verified,
                    )
                    .await?;
                }
                outcome => {
                    outcome?;
                }
            }
        }
        let local = scope.reader().snapshot().await?;
        if local.ref_hash() == remote_hash {
            return Ok(());
        }
        let head = local
            .head()
            .ok_or(EdgeError::Protocol("scope head vanished"))?;
        let ids: Vec<_> = scope
            .reader()
            .reachable_ids(&local, usize::MAX)
            .await?
            .into_iter()
            .collect();
        let _pin = scope.reader().chunks().pin_batch(&ids).await?;
        let blob_caps = blobs(&local).await?;
        if !blob_caps.is_empty() {
            let access = self
                .blob_access(scope.id(), credential, scope.reader().chunks())
                .await?;
            for cap in blob_caps {
                upload_retained_blob(&access, &cap, &local, scope.id(), membership.1).await?;
            }
        }
        hub.upload(scope.reader().chunks(), &ids).await?;
        hub.cas(remote_hash, head).await
    }
    /// Upload the local signer's detached proposal without modifying the hub lease.
    pub async fn publish_proposal<C, R, A, K, W>(
        &self,
        scope: &Scope<C, R, A, K, W>,
        credential: &HubCredential,
        keys: &K,
        blobs: impl AsyncFnOnce(&ScopeSnapshot) -> Result<Vec<BlobCap>>,
    ) -> Result<()>
    where
        C: ChunkStore + Clone,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
        W: WorkPool,
    {
        let proposal = scope.reader().snapshot_non_fenced(scope.writer()).await?;
        let Some(head) = proposal.head().filter(|h| h.is_detached()) else {
            return Ok(());
        };
        let mut hub = self.hub(scope.id(), credential).await?;
        let previous = hub.branch(scope.writer()).await?;
        if previous.as_ref().map(SignedRefHead::hash).transpose()? == Some(head.hash()?) {
            return Ok(());
        }
        let ids = scope
            .reader()
            .reachable_ids(&proposal, usize::MAX)
            .await?
            .into_iter()
            .collect::<Vec<_>>();
        let _pin = scope.reader().chunks().pin_batch(&ids).await?;
        let access = self
            .blob_access(scope.id(), credential, scope.reader().chunks())
            .await?;
        for cap in blobs(&proposal).await? {
            upload_retained_blob(&access, &cap, &proposal, scope.id(), keys).await?;
        }
        hub.upload(scope.reader().chunks(), &ids).await?;
        hub.publish_branch(
            previous.as_ref().map(SignedRefHead::hash).transpose()?,
            head,
        )
        .await
    }

    /// Only a current lease holder can incorporate authenticated branch proposals.
    pub async fn merge_proposals<C, R, A, K, W>(
        &self,
        scope: &Scope<C, R, A, K, W>,
        credential: &HubCredential,
        membership: (&A, &K),
        writers: &[DeviceId],
        mut at: HlcTimestamp,
        policies: &MergePolicies,
    ) -> Result<usize>
    where
        C: ChunkStore + Clone,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
        W: WorkPool,
    {
        let mut hub = self.hub(scope.id(), credential).await?;
        let mut merged = 0;
        for writer in writers {
            let Some(head) = hub.branch(*writer).await? else {
                continue;
            };
            let current = scope.reader().snapshot().await?;
            if !current
                .head()
                .and_then(|h| h.lease)
                .is_some_and(|lease| lease.owner == scope.writer() && at < lease.expires_at)
            {
                break;
            }
            let (verified, _pin) = hub
                .receive(scope.reader().chunks(), membership, head)
                .await?;
            if let Some(previous) = current.head() {
                at.observe(previous.hlc, at.physical_ms)?;
            }
            at.observe(verified.hlc, at.physical_ms)?;
            if scope
                .merge_head(verified, at, policies, Durability::FullSync)
                .await?
                .is_some()
            {
                merged += 1;
            }
        }
        Ok(merged)
    }

    /// Inspect signed proposals against Siphon's verified commit ancestry.
    pub async fn has_unmerged_proposals<C, R, A, K, W>(
        &self,
        scope: &Scope<C, R, A, K, W>,
        credential: &HubCredential,
        membership: (&A, &K),
        writers: &[DeviceId],
    ) -> Result<bool>
    where
        C: ChunkStore + Clone,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
        W: WorkPool,
    {
        let reader = scope.reader();
        let local = reader.snapshot().await?;
        let mut hub = self.hub(scope.id(), credential).await?;
        for writer in writers {
            let Some(head) = hub.branch(*writer).await? else {
                continue;
            };
            let unmerged = async |head| {
                let proposal = reader.snapshot_at(Some(head)).await?;
                Ok::<_, DbError>(
                    reader.lowest_common_ancestor(&local, &proposal).await?
                        != proposal.commit_cap(),
                )
            };
            let pending = match unmerged(head.clone()).await {
                Err(DbError::Store(StoreError::MissingChunk(_))) => {
                    let (verified, _pin) = hub.receive(reader.chunks(), membership, head).await?;
                    unmerged(verified).await?
                }
                result => result?,
            };
            if pending {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

async fn upload_retained_blob<S: ChunkStore + Clone>(
    access: &crate::HubBlobAccess<'_, S>,
    cap: &BlobCap,
    local: &ScopeSnapshot,
    scope: ScopeId,
    keys: &impl ScopeKeyResolver,
) -> Result<()> {
    let mismatch = |error: &EdgeError| {
        matches!(
            error,
            EdgeError::Database(siphon_db::DbError::Store(
                StoreError::DecryptionFailed | StoreError::IntegrityMismatch
            ))
        )
    };
    let latest = match access.upload_blob(cap, local.crypto()).await {
        Err(error) if mismatch(&error) => error,
        outcome => return outcome,
    };
    let current = local.head().map_or(0, |head| head.key_epoch);
    for epoch in (0..current).rev() {
        let Ok(key) = keys.resolve_scope_key(scope, epoch) else {
            continue;
        };
        let crypto = ChunkCrypto::new(
            scope,
            epoch,
            &key,
            CipherSuite::default(),
            Codec::None,
            Padding::None,
        );
        match access.upload_blob(cap, &crypto).await {
            Err(error) if mismatch(&error) => {}
            outcome => return outcome,
        }
    }
    Err(latest)
}

impl ConnectedHub<'_> {
    pub(crate) async fn cas(
        &mut self,
        expected: Option<RefHash>,
        head: &SignedRefHead,
    ) -> Result<()> {
        self.request(CAS_HEAD, encode_cas(expected, head)?).await?;
        Ok(())
    }

    async fn branch(&mut self, writer: DeviceId) -> Result<Option<SignedRefHead>> {
        let encoded = self
            .request(GET_BRANCH, Bytes::copy_from_slice(&writer.0))
            .await?;
        self.decode_head(&encoded)
    }
    async fn publish_branch(
        &mut self,
        expected: Option<RefHash>,
        head: &SignedRefHead,
    ) -> Result<()> {
        self.request(CAS_BRANCH, encode_cas(expected, head)?)
            .await?;
        Ok(())
    }

    pub(crate) async fn head(&mut self) -> Result<Option<SignedRefHead>> {
        let encoded = self.request(GET_HEAD, Bytes::new()).await?;
        self.decode_head(&encoded)
    }

    pub(crate) async fn historical_head(&mut self, hash: RefHash) -> Result<Option<SignedRefHead>> {
        let encoded = self
            .request(GET_REF_HISTORY, Bytes::copy_from_slice(&hash.0))
            .await?;
        if !encoded.is_empty() && ChunkId::of(&encoded).0 != hash.0 {
            return Err(StoreError::IntegrityMismatch.into());
        }
        self.decode_head(&encoded)
    }

    fn decode_head(&self, encoded: &[u8]) -> Result<Option<SignedRefHead>> {
        if encoded.is_empty() {
            return Ok(None);
        }
        let head = SignedRefHead::decode(encoded)?;
        if head.scope_id != self.scope {
            return Err(StoreError::Unauthorized.into());
        }
        Ok(Some(head))
    }
}

fn encode_cas(expected: Option<RefHash>, head: &SignedRefHead) -> Result<Bytes> {
    let mut payload = BytesMut::new();
    payload.extend_from_slice(&[u8::from(expected.is_some())]);
    if let Some(hash) = expected {
        payload.extend_from_slice(&hash.0);
    }
    payload.extend_from_slice(&head.encode()?);
    Ok(payload.freeze())
}

pub(crate) struct ConnectedHub<'a> {
    connection: Connection,
    scope: ScopeId,
    credential: &'a HubCredential,
}

impl ConnectedHub<'_> {
    async fn request(&mut self, op: u8, payload: Bytes) -> Result<Bytes> {
        let mut body = BytesMut::with_capacity(1 + payload.len());
        body.extend_from_slice(&[op]);
        body.extend_from_slice(&payload);
        let request = self
            .credential
            .encode(self.scope, body.freeze(), unix_millis()?)?;
        decode_response(self.connection.exchange(request).await?)
    }

    async fn frame(&mut self, frame: SyncFrame) -> Result<SyncFrame> {
        let response = self.request(FRAME, frame.encode()?).await?;
        Ok(SyncFrame::decode(response)?)
    }

    pub(crate) async fn chunk(&mut self, id: ChunkId) -> Result<Option<Bytes>> {
        let wire = self
            .request(GET_CHUNK, Bytes::copy_from_slice(&id.0))
            .await?;
        if wire.is_empty() {
            return Ok(None);
        }
        check_encrypted_chunk(&wire)?;
        if ChunkId::of(&wire) != id {
            return Err(StoreError::IntegrityMismatch.into());
        }
        Ok(Some(wire))
    }

    pub(crate) async fn inventory(&mut self, ids: &[ChunkId]) -> Result<Vec<bool>> {
        let mut found = Vec::with_capacity(ids.len());
        for batch in ids.chunks(128) {
            let mut payload = BytesMut::with_capacity(batch.len() * 32);
            for id in batch {
                payload.extend_from_slice(&id.0);
            }
            let present = self.request(HAS_CHUNKS, payload.freeze()).await?;
            if present.len() != batch.len() || present.iter().any(|entry| *entry > 1) {
                return Err(EdgeError::Protocol("invalid hub inventory response"));
            }
            found.extend(present.iter().map(|value| *value == 1));
        }
        Ok(found)
    }

    pub(crate) async fn upload(&mut self, store: &impl ChunkStore, ids: &[ChunkId]) -> Result<()> {
        let present = self.inventory(ids).await?;
        for (&id, found) in ids.iter().zip(present) {
            if !found {
                let wire = store
                    .get_batch(&[id])
                    .await?
                    .into_iter()
                    .next()
                    .flatten()
                    .ok_or(StoreError::MissingChunk(id))?;
                check_encrypted_chunk(&wire)?;
                if ChunkId::of(&wire) != id {
                    return Err(StoreError::IntegrityMismatch.into());
                }
                self.request(PUT_CHUNK, wire).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn receive(
        &mut self,
        store: &impl ChunkStore,
        (auth, keys): (&impl AuthVerifier, &impl ScopeKeyResolver),
        head: SignedRefHead,
    ) -> Result<(SignedRefHead, ChunkPin)> {
        let mut relay_salt = [0; 32];
        rand::rngs::OsRng.fill_bytes(&mut relay_salt);
        let mut session = SyncSession::new(
            BorrowedMembership(auth),
            BorrowedMembership(keys),
            WatermarkTracker::new(),
            [],
            SyncOptions {
                preference: SyncPreference::Merkle,
                suite: CipherSuite::default(),
                codec: Codec::None,
                padding: Padding::None,
                relay_salt,
            },
        )?;
        // The current remote ref is merely an offer. Siphon verifies the
        // signature, opens the capability, verifies dependencies, and stages them.
        let transfer = TransferId {
            scope: self.scope,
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
                            return Err(EdgeError::Protocol("invalid local chunk batch"));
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
                    SyncAction::Apply { head, .. } => {
                        return Ok((*head, retention));
                    }
                    _ => {
                        return Err(EdgeError::Protocol(
                            "unexpected action in keyless Merkle transfer",
                        ));
                    }
                });
            } else if let Some(frame) = session.poll_frame() {
                match frame {
                    // One chunk can approach the frame limit. Preserve Siphon's
                    // Want bookkeeping while giving each reply an independent limit.
                    SyncFrame::Want { transfer, ids } => {
                        for id in ids {
                            let response = self
                                .frame(SyncFrame::Want {
                                    transfer,
                                    ids: vec![id],
                                })
                                .await?;
                            actions.extend(session.handle_frame(response)?);
                        }
                    }
                    frame => {
                        let response = self.frame(frame).await?;
                        actions.extend(session.handle_frame(response)?);
                    }
                }
            } else {
                return Err(EdgeError::Protocol("incomplete Siphon transfer"));
            }
        }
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

impl Connection {
    async fn exchange(&mut self, message: Bytes) -> Result<Bytes> {
        if message.len() > MAX_MESSAGE {
            return Err(EdgeError::Oversized);
        }
        with_timeout(REQUEST_TIMEOUT, async {
            match self {
                Self::Http { client, url } => {
                    let response = client
                        .post(url.clone())
                        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                        .body(message)
                        .send()
                        .await?
                        .error_for_status()?;
                    if response
                        .content_length()
                        .is_some_and(|len| len > MAX_MESSAGE as u64)
                    {
                        return Err(EdgeError::Oversized);
                    }
                    let mut stream = response.bytes_stream();
                    let mut body = BytesMut::new();
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk?;
                        if chunk.len() > MAX_MESSAGE - body.len() {
                            return Err(EdgeError::Oversized);
                        }
                        body.extend_from_slice(&chunk);
                    }
                    Ok(body.freeze())
                }
                Self::WebSocket(socket) => {
                    socket
                        .send(tungstenite::Message::Binary(message))
                        .await
                        .map_err(Box::new)?;
                    while let Some(message) = socket.next().await {
                        match message.map_err(Box::new)? {
                            tungstenite::Message::Binary(bytes) => return Ok(bytes),
                            tungstenite::Message::Ping(_) | tungstenite::Message::Pong(_) => {}
                            _ => return Err(EdgeError::Protocol("unexpected WebSocket response")),
                        }
                    }
                    Err(EdgeError::Protocol("WebSocket closed before response"))
                }
                Self::Tcp(socket) => {
                    write_message(socket, message, MAX_MESSAGE).await?;
                    read_message(socket, MAX_MESSAGE)
                        .await?
                        .ok_or(EdgeError::Protocol("peer disconnected before response"))
                }
                Self::Tunnel(session) => exchange_sync(session, message).await,
            }
        })
        .await
    }
}

async fn write_message(
    stream: &mut (impl AsyncWrite + Unpin),
    message: Bytes,
    limit: usize,
) -> Result<()> {
    if message.len() > limit {
        return Err(EdgeError::Oversized);
    }
    stream
        .write_u32(message.len().try_into().map_err(|_| EdgeError::Oversized)?)
        .await?;
    stream.write_all(&message).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_message(
    stream: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<Option<Bytes>> {
    let mut header = [0_u8; 4];
    if stream.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    stream.read_exact(&mut header[1..]).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len > limit {
        return Err(EdgeError::Oversized);
    }
    let mut body = vec![0; len];
    stream.read_exact(&mut body).await?;
    Ok(Some(body.into()))
}

#[cfg(feature = "host")]
mod host {
    use super::*;
    use crate::SyncHubHandler;
    use axum::{
        Router,
        extract::{DefaultBodyLimit, State, WebSocketUpgrade, ws},
        routing::post,
    };
    use futures_util::stream::FuturesUnordered;
    use tokio::{
        net::TcpListener,
        sync::{mpsc, oneshot},
    };
    /// Listen for length-prefixed binary hub requests.
    pub async fn serve_sync_tcp<S: ChunkStore + RefStore, A: AuthVerifier>(
        listener: TcpListener,
        hub: &SyncHubHandler<S, A>,
    ) -> Result<()> {
        let mut connections = FuturesUnordered::new();
        loop {
            tokio::select! {
                stream = listener.accept(), if connections.len() < 128 => {
                    let (stream, _) = stream?;
                    connections.push(serve_tcp_connection(stream, hub));
                }
                _ = connections.next(), if !connections.is_empty() => {}
            }
        }
    }

    async fn serve_tcp_connection<S: ChunkStore + RefStore, A: AuthVerifier>(
        mut stream: TcpStream,
        hub: &SyncHubHandler<S, A>,
    ) -> Result<()> {
        stream.set_nodelay(true)?;
        while let Some(request) =
            with_timeout(REQUEST_TIMEOUT, read_message(&mut stream, MAX_MESSAGE)).await?
        {
            let body = hub.handle_with_clock(request, unix_millis).await;
            with_timeout(
                REQUEST_TIMEOUT,
                write_message(&mut stream, body, MAX_MESSAGE),
            )
            .await?;
        }
        Ok(())
    }

    type HubProxy = mpsc::Sender<(Bytes, oneshot::Sender<Bytes>)>;

    /// Serve binary HTTP POST and WebSocket requests at `/sync`.
    pub async fn serve_sync_http<S: ChunkStore + RefStore, A: AuthVerifier>(
        listener: TcpListener,
        hub: &SyncHubHandler<S, A>,
    ) -> Result<()> {
        let (send, mut recv) = mpsc::channel::<(Bytes, oneshot::Sender<Bytes>)>(32);
        let app = Router::new()
            .route("/sync", post(http_request).get(websocket_upgrade))
            .layer(DefaultBodyLimit::max(MAX_MESSAGE))
            .with_state(send);
        let server = axum::serve(listener, app).into_future();
        tokio::pin!(server);
        loop {
            tokio::select! {
                result = &mut server => return result.map_err(EdgeError::from),
                Some((request, response)) = recv.recv() => {
                    let body = hub.handle_with_clock(request, unix_millis).await;
                    let _ = response.send(body);
                }
            }
        }
    }

    async fn proxy_request(proxy: &HubProxy, bytes: Bytes) -> Option<Bytes> {
        let (send, recv) = oneshot::channel();
        proxy.send((bytes, send)).await.ok()?;
        recv.await.ok()
    }

    async fn http_request(
        State(proxy): State<HubProxy>,
        bytes: Bytes,
    ) -> std::result::Result<Bytes, axum::http::StatusCode> {
        proxy_request(&proxy, bytes)
            .await
            .ok_or(axum::http::StatusCode::SERVICE_UNAVAILABLE)
    }

    async fn websocket_upgrade(
        socket: WebSocketUpgrade,
        State(proxy): State<HubProxy>,
    ) -> axum::response::Response {
        socket
            .max_message_size(MAX_MESSAGE)
            .max_frame_size(MAX_MESSAGE)
            .on_upgrade(move |mut socket| async move {
                while let Some(Ok(message)) = socket.recv().await {
                    match message {
                        ws::Message::Binary(bytes) => {
                            let Some(bytes) = proxy_request(&proxy, bytes).await else {
                                break;
                            };
                            if socket.send(ws::Message::Binary(bytes)).await.is_err() {
                                break;
                            }
                        }
                        ws::Message::Ping(_) | ws::Message::Pong(_) => {}
                        _ => break,
                    }
                }
            })
    }
}
#[cfg(feature = "host")]
pub use host::{serve_sync_http, serve_sync_tcp};

pub(crate) async fn with_timeout<T>(
    timeout: Duration,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|error| EdgeError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, error)))?
}

pub(crate) fn unix_millis() -> Result<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(std::io::Error::other)?;
    elapsed
        .as_millis()
        .try_into()
        .map_err(|_| EdgeError::Protocol("clock out of range"))
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use std::sync::Arc;

    use ed25519_dalek::SigningKey;
    use rand::SeedableRng;
    use siphon_db::{BlobCap, BlobStore, InlineWorkPool, MergePolicy, ScopeConfig};
    use siphon_store::{DeviceId, EncryptedChunkAccess, MemStore, StaticMembership};

    use super::*;
    use crate::SyncHubHandler;
    use tokio::net::TcpListener;

    const SCOPE: ScopeId = ScopeId([51; 16]);
    const SECRET: &[u8] = b"private scope value";

    fn timestamp(ms: u64) -> HlcTimestamp {
        HlcTimestamp {
            physical_ms: ms,
            logical: 0,
            node_id: 0,
        }
    }

    fn replica(
        signer: SigningKey,
        membership: Arc<StaticMembership>,
    ) -> Scope<Arc<MemStore>, Arc<MemStore>, Arc<StaticMembership>, Arc<StaticMembership>> {
        let store = Arc::new(MemStore::new());
        let access = EncryptedChunkAccess::new(
            Arc::clone(&store),
            Arc::clone(&membership),
            CipherSuite::Aes256GcmSiv,
            Codec::None,
            Padding::None,
        );
        Scope::new(
            siphon_db::ScopeReader::new(
                access,
                store,
                membership,
                ScopeConfig::new(SCOPE),
                std::sync::Arc::new(siphon_db::NodeCache::default()),
            ),
            signer,
            InlineWorkPool,
        )
    }

    #[tokio::test]
    async fn encrypted_hub_round_trip_over_http_websocket_and_tcp() {
        let mac = SigningKey::from_bytes(&[101; 32]);
        let phone = SigningKey::from_bytes(&[102; 32]);
        let devices = [
            DeviceId(mac.verifying_key().to_bytes()),
            DeviceId(phone.verifying_key().to_bytes()),
        ];
        let mut verifier = StaticMembership::new();
        let mut membership = StaticMembership::new();
        for device in devices {
            verifier.set_permissions(SCOPE, device, [Permission::Read, Permission::Write]);
            membership.set_permissions(SCOPE, device, [Permission::Read, Permission::Write]);
        }
        membership.insert_scope_key(SCOPE, 0, ScopeKey([81; 32]));
        assert!(verifier.resolve_scope_key(SCOPE, 0).is_err());
        let membership = Arc::new(membership);
        let storage = Arc::new(MemStore::new());
        let hub = SyncHubHandler::new(Arc::clone(&storage), verifier);
        let local = tokio::task::LocalSet::new();
        local.run_until(async {
            let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let http_address = http.local_addr().unwrap();
            let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let tcp_address = tcp.local_addr().unwrap();
            let http_client = EdgeSyncClient::http(format!("http://{http_address}").parse().unwrap());
            let websocket = EdgeSyncClient::websocket(format!("ws://{http_address}").parse().unwrap());
            let tcp_client = EdgeSyncClient::tcp(tcp_address);
            let verify = async {
                let origin = replica(mac.clone(), Arc::clone(&membership));
                let mut tx = origin.begin().await.unwrap();
                tx.put("secret", SECRET);
                let mut blob = vec![0; 2 * 1024 * 1024];
                rand::rngs::StdRng::seed_from_u64(20).fill_bytes(&mut blob);
                let initial = origin.reader().snapshot().await.unwrap();
                let blobs = BlobStore::new(origin.reader().chunks(), initial.crypto());
                let (cap, pin) = blobs.write(blob.as_slice(), Durability::FullSync).await.unwrap().into_parts();
                tx.put("artifact", cap.encode().to_vec());
                tx.retain(pin);
                origin.commit(tx, timestamp(1), Durability::FullSync).await.unwrap();
                let mac = HubCredential::new(mac, None, 0);
                let phone_credential = HubCredential::new(phone.clone(), None, 0);
                let policies = MergePolicies::new(MergePolicy::LwwHlc);
                let blob_ids: Vec<_> = blobs.reachable_ids(&cap).await.unwrap().into_iter().collect();
                http_client.sync_scope_with_blobs(
                    &origin,
                    &mac,
                    (&membership, &membership),
                    timestamp(2),
                    &policies,
                    async |snapshot| {
                        let encoded = origin.reader().get(snapshot, b"artifact").await?.unwrap();
                        Ok(vec![BlobCap::decode(encoded.as_ref())?])
                    },
                ).await.unwrap();
                let snapshot = origin.reader().snapshot().await.unwrap();
                let ids: Vec<_> = origin.reader().reachable_ids(&snapshot, usize::MAX).await.unwrap().into_iter().collect();
                for ciphertext in storage.get_batch(&ids).await.unwrap() {
                    let ciphertext = ciphertext.unwrap();
                    check_encrypted_chunk(&ciphertext).unwrap();
                    assert!(!ciphertext.windows(SECRET.len()).any(|bytes| bytes == SECRET));
                }
                for client in [websocket, tcp_client] {
                    let destination = replica(phone.clone(), Arc::clone(&membership));
                    client.sync_scope(&destination, &phone_credential, (&membership, &membership), timestamp(3), &policies).await.unwrap();
                    let received = destination.reader().snapshot().await.unwrap();
                    assert_eq!(received.ref_hash(), snapshot.ref_hash());
                    assert_eq!(destination.reader().get(&received, b"secret").await.unwrap().unwrap().as_ref(), SECRET);
                    assert!(!destination.reader().chunks().has_batch(&[cap.id()]).await.unwrap()[0]);
                    let encoded = destination.reader().get(&received, b"artifact").await.unwrap().unwrap();
                    let received_cap = BlobCap::decode(encoded.as_ref()).unwrap();
                    let range = client.blob_access(SCOPE, &phone_credential, destination.reader().chunks()).await.unwrap()
                        .read_blob_range(&received_cap, received.crypto(), 200, 100).await.unwrap();
                    assert_eq!(range.as_ref(), &blob[200..300]);
                    assert!(destination.reader().chunks().has_batch(&blob_ids).await.unwrap().contains(&false));
                    let cached = BlobStore::new(destination.reader().chunks(), received.crypto())
                        .read_range(&received_cap, 200, 100).await.unwrap();
                    assert_eq!(range, cached);
                }
            };
            tokio::select! {
                result = serve_sync_http(http, &hub) => panic!("HTTP server stopped: {result:?}"),
                result = serve_sync_tcp(tcp, &hub) => panic!("TCP server stopped: {result:?}"),
                _ = verify => {},
            }
        }).await;
    }
}
