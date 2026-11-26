use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, RwLock};

use bytes::{Bytes, BytesMut};
use ed25519_dalek::{SigningKey, VerifyingKey};
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use octoii_tunnel::{
    AuthDecision, Authorizer, FramedStream, ICE_ALPN, Keypair, PeerId, ProtocolHandler, RecvStream,
    SendStream, Session, Tunnel, framing::MAX_FRAME_LEN,
};
use siphon_store::{
    AuthError, AuthVerifier, ChunkStore, DeviceId, DeviceRoster, Permission, PersonalVerifier,
    RefStore, ScopeId, StoreError,
};
use tokio::sync::{mpsc, oneshot};

use crate::hub::MAX_MESSAGE;
use crate::transport::{REQUEST_TIMEOUT, unix_millis, with_timeout};
use crate::{EdgeError, Result, SyncHubHandler};

pub const SYNC_ALPN: &[u8] = b"octoii/sync/v1";
pub const EXEC_ALPN: &[u8] = b"octoii/exec/v1";

pub fn keypair(key: &SigningKey) -> Keypair {
    Keypair::from_bytes(key.to_bytes())
}

pub fn peer_id(device: DeviceId) -> Result<PeerId> {
    Ok(PeerId::from_bytes(device.0)?)
}

pub fn device_id(peer: PeerId) -> DeviceId {
    DeviceId(*peer.as_bytes())
}

/// Connection policy shared by the catalog roster owner and the tunnel router.
#[derive(Clone)]
pub struct RosterAuthorizer {
    scope: ScopeId,
    state: Arc<RosterState>,
}

struct RosterState {
    refresh: Mutex<()>,
    current: RwLock<CatalogMembership>,
}

struct CatalogMembership {
    verifier: PersonalVerifier,
    readers: BTreeSet<PeerId>,
}

impl RosterAuthorizer {
    pub fn new(authority: VerifyingKey, roster: DeviceRoster) -> Result<Self> {
        let scope = roster.scope_id;
        let readers = roster_readers(&roster)?;
        let mut verifier = PersonalVerifier::new(authority);
        verifier.install_roster(roster).map_err(roster_error)?;
        Ok(Self {
            scope,
            state: Arc::new(RosterState {
                refresh: Mutex::new(()),
                current: RwLock::new(CatalogMembership { verifier, readers }),
            }),
        })
    }

    /// Refresh the catalog roster and close sessions that lost read access.
    pub fn refresh(&self, tunnel: &Tunnel, roster: DeviceRoster) -> Result<()> {
        if roster.scope_id != self.scope {
            return Err(EdgeError::Unauthorized);
        }
        let readers = roster_readers(&roster)?;
        let _refresh = self
            .state
            .refresh
            .lock()
            .map_err(|_| StoreError::Poisoned)?;
        let revoked: Vec<_> = {
            let mut current = self
                .state
                .current
                .write()
                .map_err(|_| StoreError::Poisoned)?;
            current
                .verifier
                .install_roster(roster)
                .map_err(roster_error)?;
            let previous = std::mem::replace(&mut current.readers, readers);
            previous.difference(&current.readers).copied().collect()
        };
        // Tunnel accepts hold their peer lock while calling authorize.
        for peer in revoked {
            tunnel.disconnect(peer);
        }
        Ok(())
    }
}

impl Authorizer for RosterAuthorizer {
    fn authorize(&self, peer: PeerId, alpn: &[u8]) -> AuthDecision {
        if matches!(alpn, SYNC_ALPN | EXEC_ALPN | ICE_ALPN)
            && self
                .state
                .current
                .read()
                .is_ok_and(|current| current.readers.contains(&peer))
        {
            AuthDecision::Allow
        } else {
            AuthDecision::Deny("peer is not authorized by the catalog roster".into())
        }
    }
}

fn roster_readers(roster: &DeviceRoster) -> Result<BTreeSet<PeerId>> {
    roster
        .devices
        .iter()
        .filter(|(_, entry)| entry.permissions.contains(&Permission::Read))
        .map(|(&id, _)| peer_id(id))
        .collect()
}

