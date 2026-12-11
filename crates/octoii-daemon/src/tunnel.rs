//! Unified `octoii/v1` E2EE QUIC transport server backed by `octoii-tunnel`.
//!
//! Uses the Node's Ed25519 identity keypair directly as the QUIC `PeerId` and runs
//! the exact same `WireFrame` (`octoii/v1`) protocol used on the local Unix socket,
//! enforcing Ed25519 `SignedGrant` chains bound to the authenticated remote `PeerId`.

use std::io;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use octoii_core::{ActorId, KernelError};
use octoii_protocol::{
    MAX_FRAME_BYTES, PROTOCOL_ALPN, WireFrame, decode_frame, encode_frame,
};
use octoii_tunnel::{
    AdmissionPolicy, AllowSet, AuthDecision, FramedStream, Keypair, PeerAddr, PeerId,
    ProtocolHandler, Router, Session, StreamPriority, Tunnel,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio::task::JoinHandle;

use crate::kernel::Microkernel;
use crate::runtime::{KernelRuntime, RevocationNotice};
use crate::transport::{PeerContext, handle_inbound_frame};

/// Connection-level QUIC admission policy enforcing `octoii/v1` ALPN, instant actor
/// revocation rejection before any stream opens, and optional explicit peer allowlisting.
struct KernelAdmissionPolicy {
    owner_peer: PeerId,
    runtime: KernelRuntime,
    allowlist: Option<AllowSet>,
}

impl AdmissionPolicy for KernelAdmissionPolicy {
    fn authorize(&self, peer: PeerId, alpn: &[u8]) -> AuthDecision {
        if alpn != PROTOCOL_ALPN {
            return AuthDecision::Deny("unsupported ALPN".into());
        }
        let actor = ActorId(peer.to_bytes());
        if self.runtime.is_actor_revoked(actor) {
            return AuthDecision::Deny("actor revoked".into());
        }
        if let Some(allowed) = &self.allowlist
            && peer != self.owner_peer
        {
            return allowed.authorize(peer, alpn);
        }
        AuthDecision::Allow
    }
}

/// Running E2EE QUIC `octoii/v1` listener bound to a `Microkernel`.
pub struct TunnelServer {
    tunnel: Tunnel,
    shutdown_tx: watch::Sender<bool>,
    serve_task: JoinHandle<()>,
    revocation_task: JoinHandle<()>,
}

impl TunnelServer {
    /// Binds an E2EE QUIC tunnel using `kernel.node().signer()` and serves `octoii/v1`.
    pub async fn bind(kernel: Microkernel) -> io::Result<Self> {
        Self::bind_with_allowlist(kernel, None).await
    }

    /// Binds an E2EE QUIC tunnel with an optional explicit `AllowSet` restricting handshake
    /// admission to the node owner and explicitly allowlisted peers (in addition to revocation checks).
    pub async fn bind_with_allowlist(
        kernel: Microkernel,
        allowlist: Option<AllowSet>,
    ) -> io::Result<Self> {
        let keypair = Keypair::from_bytes(kernel.node().signer().to_bytes());
        let owner_peer = keypair.peer_id();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let handler = OctoiiV1Handler {
            kernel: kernel.clone(),
            shutdown: shutdown_rx.clone(),
        };
        let admission = KernelAdmissionPolicy {
            owner_peer,
            runtime: kernel.runtime().clone(),
            allowlist,
        };
        let router = Router::builder()
            .admission_policy(admission)
            .route(PROTOCOL_ALPN, handler)
            .build();

        let tunnel = Tunnel::builder(keypair)
            .without_ice()
            .router(&router)
            .bind()
            .await
            .map_err(io::Error::other)?;

        let serve_tunnel = tunnel.clone();
        let serve_task = tokio::spawn(async move {
            serve_tunnel.serve(router).await;
        });

        let rev_tunnel = tunnel.clone();
        let mut rev_rx = kernel.runtime().subscribe_revocations();
        let mut rev_shutdown = shutdown_rx;
        let revocation_task = tokio::spawn(async move {
            loop {
                let notice = tokio::select! {
                    biased;
                    _ = rev_shutdown.changed() => break,
                    msg = rev_rx.recv() => match msg {
                        Ok(n) => n,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                };
                if let RevocationNotice::Actor(actor) = notice
                    && let Ok(peer) = PeerId::from_bytes(actor.0)
                {
                    rev_tunnel.disconnect(peer);
                }
            }
        });

        Ok(Self {
            tunnel,
            shutdown_tx,
            serve_task,
            revocation_task,
        })
    }

    pub fn peer_id(&self) -> PeerId {
        self.tunnel.peer_id()
    }

    pub fn addr(&self) -> PeerAddr {
        self.tunnel.addr()
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        self.revocation_task.abort();
        let _ = self.revocation_task.await;
        self.tunnel.close().await;
        self.serve_task.abort();
        let _ = self.serve_task.await;
    }
}

#[derive(Clone)]
struct OctoiiV1Handler {
    kernel: Microkernel,
    shutdown: watch::Receiver<bool>,
}

impl ProtocolHandler for OctoiiV1Handler {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let kernel = self.kernel.clone();
        let mut shutdown = self.shutdown.clone();
        Box::pin(async move {
            let remote_peer = session.peer();
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = shutdown.changed() => break,
                    bi = session.accept_bi() => bi,
                };
                let Ok((send, recv)) = accepted else {
                    break;
                };
                let _ = send.set_priority(StreamPriority::Urgent);
                let Ok(framed) = FramedStream::with_max_frame_len(send, recv, MAX_FRAME_BYTES)
                else {
                    break;
                };
                let k = kernel.clone();
                let s = shutdown.clone();
                tokio::spawn(async move {
                    if let Err(err) = serve_quic_stream(framed, remote_peer, k, s).await {
                        tracing::debug!(%err, peer = %remote_peer, "QUIC octoii/v1 stream closed");
                    }
                });
            }
        })
    }
}

