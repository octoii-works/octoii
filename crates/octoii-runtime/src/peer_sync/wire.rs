//! One control stream and one credit-bounded bulk stream per admitted scope.

use std::{
    cell::RefCell,
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use futures_util::{StreamExt as _, future::BoxFuture, stream::FuturesUnordered};
use octoii_tunnel::{
    PeerAddr, ProtocolHandler, RecvStream, RouterBuilder, SendStream, Session, StreamPriority,
    Tunnel,
};
use rand::{RngCore as _, rngs::OsRng};
use siphon_store::{ChunkId, DeviceId, Permission, ScopeId, StoreError};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    task::JoinHandle,
};

use super::{
    SYNC_ALPN, SYNC_BULK_ALPN,
    live::{Side, follow_scope},
    transfer::PeerScope,
};
use crate::{Error, LocalProfile, Result, membership::Membership};

const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
const MAX_ROUTES: usize = 3;
const MAX_PENDING: usize = 12;
const MAX_ACTIVE_SCOPES: usize = 256;
const MAX_HEADER_BYTES: usize = 1024 * 1024;
pub(super) const CONTROL_LIMIT: usize = 512 * 1024;
pub(super) const BULK_CREDIT: usize = 20 * 1024 * 1024;
// Leave room for the Siphon frame header and per-chunk addresses.
pub(super) const BULK_LIMIT: usize = BULK_CREDIT + MAX_HEADER_BYTES;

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
    const VERSION: [u8; 3] = *b"OS\x02";
    const SIZE: usize = 67;

    fn new(profile: &LocalProfile, scope: ScopeId, peer: DeviceId) -> Result<Self> {
        let mut nonce = [0; 16];
        OsRng.fill_bytes(&mut nonce);
        Ok(Self {
            scope,
            roster: grant_roster(
                profile.peer_roster_history(scope)?,
                profile.device_id(),
                peer,
            )?,
            nonce,
        })
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::SIZE || !bytes.starts_with(&Self::VERSION) {
            return Err(StoreError::InvalidFormat("invalid peer scope grant").into());
        }
        let bytes = &bytes[Self::VERSION.len()..];
        Ok(Self {
            scope: ScopeId(bytes[..16].try_into().unwrap()),
            roster: ChunkId(bytes[16..48].try_into().unwrap()),
            nonce: bytes[48..].try_into().unwrap(),
        })
    }

    fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..3].copy_from_slice(&Self::VERSION);
        bytes[3..19].copy_from_slice(&self.scope.0);
        bytes[19..51].copy_from_slice(&self.roster.0);
        bytes[51..].copy_from_slice(&self.nonce);
        bytes
    }

    fn verify(self, profile: &LocalProfile, peer: DeviceId) -> Result<()> {
        self.verify_membership(&profile.sync_membership(), profile.device_id(), peer)
    }

    fn verify_membership(
        self,
        membership: &Membership,
        local: DeviceId,
        peer: DeviceId,
    ) -> Result<()> {
        let history = membership.signed_roster_history_on_disk(self.scope)?;
        if grant_roster(history, local, peer)? != self.roster {
            return Err(StoreError::Unauthorized.into());
        }
        Ok(())
    }
}

