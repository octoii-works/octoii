//! Authenticated `octoii/exec/v1` sessions over the key-addressed QUIC tunnel.

use std::{
    fs::File,
    io::{self, Read as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use futures_util::future::BoxFuture;
use octoii_core::{AccessMode, HostId, WorkspaceId};
use octoii_e2ee::Permission;
use octoii_runtime::{ExecPeerGrants, VerifiedExecPeer};
use octoii_tunnel::{
    AdmissionPolicy, AuthDecision, E2eeAuthorizer, FramedStream, Keypair, PeerAddr, PeerId,
    ProtocolHandler, RelayEndpoint, Router, Session, Tunnel, UNAUTHORIZED_CODE,
};
use rand::{RngCore as _, rngs::OsRng};
use tokio::{
    io::AsyncReadExt as _,
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc},
    task::JoinHandle,
    time::timeout,
};

use crate::LocalProfile;

pub const ALPN: &[u8] = b"octoii/exec/v1";
const HELLO: &[u8] = b"octoii/exec/v1\0";
const MAX_SESSIONS: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const GRANT_RECHECK: Duration = Duration::from_secs(1);
const ADDRESS_FILE: &str = "exec-address.json";
const MAX_ADDRESS_BYTES: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ExecPeerError {
    #[error("exec peer is unauthorized or its grants changed")]
    Unauthorized,
    #[error("authenticated exec identity does not match the expected host")]
    WrongPeer,
    #[error("invalid exec session handshake")]
    Handshake,
    #[error("exec tunnel handshake timed out")]
    Timeout,
    #[error("exec tunnel is closed")]
    Closed,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Tunnel(#[from] octoii_tunnel::TunnelError),
    #[error(transparent)]
    Session(#[from] octoii_tunnel::SessionError),
    #[error(transparent)]
    Frame(#[from] octoii_tunnel::FrameError),
}

#[derive(Clone)]
pub struct ExecEndpoint(Arc<Endpoint>);

struct Endpoint {
    tunnel: Tunnel,
    signer: SigningKey,
    profile_root: PathBuf,
    incoming: Mutex<mpsc::Receiver<ExecConnection>>,
    server: JoinHandle<()>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl ExecEndpoint {
    pub async fn bind(
        profile: &LocalProfile,
        relays: Vec<RelayEndpoint>,
    ) -> Result<Self, ExecPeerError> {
        let grants = profile.exec_peer_grants();
        let (sessions, incoming) = mpsc::channel(MAX_SESSIONS);
        let router = Router::builder()
            .admission_policy(ExecAdmission(grants.clone()))
            .route(
                ALPN,
                Incoming {
                    grants,
                    sessions,
                    permits: Arc::new(Semaphore::new(MAX_SESSIONS)),
                },
            )
            .build();
        let signer = profile.exec_device_signer();
        let key = Keypair::from_bytes(signer.to_bytes());
        let tunnel = Tunnel::builder(key)
            .without_ice()
            .relays(relays)
            .router(&router)
            .bind()
            .await?;
        let server = tokio::spawn({
            let tunnel = tunnel.clone();
            async move { tunnel.serve(router).await }
        });
        Ok(Self(Arc::new(Endpoint {
            tunnel,
            signer,
            profile_root: profile.directory().to_owned(),
            incoming: Mutex::new(incoming),
            server,
        })))
    }

    pub fn address(&self) -> PeerAddr {
        let mut address = self.0.tunnel.addr();
        for relay in &mut address.relays {
            relay.admission_token = None;
        }
        address
    }

    pub(crate) fn signer(&self) -> &SigningKey {
        &self.0.signer
    }

    /// Publish direct and relay contact hints for an operator to share with peers.
    pub(crate) fn publish_address(&self, address: &PeerAddr) -> io::Result<()> {
        write_address(&self.0.profile_root, Path::new(ADDRESS_FILE), address)
    }

    pub async fn dial(&self, target: HostId) -> Result<ExecConnection, ExecPeerError> {
        let route = read_address(
            &self
                .0
                .profile_root
                .join("exec-routes")
                .join(target.to_string()),
        )?;
        self.dial_at(target, route).await
    }

    pub fn resolve(&self, name: &str) -> io::Result<HostId> {
        resolve_route(&self.0.profile_root, name)
    }

    pub async fn dial_at(
        &self,
        target: HostId,
        address: PeerAddr,
    ) -> Result<ExecConnection, ExecPeerError> {
        let expected = PeerId::from_bytes(target.0).map_err(|_| ExecPeerError::WrongPeer)?;
        if address.peer != expected || expected == self.0.tunnel.peer_id() {
            return Err(ExecPeerError::WrongPeer);
        }
        let session = timeout(DIAL_TIMEOUT, self.0.tunnel.connect(address, ALPN))
            .await
            .map_err(|_| ExecPeerError::Timeout)??;
        if session.peer() != expected || session.alpn() != ALPN {
            session.close(UNAUTHORIZED_CODE, b"unexpected exec peer");
            return Err(ExecPeerError::WrongPeer);
        }
        require_hybrid(&session)?;
        let result = timeout(HANDSHAKE_TIMEOUT, async {
            let (mut send, mut recv) = session.open_bi().await?;
            send.write_all(HELLO).await?;
            let mut challenge = [0; 32];
            recv.read_exact(&mut challenge).await?;
            let stream = FramedStream::with_max_frame_len(
                send,
                recv,
                octoii_tunnel::framing::MAX_FRAME_LEN,
            )?;
            Ok::<_, ExecPeerError>((stream, challenge))
        })
        .await
        .map_err(|_| ExecPeerError::Timeout)
        .flatten();
        match result {
            Ok((stream, challenge)) => Ok(ExecConnection {
                session,
                stream,
                challenge,
                inbound: None,
            }),
            Err(error) => {
                session.close(UNAUTHORIZED_CODE, b"exec handshake failed");
                Err(error)
            }
        }
    }

    pub async fn accept(&self) -> Result<ExecConnection, ExecPeerError> {
        self.0
            .incoming
            .lock()
            .await
            .recv()
            .await
            .ok_or(ExecPeerError::Closed)
    }

    pub async fn close(&self) {
        self.0.server.abort();
        self.0.tunnel.close().await;
        self.0.incoming.lock().await.close();
    }
}

pub(crate) fn resolve_route(profile_root: &Path, name: &str) -> io::Result<HostId> {
    let path = profile_root.join("exec-routes").join(route_label(name)?);
    let mut value = String::new();
    File::open(path)?.take(65).read_to_string(&mut value)?;
    value.parse().map_err(io::Error::other)
}

/// A route is only a locator. Dials always pin the destination's Ed25519 identity.
pub fn set_route(
    profile: &LocalProfile,
    target: HostId,
    contact: &Path,
    name: Option<&str>,
) -> io::Result<()> {
    let label = name.map(route_label).transpose()?;
    let mut address = read_address(contact)?;
    if address.peer.as_bytes() != &target.0
        || (address.direct.is_empty() && address.relays.is_empty())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "exec route must name the exact target and a reachable address",
        ));
    }
    for relay in &mut address.relays {
        relay.admission_token = None;
    }
    let directory = profile.directory().join("exec-routes");
    let mut builder = std::fs::DirBuilder::new();
    use std::os::unix::fs::DirBuilderExt as _;
    builder.recursive(true).mode(0o700).create(&directory)?;
    write_address(&directory, Path::new(&target.to_string()), &address)?;
    if let Some(label) = label {
        write_route_file(&directory, Path::new(&label), target.to_string().as_bytes())?;
    }
    Ok(())
}

fn route_label(name: &str) -> io::Result<String> {
    if name.is_empty()
        || name.len() > 63
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid exec route name",
        ));
    }
    Ok(format!("label-{}", name.to_ascii_lowercase()))
}