fn roster_error(error: AuthError) -> EdgeError {
    match error {
        AuthError::StaleRoster => EdgeError::Conflict,
        _ => EdgeError::Unauthorized,
    }
}

const MAX_IN_FLIGHT: usize = 4;

struct SyncRequest {
    message: Bytes,
    response: oneshot::Sender<Bytes>,
}

/// The router's Send side of the sync bridge.
pub struct PeerSyncHandler {
    requests: mpsc::Sender<SyncRequest>,
}

/// The local side of the sync bridge, driven alongside the daemon's other services.
pub struct PeerSyncInbox {
    requests: mpsc::Receiver<SyncRequest>,
}

impl PeerSyncHandler {
    pub fn new() -> (Self, PeerSyncInbox) {
        let (send, receive) = mpsc::channel(MAX_IN_FLIGHT);
        (Self { requests: send }, PeerSyncInbox { requests: receive })
    }
}

impl PeerSyncInbox {
    pub async fn serve<S: ChunkStore + RefStore, A: AuthVerifier>(
        mut self,
        hub: &SyncHubHandler<S, A>,
    ) -> Result<()> {
        while let Some(request) = self.requests.recv().await {
            if !request.response.is_closed() {
                let body = hub.handle_with_clock(request.message, unix_millis).await;
                let _ = request.response.send(body);
            }
        }
        Ok(())
    }
}

impl ProtocolHandler for PeerSyncHandler {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let requests = self.requests.clone();
        Box::pin(async move {
            let mut streams = FuturesUnordered::new();
            loop {
                tokio::select! {
                    () = requests.closed() => return,
                    _ = session.closed() => return,
                    _ = streams.next(), if !streams.is_empty() => {},
                    stream = session.accept_bi(), if streams.len() < MAX_IN_FLIGHT => {
                        let Ok(stream) = stream else { return };
                        streams.push(with_timeout(REQUEST_TIMEOUT, serve_stream(stream, &requests)));
                    }
                }
            }
        })
    }
}

async fn serve_stream(
    (send, recv): (SendStream, RecvStream),
    requests: &mpsc::Sender<SyncRequest>,
) -> Result<()> {
    let mut stream = FramedStream::with_max_frame_len(send, recv, MAX_FRAME_LEN)?;
    let permit = requests
        .reserve()
        .await
        .map_err(|_| EdgeError::PeerFailure)?;
    let message = receive_message(&mut stream).await?;
    let (response, wait) = oneshot::channel();
    permit.send(SyncRequest { message, response });
    let body = wait.await.map_err(|_| EdgeError::PeerFailure)?;
    send_message(&mut stream, body).await
}

pub(crate) async fn exchange_sync(session: &Session, message: Bytes) -> Result<Bytes> {
    let (send, recv) = session.open_bi().await?;
    let mut stream = FramedStream::with_max_frame_len(send, recv, MAX_FRAME_LEN)?;
    send_message(&mut stream, message).await?;
    receive_message(&mut stream).await
}

// One complete request and response per bidirectional stream. FIN delimits
// each message, and all frames except the last carry a full-sized segment.
async fn send_message(stream: &mut FramedStream, message: Bytes) -> Result<()> {
    if message.len() > MAX_MESSAGE {
        return Err(EdgeError::Oversized);
    }
    for segment in message.chunks(MAX_FRAME_LEN) {
        stream.send(segment).await?;
    }
    stream.finish()?;
    Ok(())
}