fn grant_roster(
    history: Vec<siphon_store::DeviceRoster>,
    local: DeviceId,
    peer: DeviceId,
) -> Result<ChunkId> {
    let latest = history.last().ok_or(Error::MissingScopeRoster)?;
    for device in [local, peer] {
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
                request = self.requests.recv(), if pending.len() < MAX_ACTIVE_SCOPES => {
                    let Some(request) = request else { return Ok(()) };
                    pending.push(Box::pin(accept_scope(profile, request, &self.bulk)));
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
    let (peer, grant, peer_scope, control, bulk) = bounded(CONNECT_DEADLINE, async {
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
        let (control, bulk) = accept_scope_lanes(profile, peer, grant, control, registry).await?;
        let peer_scope = PeerScope::new(profile, grant.scope, peer)?;
        Ok((peer, grant, peer_scope, control, bulk))
    })
    .await?;
    follow_scope(
        &peer_scope,
        || grant.verify(profile, peer),
        control,
        bulk,
        Side::Acceptor,
    )
    .await
}

async fn accept_scope_lanes(
    profile: &LocalProfile,
    peer: DeviceId,
    grant: ScopeGrant,
    mut control: SyncStream,
    registry: &BulkRegistry,
) -> Result<(SyncStream, SyncStream)> {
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
    let bulk = SyncStream::new(send, recv, StreamPriority::Bulk)?;
    grant.verify(profile, peer)?;
    Ok((control, bulk))
}

#[derive(Default)]
pub(crate) struct PeerSyncRoutes(RefCell<HashMap<(DeviceId, ScopeId), JoinHandle<()>>>);

impl PeerSyncRoutes {
    fn insert(&self, peer: DeviceId, scope: ScopeId, task: JoinHandle<()>) {
        let mut routes = self.0.borrow_mut();
        routes.retain(|_, task| !task.is_finished());
        if let Some(previous) = routes.insert((peer, scope), task) {
            previous.abort();
        }
    }
}

impl Drop for PeerSyncRoutes {
    fn drop(&mut self) {
        for task in self.0.get_mut().values() {
            task.abort();
        }
    }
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
        let (peer_scope, route_control, route_bulk) = bounded(
            CONNECT_DEADLINE,
            Box::pin(async {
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
                let bulk = SyncStream::new(send, recv, StreamPriority::Bulk)?;
                Ok((PeerScope::new(profile, scope, peer)?, control, bulk))
            }),
        )
        .await?;
        let membership = profile.sync_membership();
        let local = profile.device_id();
        let (ready, mut initialized) = mpsc::channel::<Result<()>>(1);
        let task = tokio::task::spawn_local(async move {
            let authorize = || grant.verify_membership(&membership, local, peer);
            let side = Side::Initiator(ready.clone());
            if let Err(error) = Box::pin(follow_scope(
                &peer_scope,
                authorize,
                route_control,
                route_bulk,
                side,
            ))
            .await
            {
                tracing::debug!(%error, "peer scope sync ended");
                let _ = ready.try_send(Err(error));
            }
        });
        profile.tunnel.sync_routes.insert(peer, scope, task);
        initialized.recv().await.ok_or(Error::RuntimeStopped)??;
    }
    Ok(())
}

pub(super) struct SyncStream {
    writer: SyncWriter,
    reader: SyncReader,
}

impl SyncStream {
    fn new(send: SendStream, recv: RecvStream, priority: StreamPriority) -> Result<Self> {
        send.set_priority(priority).map_err(io::Error::other)?;
        let limit = if priority == StreamPriority::Bulk {
            BULK_LIMIT
        } else {
            CONTROL_LIMIT
        };
        Ok(Self {
            writer: SyncWriter { send, limit },
            reader: SyncReader {
                recv,
                limit,
                header: BytesMut::new(),
                pending: None,
            },
        })
    }

    pub(super) fn split(self) -> (SyncWriter, SyncReader) {
        (self.writer, self.reader)
    }

    pub(super) async fn send(&mut self, payload: Bytes) -> Result<()> {
        self.writer.send(payload).await
    }

    pub(super) async fn message(&mut self) -> Result<Bytes> {
        self.reader.message().await
    }
}

pub(super) struct SyncWriter {
    send: SendStream,
    limit: usize,
}

impl SyncWriter {
    pub(super) async fn send(&mut self, payload: Bytes) -> Result<()> {
        if payload.len() > self.limit {
            return Err(StoreError::Overflow.into());
        }
        let header = (payload.len() as u32).to_be_bytes();
        self.send
            .write_all(&header)
            .await
            .map_err(io::Error::other)?;
        self.send
            .write_all(&payload)
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }
}

pub(super) struct SyncReader {
    recv: RecvStream,
    limit: usize,
    header: BytesMut,
    pending: Option<(usize, BytesMut)>,
}

impl SyncReader {
    async fn read(recv: &mut RecvStream, remaining: usize) -> Result<Bytes> {
        recv.read_chunk(remaining)
            .await
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "peer sync stream closed").into()
            })
    }

    /// Keep partial reads across selects between independent lane traffic.
    pub(super) async fn message(&mut self) -> Result<Bytes> {
        if self.pending.is_none() {
            while self.header.len() < 4 {
                let bytes = Self::read(&mut self.recv, 4 - self.header.len()).await?;
                self.header.extend_from_slice(&bytes);
            }
            let len = u32::from_be_bytes(self.header[..].try_into().unwrap()) as usize;
            self.header.clear();
            if len > self.limit {
                return Err(StoreError::Overflow.into());
            }
            self.pending = Some((len, BytesMut::new()));
        }
        let (len, body) = self.pending.as_mut().unwrap();
        while body.len() < *len {
            let bytes = Self::read(&mut self.recv, *len - body.len()).await?;
            if body.is_empty() && bytes.len() == *len {
                self.pending = None;
                return Ok(bytes);
            }
            body.extend_from_slice(&bytes);
        }
        Ok(self.pending.take().unwrap().1.freeze())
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
    use siphon_store::{Durability, RefStore, WatchFilter};
    use tokio::io::AsyncReadExt as _;

    use super::*;

    #[tokio::test]
    async fn authorized_scope_survives_a_sibling_fault_and_checks_the_exact_bulk_grant() {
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
            let mut route_control = SyncStream::new(send, recv, StreamPriority::Urgent).unwrap();
            route_control
                .send(Bytes::copy_from_slice(&grant.encode()))
                .await
                .unwrap();
            assert_eq!(
                ScopeGrant::decode(&route_control.message().await.unwrap()).unwrap(),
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
            let incoming = SyncStream::new(send, recv, StreamPriority::Bulk).unwrap();
            let peer_scope = PeerScope::new(&peer, grant.scope, owner.device_id()).unwrap();
            let (ready, mut initialized) = mpsc::channel::<Result<()>>(1);
            let fault = async {
                initialized.recv().await.unwrap().unwrap();
                let sibling = octoii_core::memory::memory_scope_id(owner.authority_id());
                let grant = ScopeGrant::new(&peer, sibling, owner.device_id()).unwrap();
                let (send, recv) = control.open_bi().await.unwrap();
                let mut sibling_control =
                    SyncStream::new(send, recv, StreamPriority::Urgent).unwrap();
                sibling_control
                    .send(Bytes::copy_from_slice(&grant.encode()))
                    .await
                    .unwrap();
                assert_eq!(
                    ScopeGrant::decode(&sibling_control.message().await.unwrap()).unwrap(),
                    grant
                );
                let (mut send, _recv) = bulk.open_bi().await.unwrap();
                send.write_all(&grant.encode()).await.unwrap();
                sibling_control
                    .send(Bytes::from_static(b"invalid sync frame"))
                    .await
                    .unwrap();
                while sibling_control.message().await.is_ok() {}

                let catalog = peer.catalog();
                let mut watch = catalog
                    .reader()
                    .refs()
                    .watch_refs(WatchFilter::Scope(catalog.id()));
                let current = owner.catalog();
                let mut tx = current.begin().await.unwrap();
                tx.put("test/sibling", Bytes::from_static(b"survived"))
                    .unwrap();
                let at = owner.commit_time(tx.snapshot()).unwrap();
                let published = current.commit(tx, at, Durability::FullSync).await.unwrap();
                while catalog.reader().snapshot().await.unwrap().ref_hash() != Some(published.hash)
                {
                    watch.recv().await.unwrap();
                }
            };
            tokio::select! {
                () = fault => {},
                result = Box::pin(follow_scope(&peer_scope, || grant.verify(&peer, owner.device_id()), route_control, incoming, Side::Initiator(ready))) => panic!("authorized scope stopped: {result:?}"),
            }
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(10), Box::pin(exercise)) => result.unwrap(),
            result = inbox.serve(&owner) => panic!("peer service stopped: {result:?}"),
        }
        client.close().await;
        server.close().await;
    }
}