pub fn published_address(profile: &LocalProfile) -> io::Result<PeerAddr> {
    let address = read_address(&profile.directory().join(ADDRESS_FILE))?;
    if address.peer.as_bytes() != &profile.device_id().to_ed25519_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "exec contact belongs to another profile",
        ));
    }
    Ok(address)
}

fn write_address(directory: &Path, filename: &Path, address: &PeerAddr) -> io::Result<()> {
    let bytes = serde_json::to_vec(address).map_err(io::Error::other)?;
    write_route_file(directory, filename, &bytes)
}

fn write_route_file(directory: &Path, filename: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    let file = tempfile::NamedTempFile::new_in(directory)?;
    file.as_file().write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(directory.join(filename))
        .map_err(|error| error.error)?;
    File::open(directory)?.sync_all()
}

fn read_address(path: &Path) -> io::Result<PeerAddr> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_ADDRESS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_ADDRESS_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "exec contact is too large",
        ));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

pub struct ExecConnection {
    session: Session,
    stream: FramedStream,
    challenge: [u8; 32],
    inbound: Option<InboundGrant>,
}

struct InboundGrant {
    grants: ExecPeerGrants,
    revision: [u8; 16],
    _permit: OwnedSemaphorePermit,
}

impl ExecConnection {
    pub fn peer(&self) -> HostId {
        HostId::from_verification_bytes(*self.session.peer().as_bytes())
    }

    pub fn challenge(&self) -> [u8; 32] {
        self.challenge
    }

