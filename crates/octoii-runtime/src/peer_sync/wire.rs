//! One control stream and one credit-bounded bulk stream per admitted scope.

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use futures_util::{StreamExt as _, future::BoxFuture, stream::FuturesUnordered};
use octoii_tunnel::{
    FramedStream, PeerAddr, ProtocolHandler, RecvStream, RouterBuilder, SendStream, Session,
    StreamPriority, Tunnel,
};
use rand::{RngCore as _, rngs::OsRng};
use siphon_store::{ChunkId, DeviceId, Permission, ScopeId, StoreError};
use tokio::sync::{Semaphore, mpsc, oneshot};

use super::{
    SYNC_ALPN, SYNC_BULK_ALPN,
    transfer::{Side, exchange_scope},
};
use crate::{Error, LocalProfile, Result};

const DEADLINE: Duration = Duration::from_secs(120);
const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
const MAX_ROUTES: usize = 3;
const MAX_PENDING: usize = 12;
const FRAGMENT_LEN: usize = 1024 * 1024;
const CONTROL_LIMIT: usize = 512 * 1024;
pub(super) const BULK_CREDIT: usize = 20 * 1024 * 1024;
// Leave room for the Siphon frame header and per-chunk addresses.
const BULK_LIMIT: usize = BULK_CREDIT + FRAGMENT_LEN;

type Halves = (SendStream, RecvStream);
type BulkRegistry = Arc<Mutex<HashMap<(DeviceId, ScopeGrant), oneshot::Sender<Halves>>>>;
static TRANSFERS: Semaphore = Semaphore::const_new(MAX_ROUTES);
static OUTBOUND_TRANSFERS: Semaphore = Semaphore::const_new(MAX_ROUTES);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ScopeGrant {
    scope: ScopeId,
    roster: ChunkId,
    nonce: [u8; 16],
}

impl ScopeGrant {
    const SIZE: usize = 64;

    fn new(profile: &LocalProfile, scope: ScopeId, peer: DeviceId) -> Result<Self> {
        let mut nonce = [0; 16];
        OsRng.fill_bytes(&mut nonce);
        Ok(Self {
            scope,
            roster: grant_roster(profile, scope, peer)?,
            nonce,
        })
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::SIZE {
            return Err(StoreError::InvalidFormat("invalid peer scope grant").into());
        }
        Ok(Self {
            scope: ScopeId(bytes[..16].try_into().unwrap()),
            roster: ChunkId(bytes[16..48].try_into().unwrap()),
            nonce: bytes[48..].try_into().unwrap(),
        })
    }

    fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..16].copy_from_slice(&self.scope.0);
        bytes[16..48].copy_from_slice(&self.roster.0);
        bytes[48..].copy_from_slice(&self.nonce);
        bytes
    }

    fn verify(self, profile: &LocalProfile, peer: DeviceId) -> Result<()> {
        if grant_roster(profile, self.scope, peer)? != self.roster {
            return Err(StoreError::Unauthorized.into());
        }
        Ok(())
    }
}

fn grant_roster(profile: &LocalProfile, scope: ScopeId, peer: DeviceId) -> Result<ChunkId> {
    let latest = profile
        .peer_roster_history(scope)?
        .pop()
        .ok_or(Error::MissingScopeRoster)?;
    for device in [profile.device_id(), peer] {
        if !latest
            .devices
            .get(&device)
            .is_some_and(|member| member.permissions.contains(&Permission::Read))
        {
            return Err(StoreError::Unauthorized.into());
        }
    }
    Ok(latest.id()?)
}

pub struct PeerSyncInbox {
    requests: mpsc::Receiver<IncomingScope>,
    bulk: BulkRegistry,
}

struct IncomingScope {
    peer: DeviceId,
    halves: Halves,
}

impl PeerSyncInbox {
    pub fn route(router: RouterBuilder) -> (RouterBuilder, Self) {
        let (requests, incoming) = mpsc::channel(MAX_PENDING);
        let bulk = BulkRegistry::default();
        let router = router
            .route(SYNC_ALPN, ControlHandler(requests))
            .route(SYNC_BULK_ALPN, BulkHandler(Arc::clone(&bulk)));
        (
            router,
            Self {
                requests: incoming,
                bulk,
            },
        )
    }