async fn serve_quic_stream(
    framed: FramedStream,
    remote_peer: PeerId,
    kernel: Microkernel,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let remote_actor = ActorId(remote_peer.to_bytes());
    let is_owner = remote_peer.to_bytes() == kernel.node_id().0;

    let framed = Arc::new(AsyncMutex::new(framed));
    let (tx, mut rx) = mpsc::channel::<WireFrame>(256);

    // Multiplexed framed I/O loop: select between inbound QUIC frames and outbound replies/events.
    let active_streams = Arc::new(AsyncMutex::new(Vec::<JoinHandle<()>>::new()));

    loop {
        enum Next {
            Shutdown,
            Outbound(Option<Box<WireFrame>>),
            Inbound(Result<Option<octoii_tunnel::Frame>, octoii_tunnel::FrameError>),
        }

        let next = {
            let mut guard = framed.lock().await;
            tokio::select! {
                biased;
                _ = shutdown.changed() => Next::Shutdown,
                out = rx.recv() => Next::Outbound(out.map(Box::new)),
                inc = guard.recv() => Next::Inbound(inc),
            }
        };

        match next {
            Next::Shutdown => break,
            Next::Outbound(Some(frame)) => {
                let payload = encode_frame(&frame)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                let mut guard = framed.lock().await;
                guard
                    .send(bytes::Bytes::from(payload))
                    .await
                    .map_err(io::Error::other)?;
            }
            Next::Outbound(None) => break,
            Next::Inbound(Ok(Some(raw))) => {
                let bytes = raw.into_bytes();
                let frame = match decode_frame(&bytes) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = tx
                            .send(WireFrame::response(0, Err(KernelError::eperm(e.to_string()))))
                            .await;
                        continue;
                    }
                };
                handle_inbound_frame(
                    PeerContext::RemoteQuic {
                        peer_actor: remote_actor,
                        is_owner,
                    },
                    frame,
                    &kernel,
                    &tx,
                    &active_streams,
                    &shutdown,
                )
                .await;
            }
            Next::Inbound(Ok(None)) => break,
            Next::Inbound(Err(err)) => return Err(io::Error::other(err)),
        }
    }

    for task in active_streams.lock().await.drain(..) {
        task.abort();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{
        AccessMode, Caps, GrantBudget, GrantClaims, GrantId, GrantScope, KernelErrorCode,
        NetScope, SignedGrant,
    };
    use octoii_protocol::{RpcCall, RpcReply};
    use octoii_runtime::{Clock, LocalNode};

    #[tokio::test]
    async fn quic_e2ee_tunnel_enforces_signed_grant_peer_binding_and_instant_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let host_node = LocalNode::open(dir.path().join("host")).unwrap();
        let client_node = LocalNode::open(dir.path().join("client")).unwrap();

        let clock = Clock::fixed(50_000);
        let kernel = Microkernel::new(host_node.clone(), clock).unwrap();
        let server = TunnelServer::bind(kernel.clone()).await.unwrap();

        let client_key = Keypair::from_bytes(client_node.signer().to_bytes());
        let client_tunnel = Tunnel::builder(client_key)
            .without_ice()
            .bind()
            .await
            .unwrap();

        let session = client_tunnel
            .connect(server.addr(), PROTOCOL_ALPN)
            .await
            .unwrap();
        let (send, recv) = session.open_bi().await.unwrap();
        let mut framed = FramedStream::with_max_frame_len(send, recv, MAX_FRAME_BYTES).unwrap();

        // 1. Unauthenticated call (empty grant chain) MUST be rejected with EPERM.
        framed
            .send(bytes::Bytes::from(
                encode_frame(&WireFrame::request(1, vec![], RpcCall::NodeInfo)).unwrap(),
            ))
            .await
            .unwrap();
        let reply = decode_frame(&framed.recv().await.unwrap().unwrap().into_bytes()).unwrap();
        match reply {
            WireFrame::Response {
                id: 1,
                result: Err(err),
            } => assert_eq!(err.code, KernelErrorCode::Eperm),
            other => panic!("expected EPERM, got {other:?}"),
        }

        // 2. Host signs a READ grant bound to client_profile.root_actor().
        let grant_id = GrantId([0x77; 16]);
        let grant = SignedGrant::sign(
            GrantClaims {
                id: grant_id,
                issuer: host_node.root_actor(),
                subject: client_node.root_actor(),
                parent_grant_id: None,
                caps: Caps::READ,
                scope: GrantScope {
                    sessions: None,
                    allowed_nodes: Some([host_node.node_id()].into_iter().collect()),
                    max_access: AccessMode::ReadOnly,
                    net_scope: NetScope::None,
                    fs_scope: None,
                    allowed_secrets: Default::default(),
                },
                budget: GrantBudget::default(),
                issued_ms: 40_000,
                expires_ms: Some(90_000),
            },
            host_node.signer(),
        )
        .unwrap();

        framed
            .send(bytes::Bytes::from(
                encode_frame(&WireFrame::request(2, vec![grant.clone()], RpcCall::NodeInfo))
                    .unwrap(),
            ))
            .await
            .unwrap();
        let reply = decode_frame(&framed.recv().await.unwrap().unwrap().into_bytes()).unwrap();
        match reply {
            WireFrame::Response {
                id: 2,
                result: Ok(RpcReply::NodeInfo(info)),
            } => assert_eq!(info.node_id, host_node.node_id()),
            other => panic!("expected NodeInfo, got {other:?}"),
        }

        // 3. Instant revocation immediately blocks subsequent requests using that grant.
        kernel.runtime().revoke_grant(grant_id);
        framed
            .send(bytes::Bytes::from(
                encode_frame(&WireFrame::request(3, vec![grant], RpcCall::NodeInfo)).unwrap(),
            ))
            .await
            .unwrap();
        let reply = decode_frame(&framed.recv().await.unwrap().unwrap().into_bytes()).unwrap();
        match reply {
            WireFrame::Response {
                id: 3,
                result: Err(err),
            } => assert_eq!(err.code, KernelErrorCode::Eperm),
            other => panic!("expected revoked EPERM, got {other:?}"),
        }

        client_tunnel.close().await;
        server.shutdown().await;
    }

    #[tokio::test]
    async fn quic_hello_negotiation_live_actor_disconnect_and_admission_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let host_node = LocalNode::open(dir.path().join("host")).unwrap();
        let client_node = LocalNode::open(dir.path().join("client")).unwrap();

        let clock = Clock::fixed(60_000);
        let kernel = Microkernel::new(host_node.clone(), clock).unwrap();
        let server = TunnelServer::bind(kernel.clone()).await.unwrap();

        let client_key = Keypair::from_bytes(client_node.signer().to_bytes());
        let client_tunnel = Tunnel::builder(client_key)
            .without_ice()
            .bind()
            .await
            .unwrap();

        let session = client_tunnel
            .connect(server.addr(), PROTOCOL_ALPN)
            .await
            .unwrap();
        let (send, recv) = session
            .open_bi_with_priority(StreamPriority::Urgent)
            .await
            .unwrap();
        let mut framed = FramedStream::with_max_frame_len(send, recv, MAX_FRAME_BYTES).unwrap();

        // 1. WireFrame::Hello capability negotiation returns server features.
        framed
            .send(bytes::Bytes::from(encode_frame(&WireFrame::hello()).unwrap()))
            .await
            .unwrap();
        let hello_reply =
            decode_frame(&framed.recv().await.unwrap().unwrap().into_bytes()).unwrap();
        match hello_reply {
            WireFrame::Hello { version, features } => {
                assert_eq!(version, octoii_protocol::PROTOCOL_VERSION);
                assert!(features.iter().any(|f| f == "cbor"));
                assert!(features.iter().any(|f| f == "scoped_sandbox"));
            }
            other => panic!("expected WireFrame::Hello, got {other:?}"),
        }

        // 2. Revoking the peer Actor immediately disconnects the live QUIC session.
        kernel.runtime().revoke_actor(client_node.root_actor());
        let closed_res = tokio::time::timeout(std::time::Duration::from_secs(3), framed.recv())
            .await
            .expect("revoked QUIC peer must be disconnected promptly");
        assert!(
            matches!(closed_res, Ok(None) | Err(_)),
            "expected closed stream after actor revocation, got {closed_res:?}"
        );

        // 3. Reconnecting with the revoked actor is denied at QUIC admission before streams work.
        let reconnect = client_tunnel.connect(server.addr(), PROTOCOL_ALPN).await;
        if let Ok(sess) = reconnect {
            // Connection may complete TLS handshake then receive immediate UNAUTHORIZED_CODE close.
            let opened = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let (s, r) = sess.open_bi().await?;
                let mut f = FramedStream::with_max_frame_len(s, r, MAX_FRAME_BYTES)
                    .map_err(|_| octoii_tunnel::SessionError::ApplicationClosed { code: 0, reason: bytes::Bytes::new() })?;
                let _ = f.send(bytes::Bytes::from(encode_frame(&WireFrame::hello()).unwrap())).await;
                match f.recv().await {
                    Ok(Some(_)) => Ok(()),
                    _ => Err(octoii_tunnel::SessionError::ApplicationClosed { code: 0, reason: bytes::Bytes::new() }),
                }
            })
            .await;
            assert!(
                !matches!(opened, Ok(Ok(()))),
                "revoked actor must be rejected by KernelAdmissionPolicy"
            );
        }

        client_tunnel.close().await;
        server.shutdown().await;
    }
}