    /// Verify the receiver's current grant at the effect boundary, using the
    /// receiver's locally verified workspace registration and caller ceiling.
    pub fn authorize(
        &self,
        workspace: WorkspaceId,
        generation: u64,
        mode: AccessMode,
    ) -> Result<(), ExecPeerError> {
        let grant = self
            .current_grants()?
            .and_then(|grants| grants.grant(workspace));
        if !grant.is_some_and(|grant| grant.generation == generation && mode <= grant.ceiling) {
            return Err(ExecPeerError::Unauthorized);
        }
        Ok(())
    }

    pub async fn send(&mut self, frame: Bytes) -> Result<(), ExecPeerError> {
        self.current_grants()?;
        Ok(self.stream.send(frame).await?)
    }

    pub async fn recv(&mut self) -> Result<Option<Bytes>, ExecPeerError> {
        if self.inbound.is_none() {
            return Ok(self
                .stream
                .recv()
                .await?
                .map(octoii_tunnel::Frame::into_bytes));
        }
        loop {
            self.current_grants()?;
            if let Ok(frame) = timeout(GRANT_RECHECK, self.stream.recv()).await {
                self.current_grants()?;
                return Ok(frame?.map(octoii_tunnel::Frame::into_bytes));
            }
        }
    }

    fn current_grants(&self) -> Result<Option<VerifiedExecPeer>, ExecPeerError> {
        let Some(inbound) = &self.inbound else {
            return Ok(None);
        };
        match inbound.grants.load(self.peer()) {
            Ok(Some(grants)) if grants.revision() == inbound.revision => Ok(Some(grants)),
            _ => {
                self.session
                    .close(UNAUTHORIZED_CODE, b"exec grants changed");
                Err(ExecPeerError::Unauthorized)
            }
        }
    }
}

/// Exec sessions authenticate a peer only after a hybrid TLS establishment.
fn require_hybrid(session: &Session) -> Result<(), ExecPeerError> {
    let group = session
        .iroh_connection()
        .handshake_data()
        .and_then(|data| data.downcast::<noq::crypto::rustls::HandshakeData>().ok())
        .and_then(|data| data.negotiated_key_exchange_group);
    if group != Some(rustls::NamedGroup::X25519MLKEM768) {
        session.close(UNAUTHORIZED_CODE, b"exec needs hybrid key exchange");
        return Err(ExecPeerError::Unauthorized);
    }
    Ok(())
}

struct ExecAdmission(ExecPeerGrants);

impl AdmissionPolicy for ExecAdmission {
    fn authorize(&self, peer: PeerId, alpn: &[u8]) -> AuthDecision {
        if alpn == ALPN
            && let Ok(Some(verified)) = self
                .0
                .load(HostId::from_verification_bytes(*peer.as_bytes()))
            && let Ok(policy) = E2eeAuthorizer::new(
                verified.roster().clone(),
                self.0.authority(),
                Permission::Read,
            )
        {
            return policy.authorize(peer, alpn);
        }
        AuthDecision::Deny("exec peer lacks an operator grant".into())
    }
}

struct Incoming {
    grants: ExecPeerGrants,
    sessions: mpsc::Sender<ExecConnection>,
    permits: Arc<Semaphore>,
}

impl ProtocolHandler for Incoming {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let grants = self.grants.clone();
        let output = self.sessions.clone();
        let permit = self.permits.clone().try_acquire_owned();
        Box::pin(async move {
            let result = timeout(HANDSHAKE_TIMEOUT, async {
                let permit = permit.map_err(|_| ExecPeerError::Closed)?;
                require_hybrid(&session)?;
                let peer = HostId::from_verification_bytes(*session.peer().as_bytes());
                let verified = grants.load(peer)?.ok_or(ExecPeerError::Unauthorized)?;
                let (mut send, mut recv) = session.accept_bi().await?;
                let mut hello = [0; HELLO.len()];
                recv.read_exact(&mut hello).await?;
                if hello != *HELLO {
                    return Err(ExecPeerError::Handshake);
                }
                if !grants
                    .load(peer)?
                    .is_some_and(|current| current.revision() == verified.revision())
                {
                    return Err(ExecPeerError::Unauthorized);
                }
                let mut challenge = [0; 32];
                OsRng.fill_bytes(&mut challenge);
                send.write_all(&challenge).await?;
                let stream = FramedStream::with_max_frame_len(
                    send,
                    recv,
                    octoii_tunnel::framing::MAX_FRAME_LEN,
                )?;
                let connection = ExecConnection {
                    session: session.clone(),
                    stream,
                    challenge,
                    inbound: Some(InboundGrant {
                        grants,
                        revision: verified.revision(),
                        _permit: permit,
                    }),
                };
                connection.current_grants()?;
                output
                    .try_send(connection)
                    .map_err(|_| ExecPeerError::Closed)
            })
            .await;
            if !matches!(result, Ok(Ok(()))) {
                session.close(UNAUTHORIZED_CODE, b"exec handshake failed");
            }
        })
    }
}

#[cfg(test)]
mod tests;
