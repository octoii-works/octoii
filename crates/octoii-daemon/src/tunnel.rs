//! Unified `octoii/v1` E2EE QUIC transport server backed by `octoii-tunnel`.
//!
//! Uses the Node's Ed25519 identity keypair directly as the QUIC `PeerId` and runs
//! the exact same `WireFrame` (`octoii/v1`) protocol used on the local Unix socket,
//! enforcing Ed25519 `SignedGrant` chains bound to the authenticated remote `PeerId`.

use std::io;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use octoii_core::{ActorId, ExitReason, KernelError};
use octoii_protocol::{
    MAX_FRAME_BYTES, PROTOCOL_ALPN, TerminalStreamEvent, WireFrame, decode_frame, encode_frame,
};
use octoii_term::{AttachFrame, TermState};
use octoii_tunnel::{FramedStream, Keypair, PeerAddr, PeerId, ProtocolHandler, Router, Session, Tunnel};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio::task::JoinHandle;

use crate::kernel::{AttachedStream, Microkernel};

/// Running E2EE QUIC `octoii/v1` listener bound to a `Microkernel`.
pub struct TunnelServer {
    tunnel: Tunnel,
    shutdown_tx: watch::Sender<bool>,
    serve_task: JoinHandle<()>,
}

impl TunnelServer {
    /// Binds an E2EE QUIC tunnel using `kernel.profile().signer()` and serves `octoii/v1`.
    pub async fn bind(kernel: Microkernel) -> io::Result<Self> {
        let keypair = Keypair::from_bytes(kernel.profile().signer().to_bytes());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let handler = OctoiiV1Handler {
            kernel,
            shutdown: shutdown_rx,
        };
        let router = Router::builder().route(PROTOCOL_ALPN, handler).build();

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

        Ok(Self {
            tunnel,
            shutdown_tx,
            serve_task,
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
    let is_owner = remote_peer.to_bytes() == kernel.host_id().0;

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
                match frame {
                    WireFrame::Request {
                        id,
                        grant_chain,
                        call,
                        ..
                    } => {
                        // Bind delegated grant leaf subject to the cryptographically authenticated QUIC PeerId.
                        if !is_owner {
                            let subject_matches = grant_chain
                                .last()
                                .is_some_and(|leaf| leaf.claims.subject == remote_actor);
                            if !subject_matches {
                                let _ = tx
                                    .send(WireFrame::response(
                                        id,
                                        Err(KernelError::eperm(
                                            "grant subject does not match authenticated QUIC peer",
                                        )),
                                    ))
                                    .await;
                                continue;
                            }
                        }

                        let k = kernel.clone();
                        let tx_reply = tx.clone();
                        let streams = Arc::clone(&active_streams);
                        let conn_shutdown = shutdown.clone();
                        tokio::spawn(async move {
                            match k.dispatch(is_owner, &grant_chain, call).await {
                                Ok(outcome) => {
                                    let _ = tx_reply
                                        .send(WireFrame::response(id, Ok(outcome.reply)))
                                        .await;
                                    if let Some(attached) = outcome.stream {
                                        let handle = spawn_quic_terminal_stream(
                                            k,
                                            attached,
                                            tx_reply,
                                            conn_shutdown,
                                        );
                                        streams.lock().await.push(handle);
                                    }
                                }
                                Err(err) => {
                                    let _ = tx_reply.send(WireFrame::response(id, Err(err))).await;
                                }
                            }
                        });
                    }
                    _ => {
                        let _ = tx
                            .send(WireFrame::response(
                                0,
                                Err(KernelError::eperm("unexpected frame from peer")),
                            ))
                            .await;
                    }
                }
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

fn spawn_quic_terminal_stream(
    kernel: Microkernel,
    mut attached: AttachedStream,
    tx: mpsc::Sender<WireFrame>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let target = attached.target;
        let attachment_id = attached.attachment_id;
        loop {
            let next = tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                frame = attached.pty_stream.next_frame() => frame,
            };
            let Some(frame) = next else {
                if let TermState::Exited(exit) = attached.handle.info().state {
                    let _ = tx
                        .send(WireFrame::TerminalStream {
                            attachment_id,
                            event: TerminalStreamEvent::Exited {
                                code: exit.code,
                                reason: exit
                                    .code
                                    .map(ExitReason::Code)
                                    .unwrap_or(ExitReason::Lost),
                            },
                        })
                        .await;
                }
                break;
            };
            match frame {
                AttachFrame::Data { bytes, .. } => {
                    for ev in kernel.process_stream_chunk(target, &bytes) {
                        if tx
                            .send(WireFrame::TerminalStream {
                                attachment_id,
                                event: ev,
                            })
                            .await
                            .is_err()
                        {
                            let _ = kernel.detach_terminal(target, attachment_id).await;
                            return;
                        }
                    }
                }
                AttachFrame::ResyncRequired => break,
            }
        }
        let _ = kernel.detach_terminal(target, attachment_id).await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{
        AccessMode, Caps, GrantBudget, GrantClaims, GrantId, GrantScope, KernelErrorCode,
        NetScope, SignedGrant,
    };
    use octoii_protocol::{RpcCall, RpcReply};
    use octoii_runtime::{HostClock, NodeProfile};

    #[tokio::test]
    async fn quic_e2ee_tunnel_enforces_signed_grant_peer_binding_and_instant_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let host_profile = NodeProfile::open(dir.path().join("host")).unwrap();
        let client_profile = NodeProfile::open(dir.path().join("client")).unwrap();

        let clock = HostClock::fixed(50_000);
        let kernel = Microkernel::new(host_profile.clone(), clock).unwrap();
        let server = TunnelServer::bind(kernel.clone()).await.unwrap();

        let client_key = Keypair::from_bytes(client_profile.signer().to_bytes());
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
                issuer: host_profile.root_actor(),
                subject: client_profile.root_actor(),
                parent_grant_id: None,
                caps: Caps::READ,
                scope: GrantScope {
                    sessions: None,
                    allowed_nodes: Some([host_profile.host_id()].into_iter().collect()),
                    max_access: AccessMode::ReadOnly,
                    net_scope: NetScope::None,
                    fs_scope: None,
                    allowed_secrets: Default::default(),
                },
                budget: GrantBudget::default(),
                issued_ms: 40_000,
                expires_ms: Some(90_000),
            },
            host_profile.signer(),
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
            } => assert_eq!(info.host_id, host_profile.host_id()),
            other => panic!("expected NodeInfo, got {other:?}"),
        }

        // 3. Instant revocation immediately blocks subsequent requests using that grant.
        kernel.ring0().revoke_grant(grant_id);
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
}