async fn receive_message(stream: &mut FramedStream) -> Result<Bytes> {
    let first = stream
        .recv()
        .await?
        .filter(|frame| !frame.is_empty())
        .ok_or(EdgeError::Protocol("missing sync message"))?;
    let mut len = first.len();
    let mut segments = Vec::new();
    while let Some(segment) = stream.recv().await? {
        if segment.is_empty() || !len.is_multiple_of(MAX_FRAME_LEN) {
            return Err(EdgeError::Protocol("invalid sync message segmentation"));
        }
        len += segment.len();
        if len > MAX_MESSAGE {
            return Err(EdgeError::Oversized);
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        return Ok(first);
    }
    let mut message = BytesMut::with_capacity(len);
    message.extend_from_slice(&first);
    for segment in segments {
        message.extend_from_slice(&segment);
    }
    Ok(message.freeze())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use octoii_tunnel::{REVOKED_CODE, Router, SessionError, UNAUTHORIZED_CODE, Via};
    use siphon_store::{ChunkId, CipherSuite, Durability, MemStore, RosterDevice, ScopeKeyMode};

    use super::*;
    use crate::hub::{GET_HEAD, decode_response};
    use crate::{EdgeSyncClient, HubCredential};

    const SCOPE: ScopeId = ScopeId([1; 16]);

    fn roster(authority: &SigningKey, member: PeerId) -> DeviceRoster {
        let mut roster = DeviceRoster::new(SCOPE, 1, 0, ScopeKeyMode::Enveloped);
        roster.devices.insert(
            device_id(member),
            RosterDevice {
                agreement_key: [8; 32],
                permissions: BTreeSet::from([Permission::Read]),
            },
        );
        roster.sign(authority).unwrap();
        roster
    }

    #[test]
    fn authorizes_catalog_readers_for_sync_exec_and_ice() {
        let authority = SigningKey::from_bytes(&[1; 32]);
        let signer = SigningKey::from_bytes(&[2; 32]);
        let peer = keypair(&signer).peer_id();
        let writer = keypair(&SigningKey::from_bytes(&[3; 32])).peer_id();
        let stranger = keypair(&SigningKey::from_bytes(&[4; 32])).peer_id();
        let mut roster = roster(&authority, peer);
        roster.devices.insert(
            device_id(writer),
            RosterDevice {
                agreement_key: [9; 32],
                permissions: BTreeSet::from([Permission::Write]),
            },
        );
        roster.sign(&authority).unwrap();

        assert_eq!(device_id(peer).0, signer.verifying_key().to_bytes());
        assert_eq!(peer_id(device_id(peer)).unwrap(), peer);
        assert!(matches!(
            RosterAuthorizer::new(signer.verifying_key(), roster.clone()),
            Err(EdgeError::Unauthorized)
        ));
        let authorizer = RosterAuthorizer::new(authority.verifying_key(), roster).unwrap();
        for alpn in [SYNC_ALPN, EXEC_ALPN, ICE_ALPN] {
            assert_eq!(authorizer.authorize(peer, alpn), AuthDecision::Allow);
            for denied in [writer, stranger] {
                assert!(matches!(
                    authorizer.authorize(denied, alpn),
                    AuthDecision::Deny(_)
                ));
            }
        }
        assert!(matches!(
            authorizer.authorize(peer, b"other"),
            AuthDecision::Deny(_)
        ));
    }

    #[tokio::test]
    async fn signed_peer_sync_preserves_full_messages_and_disconnects_revoked_devices() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let authority = SigningKey::from_bytes(&[10; 32]);
            let signer = SigningKey::from_bytes(&[11; 32]);
            let catalog = roster(&authority, keypair(&signer).peer_id());
            let authorizer = RosterAuthorizer::new(authority.verifying_key(), catalog.clone()).unwrap();
            let (handler, inbox) = PeerSyncHandler::new();
            let router = Router::builder()
                .authorizer(authorizer.clone())
                .route(SYNC_ALPN, handler)
                .build();
            let server = Tunnel::builder(keypair(&authority))
                .without_ice()
                .router(&router)
                .bind()
                .await
                .unwrap();
            let dialer = Arc::new(Tunnel::builder(keypair(&signer)).without_ice().bind().await.unwrap());
            let client = EdgeSyncClient::tunnel(Arc::clone(&dialer), server.addr());
            let credential = HubCredential::new(signer.clone(), Some(catalog.id().unwrap()), 0);
            let mut verifier = PersonalVerifier::new(authority.verifying_key());
            verifier.install_roster(catalog.clone()).unwrap();
            let store = MemStore::new();
            // The hub serves opaque ciphertext, so only its header and address are checked.
            let mut wire = vec![37; MAX_MESSAGE - 1];
            wire[..2].copy_from_slice(&[1, CipherSuite::Aes256GcmSiv as u8]);
            let wire = Bytes::from(wire);
            let id = ChunkId::of(&wire);
            store.put_batch(&[(id, wire.clone())], Durability::FullSync).await.unwrap();
            let hub = SyncHubHandler::new(store, verifier);

            let exercise = async {
                assert!(client.is_tunnel());
                let session = client.tunnel_session().await.unwrap().unwrap();
                assert_eq!(session.path().unwrap().via, Via::Direct);
                let mut connection = client.hub(SCOPE, &credential).await.unwrap();
                assert_eq!(connection.chunk(id).await.unwrap(), Some(wire));
                let next = client.clone().tunnel_session().await.unwrap().unwrap();
                assert!(session.watch_path().same_channel(&next.watch_path()));

                let now = unix_millis().unwrap();
                let short = credential.encode(SCOPE, Bytes::from_static(&[GET_HEAD]), now).unwrap();
                let mut tampered = short.to_vec();
                tampered.push(0);
                let reply = exchange_sync(&session, tampered.into()).await.unwrap();
                assert!(matches!(decode_response(reply), Err(EdgeError::Unauthorized)));

                // A full-size signed request reaches the hub, which rejects the trailing payload.
                let request = credential.encode(SCOPE, vec![GET_HEAD; MAX_MESSAGE - short.len() + 1].into(), now).unwrap();
                assert_eq!(request.len(), MAX_MESSAGE);
                let reply = exchange_sync(&session, request).await.unwrap();
                assert!(matches!(decode_response(reply), Err(EdgeError::Protocol("hub rejected request"))));
                assert!(matches!(exchange_sync(&session, vec![0; MAX_MESSAGE + 1].into()).await, Err(EdgeError::Oversized)));

                authorizer.refresh(&server, catalog.clone()).unwrap();
                let mut revoked = catalog.clone();
                revoked.revision += 1;
                revoked.key_epoch += 1;
                revoked.devices.clear();
                assert!(matches!(authorizer.refresh(&server, revoked.clone()), Err(EdgeError::Unauthorized)));
                revoked.sign(&authority).unwrap();
                let mut wrong_scope = revoked.clone();
                wrong_scope.scope_id = ScopeId([2; 16]);
                wrong_scope.sign(&authority).unwrap();
                assert!(matches!(authorizer.refresh(&server, wrong_scope), Err(EdgeError::Unauthorized)));
                let mut same_revision = revoked.clone();
                same_revision.revision = catalog.revision;
                same_revision.sign(&authority).unwrap();
                assert!(matches!(authorizer.refresh(&server, same_revision), Err(EdgeError::Conflict)));

                let (mut send, mut recv) = session.open_bi().await.unwrap();
                send.write_all(b"live").await.unwrap();
                authorizer.refresh(&server, revoked).unwrap();
                assert!(matches!(authorizer.refresh(&server, catalog), Err(EdgeError::Conflict)));
                assert!(recv.read_chunk(1).await.is_err());
                assert!(matches!(session.closed().await, SessionError::ApplicationClosed { code, .. } if code == u64::from(REVOKED_CODE)));

                let retry = client.tunnel_session().await.unwrap().unwrap();
                assert!(matches!(retry.closed().await, SessionError::ApplicationClosed { code, .. } if code == u64::from(UNAUTHORIZED_CODE)));
            };
            tokio::select! {
                () = server.serve(router) => panic!("tunnel router stopped"),
                result = inbox.serve(&hub) => panic!("sync inbox stopped: {result:?}"),
                () = exercise => {},
            }
            dialer.close().await;
            server.close().await;
        })
        .await
        .unwrap();
    }
}
