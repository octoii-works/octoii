//! Serve signed Siphon Hub operations against the local, authenticated profile.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ed25519_dalek::VerifyingKey;
use futures_util::{StreamExt as _, future::BoxFuture, stream::FuturesUnordered};
use octoii_runtime::hub::{
    AUDIENCE_REQUEST, HubReply, HubRequest, new_audience, receive_peer_message, send_peer_message,
};
use octoii_tunnel::{ProtocolHandler, RecvStream, SendStream, Session, StreamPriority};
use siphon_durable::Clock;
use siphon_hub::{
    HubMembership, HubOperation, HubRosterCheckpoint, HubStorage, PublicRelayCx, SyncHubHandler,
};
use siphon_store::{
    AuthError, AuthVerifier, CasOutcome, ChunkId, ChunkStore, DeviceId, DeviceRoster, Durability,
    PackStore, Permission, PersonalVerifier, RefHash, RefStore, RefWatch, ScopeId, SignedRefHead,
    SignedRequest, StoreError, VerifiedActor, WatchFilter,
};
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::{Error, LocalProfile, Result};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_IN_FLIGHT_PER_SESSION: usize = 4;
const MAX_IN_FLIGHT: usize = 32;
const MAX_SKEW_MS: u64 = 60_000;
const REPLAY_CAPACITY: usize = 16_384;

struct Request {
    peer: DeviceId,
    message: Bytes,
    response: oneshot::Sender<siphon_store::Result<Reply>>,
}

struct Reply {
    message: Bytes,
    priority: StreamPriority,
}

pub(crate) struct PeerSyncHandler {
    requests: mpsc::Sender<Request>,
    capacity: Arc<Semaphore>,
}

pub(crate) struct PeerSyncInbox {
    requests: mpsc::Receiver<Request>,
}

impl PeerSyncHandler {
    pub(crate) fn new() -> (Self, PeerSyncInbox) {
        let (requests, inbox) = mpsc::channel(MAX_IN_FLIGHT);
        (
            Self {
                requests,
                capacity: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            },
            PeerSyncInbox { requests: inbox },
        )
    }
}

impl ProtocolHandler for PeerSyncHandler {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let requests = self.requests.clone();
        let capacity = Arc::clone(&self.capacity);
        let peer = DeviceId(session.peer().to_bytes());
        Box::pin(async move {
            let mut streams = FuturesUnordered::new();
            loop {
                tokio::select! {
                    () = requests.closed() => return,
                    _ = session.closed() => return,
                    _ = streams.next(), if !streams.is_empty() => {},
                    halves = session.accept_bi(), if streams.len() < MAX_IN_FLIGHT_PER_SESSION => {
                        let Ok(halves) = halves else { return };
                        let Ok(permit) = Arc::clone(&capacity).try_acquire_owned() else { continue };
                        let requests = requests.clone();
                        streams.push(tokio::time::timeout(REQUEST_TIMEOUT, async move {
                            let _permit = permit;
                            serve_stream(halves, peer, requests).await
                        }));
                    }
                }
            }
        })
    }
}

async fn serve_stream(
    (mut send, mut recv): (SendStream, RecvStream),
    peer: DeviceId,
    requests: mpsc::Sender<Request>,
) -> siphon_store::Result<()> {
    let message = receive_peer_message(&mut recv).await?;
    let (response, wait) = oneshot::channel();
    requests
        .send(Request {
            peer,
            message,
            response,
        })
        .await
        .map_err(|_| StoreError::ReadOnly)?;
    let reply = wait.await.map_err(|_| StoreError::ReadOnly)??;
    send.set_priority(reply.priority)
        .map_err(io::Error::other)?;
    send_peer_message(&mut send, reply.message).await
}

impl PeerSyncInbox {
    pub(crate) async fn serve(mut self, profile: &LocalProfile) -> Result<()> {
        let mut hub = PeerHub::new(profile)?;
        while let Some(request) = self.requests.recv().await {
            if !request.response.is_closed() {
                let result = hub.handle(request.peer, request.message).await;
                let _ = request.response.send(result);
            }
        }
        Ok(())
    }
}

type PeerScopeHandler<'a> =
    SyncHubHandler<HubStorage<ScopeChunks<'a>, PeerRefs<'a>>, PeerMembership>;

struct PeerScope<'a> {
    handler: PeerScopeHandler<'a>,
    membership: PeerMembership,
    tip: ChunkId,
    revision: u64,
}

struct PeerHub<'a> {
    profile: &'a LocalProfile,
    authority: VerifyingKey,
    audience: [u8; 32],
    scopes: BTreeMap<ScopeId, PeerScope<'a>>,
}