    pub async fn serve(mut self, profile: &LocalProfile) -> Result<()> {
        let mut pending = FuturesUnordered::new();
        loop {
            tokio::select! {
                request = self.requests.recv(), if pending.len() < MAX_PENDING => {
                    let Some(request) = request else { return Ok(()) };
                    pending.push(bounded(DEADLINE, Box::pin(accept_scope(profile, request, &self.bulk))));
                }
                result = pending.next(), if !pending.is_empty() => {
                    if let Some(Err(error)) = result {
                        tracing::debug!(%error, "peer scope sync ended");
                    }
                }
            }
        }
    }
}

struct ControlHandler(mpsc::Sender<IncomingScope>);

impl ProtocolHandler for ControlHandler {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let requests = self.0.clone();
        let peer = DeviceId(session.peer().to_bytes());
        Box::pin(async move {
            while let Ok(halves) = session.accept_bi().await {
                if requests.send(IncomingScope { peer, halves }).await.is_err() {
                    return;
                }
            }
        })
    }
}

struct BulkHandler(BulkRegistry);

impl ProtocolHandler for BulkHandler {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let bulk = Arc::clone(&self.0);
        let peer = DeviceId(session.peer().to_bytes());
        Box::pin(async move {
            let mut pending = FuturesUnordered::new();
            loop {
                tokio::select! {
                    incoming = session.accept_bi(), if pending.len() < MAX_PENDING => {
                        let Ok(halves) = incoming else { return };
                        pending.push(bounded(CONNECT_DEADLINE, accept_bulk(halves, peer, &bulk)));
                    }
                    _ = pending.next(), if !pending.is_empty() => {}
                }
            }
        })
    }
}

async fn accept_bulk(
    (send, mut recv): Halves,
    peer: DeviceId,
    registry: &BulkRegistry,
) -> Result<()> {
    let mut bytes = [0; ScopeGrant::SIZE];
    tokio::io::AsyncReadExt::read_exact(&mut recv, &mut bytes).await?;
    let grant = ScopeGrant::decode(&bytes)?;
    let reply = registry
        .lock()
        .map_err(|_| StoreError::Poisoned)?
        .remove(&(peer, grant))
        .ok_or(StoreError::Unauthorized)?;
    reply.send((send, recv)).map_err(|_| Error::RuntimeStopped)
}

struct BulkRegistration<'a> {
    registry: &'a BulkRegistry,
    peer: DeviceId,
    grant: ScopeGrant,
}

impl Drop for BulkRegistration<'_> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.registry.lock() {
            pending.remove(&(self.peer, self.grant));
        }
    }
}

async fn accept_scope(
    profile: &LocalProfile,
    request: IncomingScope,
    registry: &BulkRegistry,
) -> Result<()> {
    let IncomingScope {
        peer,
        halves: (send, recv),
    } = request;
    let mut control = SyncStream::new(send, recv, StreamPriority::Urgent)?;
    let grant = ScopeGrant::decode(&control.message().await?)?;
    grant.verify(profile, peer)?;
    let _capacity = TRANSFERS
        .acquire()
        .await
        .map_err(|_| Error::RuntimeStopped)?;
    let (reply, bulk) = oneshot::channel();
    {
        let mut routes = registry.lock().map_err(|_| StoreError::Poisoned)?;
        let std::collections::hash_map::Entry::Vacant(entry) = routes.entry((peer, grant)) else {
            return Err(StoreError::Unauthorized.into());
        };
        entry.insert(reply);
    }
    let pending = BulkRegistration {
        registry,
        peer,
        grant,
    };
    control
        .send(Bytes::copy_from_slice(&grant.encode()))
        .await?;
    let (send, recv) = bounded(CONNECT_DEADLINE, async {
        bulk.await.map_err(|_| Error::RuntimeStopped)
    })
    .await?;
    drop(pending);
    let mut bulk = SyncStream::new(send, recv, StreamPriority::Bulk)?;
    grant.verify(profile, peer)?;
    Box::pin(exchange_scope(
        profile,
        grant.scope,
        || grant.verify(profile, peer),
        &mut control,
        &mut bulk,
        Side::Acceptor,
    ))
    .await
}

#[derive(Clone, Copy)]
pub(crate) enum SyncScopes {
    All,
    One(ScopeId),
}

