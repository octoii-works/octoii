//! Authenticated `octoii/exec/v1` sessions over the key-addressed QUIC tunnel.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex as SyncMutex, RwLock},
    time::Duration,
};

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use octoii_core::{
    AccessMode, EndpointCandidate, HostContact, HostContactError, HostId, HostProfile, WorkspaceId,
};
use octoii_e2ee::Permission;
use octoii_runtime::HostClock;

pub(crate) mod grants;
use grants::{ExecPeerGrants, VerifiedExecPeer};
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

use crate::{LocalProfile, host_publication};
use octoii_protocol::peer::HostPublication;

pub const ALPN: &[u8] = b"octoii/exec/v1";
const HELLO: &[u8] = b"octoii/exec/v1\0";
const MAX_SESSIONS: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const GRANT_RECHECK: Duration = Duration::from_secs(1);
const PUBLIC_DELAY: Duration = Duration::from_millis(150);
const RELAY_DELAY: Duration = Duration::from_millis(350);
const DNS_TIMEOUT: Duration = Duration::from_secs(2);
const WAKE_RECONNECT_LIMIT: Duration = Duration::from_secs(20);
const RECENT_HOST_MS: u64 = 30_000;

mod discovery;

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
    #[error("no permitted route to the enrolled Host")]
    RouteUnavailable,
    #[error(transparent)]
    Contact(#[from] HostContactError),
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
pub struct ExecEndpoint(Arc<Endpoint>, Option<Arc<str>>);

struct Endpoint {
    tunnel: Tunnel,
    direct_dialer: Option<Tunnel>,
    signer: SigningKey,
    identity: HostId,
    grants: ExecPeerGrants,
    publication: HostPublication,
    directory: HostDirectory,
    clock: HostClock,
    recently_verified: SyncMutex<BTreeMap<HostId, u64>>,
    discovery: Option<discovery::Discovery>,
    incoming: Mutex<mpsc::Receiver<ExecConnection>>,
    server: JoinHandle<()>,
}

#[derive(Clone, Default)]
pub(crate) struct HostDirectory(Arc<RwLock<BTreeMap<HostId, HostContact>>>);

impl HostDirectory {
    pub(crate) fn get(&self, id: HostId) -> Option<HostContact> {
        self.0
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(&id)
            .cloned()
    }

    pub(crate) fn contains(&self, id: HostId) -> bool {
        self.0
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(&id)
    }

    pub(crate) fn contacts(&self) -> Vec<HostContact> {
        self.0
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .cloned()
            .collect()
    }

    pub(crate) fn resolve(&self, name: &str) -> io::Result<HostId> {
        let contacts = self.0.read().unwrap_or_else(|error| error.into_inner());
        let mut names = contacts
            .values()
            .filter(|contact| contact.profile.name.eq_ignore_ascii_case(name));
        let contact = names
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown Host name"))?;
        if names.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ambiguous Host name",
            ));
        }
        Ok(contact.host_id)
    }

    pub(crate) fn replace(&self, contacts: Vec<HostContact>) -> Result<(), HostContactError> {
        let mut verified = BTreeMap::new();
        for contact in contacts {
            contact.verify()?;
            if verified.insert(contact.host_id, contact).is_some() {
                return Err(HostContactError::Invalid);
            }
        }
        *self.0.write().unwrap_or_else(|error| error.into_inner()) = verified;
        Ok(())
    }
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
        let grants = ExecPeerGrants::new(profile);
        let publication = host_publication::load(profile.directory())?;
        let (sessions, incoming) = mpsc::channel(MAX_SESSIONS);
        let router = Router::builder()
            .admission_policy(ExecAdmission(grants.clone()))
            .route(
                ALPN,
                Incoming {
                    grants: grants.clone(),
                    grant_ceiling: publication.ceiling,
                    sessions,
                    permits: Arc::new(Semaphore::new(MAX_SESSIONS)),
                },
            )
            .build();
        let signer = profile.device_signer();
        let relayed = !relays.is_empty();
        let builder = Tunnel::builder(Keypair::from_bytes(signer.to_bytes())).router(&router);
        let tunnel = if relayed {
            // Configured relays are the only cloud dependencies. Avoid default
            // public STUN even on this explicitly relay-enabled transport.
            builder.stun(Vec::new()).relays(relays).bind().await?
        } else {
            builder.without_ice().relays(Vec::new()).bind().await?
        };
        let direct_dialer = if relayed {
            // Keep learned relay routes out of direct-only dials, even when a
            // relay-enabled transport has previously connected to that peer.
            Some(
                Tunnel::builder(Keypair::from_bytes(signer.to_bytes()))
                    .without_ice()
                    .relays(Vec::new())
                    .bind()
                    .await?,
            )
        } else {
            None
        };
        let identity = profile.host_id();
        let directory = HostDirectory::default();
        let discovery = discovery::Discovery::start(identity, directory.clone())
            .inspect_err(|error| tracing::debug!(%error, "LAN host discovery unavailable"))
            .ok();
        let server = tokio::spawn({
            let tunnel = tunnel.clone();
            async move { tunnel.serve(router).await }
        });
        Ok(Self(
            Arc::new(Endpoint {
                tunnel,
                direct_dialer,
                signer,
                identity,
                grants,
                publication,
                directory,
                clock: profile.clock(),
                recently_verified: SyncMutex::default(),
                discovery,
                incoming: Mutex::new(incoming),
                server,
            }),
            None,
        ))
    }

    fn direct(&self) -> &Tunnel {
        self.0.direct_dialer.as_ref().unwrap_or(&self.0.tunnel)
    }

    pub(crate) fn settings_status(&self) -> octoii_protocol::settings::MeshSettings {
        octoii_protocol::settings::MeshSettings {
            lan_discovery: self.0.discovery.is_some(),
            tailnet_bound: self.0.tunnel.addr().direct.into_iter().any(|address| {
                matches!(
                    EndpointCandidate::direct(address),
                    EndpointCandidate::Tailnet(_)
                )
            }),
            allow_relay: self.0.direct_dialer.is_some(),
        }
    }

    pub(crate) fn settings_routes(&self) -> BTreeMap<HostId, octoii_protocol::settings::PeerPath> {
        use octoii_protocol::settings::{PeerPath, PeerRoute};
        use octoii_tunnel::Via;

        let mut paths = BTreeMap::<_, PeerPath>::new();
        for tunnel in std::iter::once(&self.0.tunnel).chain(self.0.direct_dialer.iter()) {
            for (id, path) in tunnel.connected_peers() {
                let Some(path) = path else { continue };
                let host = HostId::from_verification_bytes(*id.as_bytes());
                let route = match path.via {
                    Via::Direct => PeerRoute::Direct,
                    Via::Ice => PeerRoute::Ice,
                    Via::Relay => PeerRoute::Relay,
                    Via::Custom(_) => PeerRoute::Custom,
                };
                let rtt_ms = path.rtt.as_millis().try_into().unwrap_or(u64::MAX);
                let entry = paths.entry(host).or_insert(PeerPath { route, rtt_ms });
                if rtt_ms < entry.rtt_ms {
                    *entry = PeerPath { route, rtt_ms };
                }
            }
        }
        paths
    }

    pub fn with_publish_pin(mut self, pin: String) -> Self {
        self.1 = Some(pin.into());
        self
    }

    pub(crate) fn signer(&self) -> &SigningKey {
        &self.0.signer
    }

    pub(crate) fn can_edit_name(&self) -> bool {
        self.0.publication.name.is_none()
    }

    pub(crate) fn directory(&self) -> HostDirectory {
        self.0.directory.clone()
    }

    pub fn replace_contacts(&self, contacts: Vec<HostContact>) -> Result<(), HostContactError> {
        self.0.directory.replace(contacts)?;
        self.0
            .recently_verified
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|&host, _| self.0.directory.contains(host));
        Ok(())
    }

    pub fn default_profile(&self) -> HostProfile {
        let id = self.0.identity.to_string();
        let mut profile = HostProfile {
            host_id: self.0.identity,
            name: format!("host-{}", &id[..12]),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            tags: Vec::new(),
            repos: Vec::new(),
            online: true,
            ceiling: AccessMode::ReadOnly,
            updated_at_ms: 0,
        };
        self.0.publication.apply(&mut profile);
        profile
    }

    pub(crate) fn grant_ceiling(&self) -> Option<AccessMode> {
        self.0.publication.ceiling
    }

    pub(crate) fn interface_addrs(&self) -> BTreeSet<IpAddr> {
        self.0
            .tunnel
            .addr()
            .direct
            .into_iter()
            .map(|addr| addr.ip())
            .collect()
    }

    pub fn signed_contact(
        &self,
        mut profile: HostProfile,
        pinned_endpoint: Option<String>,
        issued_ms: u64,
    ) -> Result<HostContact, HostContactError> {
        self.0.publication.apply(&mut profile);
        // Generate local capability tags from this build, independent of cached contacts.
        profile.tags.clear();
        let online = self.0.tunnel.addr();
        let allow_relay = self.0.direct_dialer.is_some();
        if let Some(discovery) = &self.0.discovery {
            discovery.announce(&online.direct);
        }
        let mut endpoints = online
            .direct
            .into_iter()
            .chain(self.0.tunnel.seen_from_outside())
            .filter(
                |addr| !matches!(addr, SocketAddr::V6(addr) if addr.ip().is_unicast_link_local()),
            )
            .map(EndpointCandidate::direct)
            .collect::<BTreeSet<_>>();
        if allow_relay {
            endpoints.extend(
                online
                    .relays
                    .into_iter()
                    .map(|relay| EndpointCandidate::Relay(relay.url.to_string())),
            );
        }
        HostContact::sign(
            profile,
            endpoints.into_iter().take(32).collect(),
            self.1.as_deref().map(str::to_owned).or(pinned_endpoint),
            allow_relay,
            issued_ms,
            &self.0.signer,
        )
    }

    pub(crate) fn enrolled(&self, id: HostId) -> bool {
        self.0.grants.load(id).is_ok_and(|record| record.is_some())
    }

    pub(crate) fn connected(&self, id: HostId) -> bool {
        let Ok(peer) = PeerId::from_bytes(id.0) else {
            return false;
        };
        let connected =
            |tunnel: &Tunnel| tunnel.connected_peers().iter().any(|(id, _)| *id == peer);
        connected(&self.0.tunnel)
            || self.0.direct_dialer.as_ref().is_some_and(connected)
            || self
                .0
                .recently_verified
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&id)
                .is_some_and(|seen| self.0.clock.now_ms().saturating_sub(*seen) <= RECENT_HOST_MS)
    }

    pub async fn reconnect_known(&self) {
        let known: Vec<_> = self
            .0
            .directory
            .contacts()
            .into_iter()
            .filter(|contact| contact.host_id != self.0.identity && self.enrolled(contact.host_id))
            .collect();
        for contact in &known {
            self.disconnect_peer(contact.host_id);
        }
        let probes =
            futures_util::stream::iter(known.into_iter().map(|contact| self.dial(contact.host_id)))
                .buffer_unordered(4)
                .for_each(|_| async {});
        let _ = timeout(WAKE_RECONNECT_LIMIT, probes).await;
    }

    pub fn disconnect_peer(&self, id: HostId) {
        if let Ok(peer) = PeerId::from_bytes(id.0) {
            self.0.tunnel.disconnect(peer);
            if let Some(direct) = &self.0.direct_dialer {
                direct.disconnect(peer);
            }
        }
        self.0
            .recently_verified
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&id);
    }

    pub async fn dial(&self, target: HostId) -> Result<ExecConnection, ExecPeerError> {
        self.dial_contact(
            &self
                .0
                .directory
                .get(target)
                .ok_or(ExecPeerError::RouteUnavailable)?,
        )
        .await
    }

    pub fn resolve(&self, name: &str) -> io::Result<HostId> {
        self.0.directory.resolve(name)
    }

    pub async fn dial_contact(
        &self,
        contact: &HostContact,
    ) -> Result<ExecConnection, ExecPeerError> {
        contact.verify()?;
        if !self.enrolled(contact.host_id) {
            return Err(ExecPeerError::Unauthorized);
        }
        let host = contact.host_id;
        let peer = PeerId::from_bytes(host.0).map_err(|_| ExecPeerError::WrongPeer)?;
        let allow_relay = contact.allow_relay && self.0.direct_dialer.is_some();
        let lan_hints = self
            .0
            .discovery
            .as_ref()
            .map_or_else(Vec::new, |discovery| discovery.candidates(host));
        if let Some(pin) = &contact.pinned_endpoint {
            let mut address = PeerAddr::new(peer);
            address.direct = pinned_addresses(contact, pin, allow_relay, &lan_hints).await?;
            return self.dial_at(self.direct(), host, address).await;
        }
        let (lan, public, relay) = route_candidates(contact, peer, allow_relay, lan_hints);
        let mut candidates = FuturesUnordered::new();
        for (address, delay, tunnel) in [
            (lan, Duration::ZERO, self.direct()),
            (public, PUBLIC_DELAY, self.direct()),
            (relay, RELAY_DELAY, &self.0.tunnel),
        ] {
            if address.direct.is_empty() && address.relays.is_empty() {
                continue;
            }
            candidates.push(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                self.dial_at(tunnel, host, address).await
            });
        }
        let mut unavailable = ExecPeerError::RouteUnavailable;
        while let Some(result) = candidates.next().await {
            match result {
                Ok(connection) => return Ok(connection),
                Err(error) => unavailable = error,
            }
        }
        Err(unavailable)
    }

    async fn dial_at(
        &self,
        tunnel: &Tunnel,
        target: HostId,
        address: PeerAddr,
    ) -> Result<ExecConnection, ExecPeerError> {
        let expected = PeerId::from_bytes(target.0).map_err(|_| ExecPeerError::WrongPeer)?;
        if address.peer != expected || expected == tunnel.peer_id() {
            return Err(ExecPeerError::WrongPeer);
        }
        let grants = self.0.grants.clone();
        let revision = grants
            .load(target)?
            .ok_or(ExecPeerError::Unauthorized)?
            .revision();
        let session = timeout(DIAL_TIMEOUT, tunnel.connect(address, ALPN))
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
            Ok((stream, challenge)) => {
                let connection = ExecConnection {
                    session,
                    stream,
                    challenge,
                    grants,
                    revision,
                    grant_ceiling: None,
                    inbound_permit: None,
                };
                connection.current_grants()?;
                if self.0.directory.contains(target) {
                    self.0
                        .recently_verified
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .insert(target, self.0.clock.now_ms());
                }
                Ok(connection)
            }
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
        if let Some(discovery) = &self.0.discovery {
            discovery.close();
        }
        self.0.tunnel.close().await;
        if let Some(direct) = &self.0.direct_dialer {
            direct.close().await;
        }
        self.0.incoming.lock().await.close();
    }
}