impl<'a> PeerHub<'a> {
    fn new(profile: &'a LocalProfile) -> Result<Self> {
        let authority = VerifyingKey::from_bytes(&profile.authority_id().0)
            .map_err(|_| Error::InvalidIdentity)?;
        Ok(Self {
            profile,
            authority,
            audience: new_audience(),
            scopes: BTreeMap::new(),
        })
    }

    async fn handle(&mut self, peer: DeviceId, message: Bytes) -> siphon_store::Result<Reply> {
        if message == AUDIENCE_REQUEST {
            return Ok(Reply {
                message: Bytes::copy_from_slice(&self.audience),
                priority: StreamPriority::Interactive,
            });
        }
        let incoming = HubRequest::decode(&message)?;
        let request = &incoming.request;
        let operation = incoming.operation();
        let result = self.dispatch(peer, request, operation).await;
        let priority = match result {
            Ok(siphon_hub::HubResponse::Chunks(_)) => StreamPriority::Bulk,
            _ => StreamPriority::Interactive,
        };
        Ok(Reply {
            message: HubReply::encode(request.nonce, result)?,
            priority,
        })
    }

    async fn dispatch(
        &mut self,
        peer: DeviceId,
        request: &SignedRequest,
        operation: HubOperation<'_>,
    ) -> siphon_hub::Result<siphon_hub::HubResponse> {
        if request.writer != peer || matches!(operation, HubOperation::PublishRoster { .. }) {
            return Err(StoreError::Unauthorized.into());
        }
        let scope = request.scope_id;
        let rosters = self
            .profile
            .peer_roster_history(scope)
            .map_err(profile_error)?;
        let latest = rosters.last().ok_or(AuthError::MissingRoster)?;
        let tip = latest.id()?;
        let revision = latest.revision;
        let now = self.profile.clock().now_ms();
        let active = match self.scopes.entry(scope) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                let verifier = roster_verifier(self.authority, rosters)?;
                let membership = PeerMembership(Rc::new(RefCell::new(verifier)));
                let store = self.profile.catalog().reader().refs().clone();
                let chunks = ScopeChunks {
                    profile: self.profile,
                    store: Arc::clone(&store),
                    scope,
                };
                let refs = PeerRefs {
                    profile: self.profile,
                    store,
                };
                let context =
                    PublicRelayCx::new(scope, self.audience, MAX_SKEW_MS, REPLAY_CAPACITY);
                entry.insert(PeerScope {
                    handler: SyncHubHandler::new(
                        context,
                        HubStorage::new(chunks, refs),
                        membership.clone(),
                    ),
                    membership,
                    tip,
                    revision,
                })
            }
            std::collections::btree_map::Entry::Occupied(entry) => {
                let active = entry.into_mut();
                if active.tip != tip {
                    let predecessor = rosters
                        .iter()
                        .find(|roster| roster.revision == active.revision);
                    if revision <= active.revision
                        || predecessor.map(DeviceRoster::id).transpose()? != Some(active.tip)
                    {
                        return Err(StoreError::RollbackAttack.into());
                    }
                    let verifier = roster_verifier(self.authority, rosters)?;
                    *active.membership.0.borrow_mut() = verifier;
                    active.tip = tip;
                    active.revision = revision;
                }
                active
            }
        };
        active
            .handler
            .handle(request, operation, now, &PeerRosterCheckpoint)
            .await
    }
}

fn roster_verifier(
    authority: VerifyingKey,
    rosters: Vec<DeviceRoster>,
) -> std::result::Result<PersonalVerifier, AuthError> {
    let mut verifier = PersonalVerifier::new(authority);
    for roster in rosters {
        verifier.install_roster(roster)?;
    }
    Ok(verifier)
}

fn profile_error(error: Error) -> StoreError {
    match error {
        Error::Store(error) => error,
        Error::Io(error) => StoreError::Io(error),
        Error::MissingScopeRoster | Error::DeviceNotAuthorized => StoreError::Unauthorized,
        error => io::Error::other(error).into(),
    }
}

#[derive(Clone)]
struct PeerMembership(Rc<RefCell<PersonalVerifier>>);

impl AuthVerifier for PeerMembership {
    fn verify_head(
        &self,
        scope: ScopeId,
        head: &SignedRefHead,
        required: Permission,
    ) -> std::result::Result<VerifiedActor, AuthError> {
        self.0.borrow().verify_head(scope, head, required)
    }

    fn verify_request(
        &self,
        scope: ScopeId,
        request: &SignedRequest,
        required: Permission,
        now_ms: u64,
        max_skew_ms: u64,
    ) -> std::result::Result<VerifiedActor, AuthError> {
        self.0
            .borrow()
            .verify_request(scope, request, required, now_ms, max_skew_ms)
    }
}

impl HubMembership for PeerMembership {
    fn install_roster(&mut self, _roster: DeviceRoster) -> std::result::Result<ChunkId, AuthError> {
        Err(AuthError::MissingRoster)
    }
}