pub(crate) async fn sync_peer(
    profile: &LocalProfile,
    tunnel: &Tunnel,
    address: PeerAddr,
    scopes: SyncScopes,
    on_path: impl FnOnce(&Session),
) -> Result<()> {
    let peer = DeviceId(address.peer.to_bytes());
    let control = bounded(CONNECT_DEADLINE, async {
        Ok(Box::pin(tunnel.connect(address.clone(), SYNC_ALPN)).await?)
    })
    .await?;
    on_path(&control);
    // Establishing this connection grants no scope; a bulk stream must match
    // the authenticated control exchange before it can carry data.
    let bulk = bounded(CONNECT_DEADLINE, async {
        Ok(Box::pin(tunnel.connect(address, SYNC_BULK_ALPN)).await?)
    })
    .await?;
    let catalog = profile.catalog().id();
    let scope_ids = match scopes {
        SyncScopes::One(scope) => vec![scope],
        SyncScopes::All => std::iter::once(catalog)
            .chain(
                profile
                    .current_rosters()?
                    .into_iter()
                    .map(|roster| roster.scope_id)
                    .filter(|scope| *scope != catalog),
            )
            .collect(),
    };
    for scope in scope_ids {
        let grant = match ScopeGrant::new(profile, scope, peer) {
            Err(Error::Store(StoreError::Unauthorized))
                if scope != catalog && matches!(scopes, SyncScopes::All) =>
            {
                continue;
            }
            result => result?,
        };
        bounded(
            DEADLINE,
            Box::pin(async {
                // Independent quotas let this host also serve peers while
                // its outbound task waits for authorization.
                let _capacity = OUTBOUND_TRANSFERS
                    .acquire()
                    .await
                    .map_err(|_| Error::RuntimeStopped)?;
                let (send, recv) = control.open_bi().await.map_err(io::Error::other)?;
                let mut control = SyncStream::new(send, recv, StreamPriority::Urgent)?;
                control
                    .send(Bytes::copy_from_slice(&grant.encode()))
                    .await?;
                let remote_grant = ScopeGrant::decode(&control.message().await?)?;
                if remote_grant != grant {
                    return Err(StoreError::Unauthorized.into());
                }
                grant.verify(profile, peer)?;
                let (mut send, recv) = bulk
                    .open_bi_with_priority(StreamPriority::Bulk)
                    .await
                    .map_err(io::Error::other)?;
                tokio::io::AsyncWriteExt::write_all(&mut send, &grant.encode()).await?;
                let mut bulk = SyncStream::new(send, recv, StreamPriority::Bulk)?;
                Box::pin(exchange_scope(
                    profile,
                    scope,
                    || grant.verify(profile, peer),
                    &mut control,
                    &mut bulk,
                    Side::Initiator,
                ))
                .await
            }),
        )
        .await?;
    }
    Ok(())
}

pub(super) struct SyncStream {
    stream: FramedStream,
    limit: usize,
    pending: Option<(usize, BytesMut)>,
}

impl SyncStream {
    fn new(send: SendStream, recv: RecvStream, priority: StreamPriority) -> Result<Self> {
        send.set_priority(priority).map_err(io::Error::other)?;
        let stream =
            FramedStream::with_max_frame_len(send, recv, FRAGMENT_LEN).map_err(io::Error::other)?;
        let limit = if priority == StreamPriority::Bulk {
            BULK_LIMIT
        } else {
            CONTROL_LIMIT
        };
        Ok(Self {
            stream,
            limit,
            pending: None,
        })
    }

    pub(super) async fn send(&mut self, payload: Bytes) -> Result<()> {
        if payload.len() > self.limit {
            return Err(StoreError::Overflow.into());
        }
        let header = Bytes::copy_from_slice(&(payload.len() as u32).to_be_bytes());
        self.stream.send(header).await.map_err(io::Error::other)?;
        for start in (0..payload.len()).step_by(FRAGMENT_LEN) {
            let end = (start + FRAGMENT_LEN).min(payload.len());
            self.stream
                .send(payload.slice(start..end))
                .await
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    async fn fragment(&mut self) -> Result<octoii_tunnel::Frame> {
        self.stream
            .recv()
            .await
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "peer sync stream closed").into()
            })
    }

    /// Retain partial reads when the other lane wins a select.
    pub(super) async fn message(&mut self) -> Result<Bytes> {
        if self.pending.is_none() {
            let header = self.fragment().await?.into_bytes();
            let len = u32::from_be_bytes(
                header
                    .as_ref()
                    .try_into()
                    .map_err(|_| StoreError::InvalidFormat("invalid Siphon message header"))?,
            ) as usize;
            if len > self.limit {
                return Err(StoreError::Overflow.into());
            }
            if len == 0 {
                return Ok(Bytes::new());
            }
            self.pending = Some((len, BytesMut::new()));
        }
        loop {
            let fragment = self.fragment().await?;
            let (len, body) = self.pending.as_mut().unwrap();
            if fragment.len() != (*len - body.len()).min(FRAGMENT_LEN) {
                return Err(StoreError::InvalidFormat("invalid Siphon message fragment").into());
            }
            if body.is_empty() && fragment.len() == *len {
                self.pending = None;
                return Ok(fragment.into_bytes());
            }
            for bytes in fragment.chunks() {
                body.extend_from_slice(bytes);
            }
            if body.len() == *len {
                return Ok(self.pending.take().unwrap().1.freeze());
            }
        }
    }
}