fn route_candidates(
    contact: &HostContact,
    peer: PeerId,
    allow_relay: bool,
    hints: Vec<SocketAddr>,
) -> (PeerAddr, PeerAddr, PeerAddr) {
    let mut lan = PeerAddr::new(peer);
    let mut public = PeerAddr::new(peer);
    let mut relay = PeerAddr::new(peer);
    lan.direct = hints;
    for candidate in &contact.endpoints {
        match candidate {
            EndpointCandidate::Lan(addr) | EndpointCandidate::Tailnet(addr) => {
                lan.direct.push(*addr)
            }
            EndpointCandidate::Public(addr) => public.direct.push(*addr),
            EndpointCandidate::Relay(url) if allow_relay => {
                if let Ok(endpoint) = url.parse() {
                    relay.relays.push(endpoint);
                }
            }
            EndpointCandidate::Relay(_) => {}
        }
    }
    lan.direct.sort_unstable();
    lan.direct.dedup();
    (lan, public, relay)
}

async fn pinned_addresses(
    contact: &HostContact,
    pin: &str,
    allow_dns: bool,
    hints: &[SocketAddr],
) -> Result<Vec<SocketAddr>, ExecPeerError> {
    if let Ok(addr) = pin.parse() {
        return Ok(vec![addr]);
    }
    let (hostname, port) = pin
        .rsplit_once(':')
        .ok_or(ExecPeerError::RouteUnavailable)?;
    let port = port.parse().map_err(|_| ExecPeerError::RouteUnavailable)?;
    if allow_dns {
        let addrs = timeout(DNS_TIMEOUT, tokio::net::lookup_host((hostname, port)))
            .await
            .map_err(|_| ExecPeerError::Timeout)??;
        let addrs: Vec<_> = addrs.take(32).collect();
        if !addrs.is_empty() {
            return Ok(addrs);
        }
    }
    // No external resolver in direct-only mode. Named pins are usable from
    // the Host's signed Tailnet candidates or local discovery of that identity.
    let (name, domain) = hostname
        .split_once('.')
        .ok_or(ExecPeerError::RouteUnavailable)?;
    if !name.eq_ignore_ascii_case(&contact.profile.name) {
        return Err(ExecPeerError::RouteUnavailable);
    }
    let addrs: Vec<_> = if domain.eq_ignore_ascii_case("local") {
        hints
            .iter()
            .map(|addr| SocketAddr::new(addr.ip(), port))
            .collect()
    } else if domain.to_ascii_lowercase().ends_with(".ts.net") {
        contact
            .endpoints
            .iter()
            .filter_map(|candidate| match candidate {
                EndpointCandidate::Tailnet(addr) => Some(SocketAddr::new(addr.ip(), port)),
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    if addrs.is_empty() {
        return Err(ExecPeerError::RouteUnavailable);
    }
    Ok(addrs)
}

pub struct ExecConnection {
    session: Session,
    stream: FramedStream,
    challenge: [u8; 32],
    grants: ExecPeerGrants,
    revision: [u8; 16],
    grant_ceiling: Option<AccessMode>,
    inbound_permit: Option<OwnedSemaphorePermit>,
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
        self.check_inbound(mode)?;
        check_workspace_grant(self.current_grants()?.as_ref(), workspace, generation, mode)
    }

    pub(crate) fn workspace_authorizer(
        &self,
        workspace: WorkspaceId,
        generation: u64,
        mode: AccessMode,
    ) -> Result<impl FnOnce() -> Result<(), ExecPeerError> + Send + 'static, ExecPeerError> {
        self.check_inbound(mode)?;
        let (session, grants, revision) =
            (self.session.clone(), self.grants.clone(), self.revision);
        Ok(move || {
            let current = current_grants(&session, &grants, revision)?;
            check_workspace_grant(&current, workspace, generation, mode)
        })
    }

    fn check_inbound(&self, mode: AccessMode) -> Result<(), ExecPeerError> {
        if self.inbound_permit.is_none() || self.grant_ceiling.is_some_and(|ceiling| mode > ceiling)
        {
            return Err(ExecPeerError::Unauthorized);
        }
        Ok(())
    }

    pub(crate) fn verify_active_grant(&self) -> Result<(), ExecPeerError> {
        self.current_grants().map(drop)
    }

    pub async fn send(&mut self, frame: Bytes) -> Result<(), ExecPeerError> {
        self.current_grants()?;
        Ok(self.stream.send(frame).await?)
    }

    pub async fn recv(&mut self) -> Result<Option<Bytes>, ExecPeerError> {
        loop {
            self.current_grants()?;
            if let Ok(frame) = timeout(GRANT_RECHECK, self.stream.recv()).await {
                self.current_grants()?;
                return Ok(frame?.map(octoii_tunnel::Frame::into_bytes));
            }
        }
    }

    fn current_grants(&self) -> Result<Arc<VerifiedExecPeer>, ExecPeerError> {
        current_grants(&self.session, &self.grants, self.revision)
    }
}

fn current_grants(
    session: &Session,
    grants: &ExecPeerGrants,
    revision: [u8; 16],
) -> Result<Arc<VerifiedExecPeer>, ExecPeerError> {
    let peer = HostId::from_verification_bytes(*session.peer().as_bytes());
    match grants.load(peer) {
        Ok(Some(grants)) if grants.revision() == revision => Ok(grants),
        _ => {
            session.close(UNAUTHORIZED_CODE, b"exec grants changed");
            Err(ExecPeerError::Unauthorized)
        }
    }
}

fn check_workspace_grant(
    grants: &VerifiedExecPeer,
    workspace: WorkspaceId,
    generation: u64,
    mode: AccessMode,
) -> Result<(), ExecPeerError> {
    if !grants
        .grant(workspace)
        .is_some_and(|grant| grant.generation == generation && mode <= grant.ceiling)
    {
        return Err(ExecPeerError::Unauthorized);
    }
    Ok(())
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
    grant_ceiling: Option<AccessMode>,
    sessions: mpsc::Sender<ExecConnection>,
    permits: Arc<Semaphore>,
}

impl ProtocolHandler for Incoming {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let grants = self.grants.clone();
        let grant_ceiling = self.grant_ceiling;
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
                    grants,
                    revision: verified.revision(),
                    grant_ceiling,
                    inbound_permit: Some(permit),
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