struct PeerRosterCheckpoint;

impl HubRosterCheckpoint for PeerRosterCheckpoint {
    async fn advance_roster(
        &self,
        _scope: ScopeId,
        _expected: ChunkId,
        _next: ChunkId,
    ) -> siphon_hub::Result<()> {
        Err(StoreError::Unauthorized.into())
    }
}

/// The profile uses one local pack. A peer may fetch only ciphertext
/// authenticated as part of this scope's retained graph.
struct ScopeChunks<'a> {
    profile: &'a LocalProfile,
    store: Arc<PackStore>,
    scope: ScopeId,
}

impl ChunkStore for ScopeChunks<'_> {
    async fn get_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<Option<Bytes>>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let visible = self
            .profile
            .peer_chunk_ids(self.scope)
            .await
            .map_err(profile_error)?;
        let permitted: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| visible.contains(id))
            .collect();
        let mut chunks = self.store.get_batch(&permitted).await?.into_iter();
        if chunks.len() != permitted.len() {
            return Err(StoreError::IntegrityMismatch);
        }
        Ok(ids
            .iter()
            .map(|id| {
                if visible.contains(id) {
                    chunks.next().flatten()
                } else {
                    None
                }
            })
            .collect())
    }

    async fn put_batch(
        &self,
        chunks: &[(ChunkId, Bytes)],
        durability: Durability,
    ) -> siphon_store::Result<()> {
        self.store.put_batch(chunks, durability).await
    }

    async fn has_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<bool>> {
        Ok(self
            .get_batch(ids)
            .await?
            .into_iter()
            .map(|chunk| chunk.is_some())
            .collect())
    }

    async fn delete_batch(&self, _ids: &[ChunkId]) -> siphon_store::Result<()> {
        Err(StoreError::Unauthorized)
    }
}

/// A peer is also a replica. Check that its local keys can open the uploaded
/// graph before installing a ref and letting the runtime observe that ref.
struct PeerRefs<'a> {
    profile: &'a LocalProfile,
    store: Arc<PackStore>,
}

impl PeerRefs<'_> {
    async fn validate(&self, head: &SignedRefHead) -> siphon_store::Result<()> {
        let scope = self.profile.scope(head.scope_id).map_err(profile_error)?;
        scope
            .reader()
            .reachable_retained_head_ids(head, 0)
            .await
            .map_err(|error| match error {
                siphon_db::DbError::Store(error) => error,
                error => io::Error::other(error).into(),
            })?;
        Ok(())
    }
}

impl RefStore for PeerRefs<'_> {
    async fn get_ref(&self, scope: ScopeId) -> siphon_store::Result<Option<SignedRefHead>> {
        self.store.get_ref(scope).await
    }

    async fn cas_ref(
        &self,
        scope: ScopeId,
        expected: Option<RefHash>,
        next: SignedRefHead,
        durability: Durability,
    ) -> siphon_store::Result<CasOutcome> {
        self.validate(&next).await?;
        self.store.cas_ref(scope, expected, next, durability).await
    }

    async fn list_refs(&self) -> siphon_store::Result<Vec<(ScopeId, RefHash)>> {
        self.store.list_refs().await
    }

    fn watch_refs(&self, filter: WatchFilter) -> RefWatch {
        self.store.watch_refs(filter)
    }

    async fn get_branch_ref(
        &self,
        scope: ScopeId,
        writer: DeviceId,
    ) -> siphon_store::Result<Option<SignedRefHead>> {
        self.store.get_branch_ref(scope, writer).await
    }

    async fn cas_branch_ref(
        &self,
        scope: ScopeId,
        expected: Option<RefHash>,
        next: SignedRefHead,
        durability: Durability,
    ) -> siphon_store::Result<CasOutcome> {
        self.validate(&next).await?;
        self.store
            .cas_branch_ref(scope, expected, next, durability)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peer_chunk_view_cannot_fetch_another_scope_from_the_shared_pack() {
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        profile.set_secret("vault", "private".into()).await.unwrap();
        let catalog = profile.catalog();
        let vault = profile.secrets().unwrap();
        let mut ids = Vec::new();
        for scope in [catalog.as_ref(), &vault] {
            let reader = scope.reader();
            let snapshot = reader.snapshot().await.unwrap();
            let reachable = reader.reachable_ids(&snapshot, 0).await.unwrap();
            ids.push(*reachable.iter().next().unwrap());
        }

        let store = Arc::clone(catalog.reader().chunks());
        assert_eq!(store.has_batch(&ids).await.unwrap(), [true, true]);
        let scoped = ScopeChunks {
            profile: &profile,
            store,
            scope: catalog.id(),
        };
        let result = scoped.get_batch(&ids).await.unwrap();
        assert_eq!(result.len(), 2);
        assert!(result[0].is_some());
        assert!(result[1].is_none());
    }
}