async fn bounded<T>(duration: Duration, task: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(duration, task)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "peer scope sync timed out"))?
}

#[cfg(test)]
mod tests {
    use octoii_tunnel::Router;
    use tokio::io::AsyncReadExt as _;

    use super::*;

    #[tokio::test]
    async fn authenticated_bulk_requires_the_exact_live_control_grant() {
        let authority = tempfile::tempdir().unwrap();
        let peer_dir = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(authority.path()).await.unwrap();
        let request = LocalProfile::device_request(peer_dir.path(), "Peer".into()).unwrap();
        let enrollment = owner.add_device(&request).await.unwrap();
        let peer = LocalProfile::join(peer_dir.path(), enrollment, owner.authority_id())
            .await
            .unwrap();
        let (router, inbox) = PeerSyncInbox::route(
            Router::builder().admission_policy(owner.tunnel_authorizer().unwrap()),
        );
        let server = owner.bind_tunnel(&router.build(), &[], &[]).await.unwrap();
        let router = Router::builder()
            .admission_policy(peer.tunnel_authorizer().unwrap())
            .build();
        let client = peer.bind_tunnel(&router, &[], &[]).await.unwrap();

        let exercise = async {
            let grant = ScopeGrant::new(&peer, peer.catalog().id(), owner.device_id()).unwrap();
            let control = Box::pin(client.connect(server.addr(), SYNC_ALPN))
                .await
                .unwrap();
            let bulk = Box::pin(client.connect(server.addr(), SYNC_BULK_ALPN))
                .await
                .unwrap();
            let (mut send, mut recv) = bulk.open_bi().await.unwrap();
            send.write_all(&grant.encode()).await.unwrap();
            assert!(recv.read_u8().await.is_err());

            let (send, recv) = control.open_bi().await.unwrap();
            let mut unbound = SyncStream::new(send, recv, StreamPriority::Urgent).unwrap();
            let wrong = ScopeGrant {
                scope: ScopeId([0x55; 16]),
                ..grant
            };
            unbound
                .send(Bytes::copy_from_slice(&wrong.encode()))
                .await
                .unwrap();
            assert!(unbound.message().await.is_err());

            let (send, recv) = control.open_bi().await.unwrap();
            let mut control = SyncStream::new(send, recv, StreamPriority::Urgent).unwrap();
            control
                .send(Bytes::copy_from_slice(&grant.encode()))
                .await
                .unwrap();
            assert_eq!(
                ScopeGrant::decode(&control.message().await.unwrap()).unwrap(),
                grant
            );
            let (mut stale, mut closed) = bulk.open_bi().await.unwrap();
            let wrong = ScopeGrant {
                nonce: [0x5a; 16],
                ..grant
            };
            stale.write_all(&wrong.encode()).await.unwrap();
            assert!(closed.read_u8().await.is_err());
            // This scoped control exchange is still alive while bulk admission
            // for another stream is rejected.
            let (mut send, recv) = bulk.open_bi().await.unwrap();
            send.write_all(&grant.encode()).await.unwrap();
            let mut incoming = SyncStream::new(send, recv, StreamPriority::Bulk).unwrap();
            Box::pin(exchange_scope(
                &peer,
                grant.scope,
                || grant.verify(&peer, owner.device_id()),
                &mut control,
                &mut incoming,
                Side::Initiator,
            ))
            .await
            .unwrap();
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(10), Box::pin(exercise)) => result.unwrap(),
            result = inbox.serve(&owner) => panic!("peer service stopped: {result:?}"),
        }
        client.close().await;
        server.close().await;
    }
}
