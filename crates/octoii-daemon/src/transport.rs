//! Unified transport-agnostic `octoii/v1` connection dispatcher and stream pump.
//!
//! Shared identically by local Unix Domain Socket (`server.rs`, with `SO_PEERCRED` UID
//! verification + local two-phase `OCTOII_TOKEN` auth) and remote E2EE QUIC (`tunnel.rs`,
//! with cryptographic `PeerId` grant-subject binding).

use std::sync::Arc;

use octoii_core::{ActorId, ExitReason, KernelError};
use octoii_protocol::{TerminalStreamEvent, WireFrame};
use octoii_term::TermState;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio::task::JoinHandle;

use crate::kernel::{AttachedStream, Microkernel};
use crate::runtime::SubscribedEventStream;

/// Transport-layer authenticated peer context passed to the unified frame dispatcher.
#[derive(Clone, Copy, Debug)]
pub enum PeerContext {
    /// Local Unix socket peer whose OS UID matched the daemon's effective UID (`SO_PEERCRED`).
    LocalUnix,
    /// Remote E2EE QUIC peer cryptographically authenticated to `peer_actor` (`PeerId`).
    RemoteQuic { peer_actor: ActorId, is_owner: bool },
}

/// Handles one inbound `WireFrame` from either UDS or QUIC, enforcing transport-level
/// identity binding and spawning attached PTY / event stream forwarding tasks.
pub(crate) async fn handle_inbound_frame(
    peer: PeerContext,
    frame: WireFrame,
    kernel: &Microkernel,
    tx: &mpsc::Sender<WireFrame>,
    active_streams: &Arc<AsyncMutex<Vec<JoinHandle<()>>>>,
    shutdown: &watch::Receiver<bool>,
) {
    let (id, grant_chain, proc_token, call) = match frame {
        WireFrame::Hello { .. } => {
            let _ = tx.send(WireFrame::hello()).await;
            return;
        }
        WireFrame::Request {
            id,
            grant_chain,
            proc_token,
            call,
            ..
        } => (id, grant_chain, proc_token, call),
        _ => {
            let _ = tx
                .send(WireFrame::response(
                    0,
                    Err(KernelError::eperm("unexpected frame from client")),
                ))
                .await;
            return;
        }
    };

    let (is_local_root, verified_proc_token) = match peer {
        PeerContext::LocalUnix => (true, proc_token),
        PeerContext::RemoteQuic {
            peer_actor,
            is_owner,
        } => {
            // `OCTOII_TOKEN` is strictly local-UDS-only to prevent cross-machine token theft.
            if proc_token.is_some() {
                let _ = tx
                    .send(WireFrame::response(
                        id,
                        Err(KernelError::eperm(
                            "proc_token is forbidden over remote QUIC transport",
                        )),
                    ))
                    .await;
                return;
            }
            if !is_owner {
                let subject_matches = grant_chain
                    .last()
                    .is_some_and(|leaf| leaf.claims.subject == peer_actor);
                if !subject_matches {
                    let _ = tx
                        .send(WireFrame::response(
                            id,
                            Err(KernelError::eperm(
                                "grant subject does not match authenticated QUIC peer",
                            )),
                        ))
                        .await;
                    return;
                }
            }
            (is_owner, None)
        }
    };

    let k = kernel.clone();
    let tx_reply = tx.clone();
    let streams = Arc::clone(active_streams);
    let conn_shutdown = shutdown.clone();
    tokio::spawn(async move {
        match k
            .dispatch_with_token(
                is_local_root,
                &grant_chain,
                verified_proc_token.as_deref(),
                call,
            )
            .await
        {
            Ok(outcome) => {
                let _ = tx_reply
                    .send(WireFrame::response(id, Ok(outcome.reply)))
                    .await;
                if let Some(attached) = outcome.stream {
                    let handle = spawn_terminal_stream(
                        k.clone(),
                        attached,
                        tx_reply.clone(),
                        conn_shutdown.clone(),
                    );
                    streams.lock().await.push(handle);
                }
                if let Some(events) = outcome.events {
                    let handle = spawn_event_stream(k, events, tx_reply, conn_shutdown);
                    streams.lock().await.push(handle);
                }
            }
            Err(err) => {
                let _ = tx_reply.send(WireFrame::response(id, Err(err))).await;
            }
        }
    });
}

pub(crate) fn spawn_terminal_stream(
    kernel: Microkernel,
    mut attached: AttachedStream,
    tx: mpsc::Sender<WireFrame>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let target = attached.target;
        let attachment_id = attached.attachment_id;

        if let TermState::Exited(exit) = attached.handle.info().state {
            let _ = tx
                .send(WireFrame::TerminalStream {
                    attachment_id,
                    event: TerminalStreamEvent::Exited {
                        code: exit.code,
                        reason: exit.code.map(ExitReason::Code).unwrap_or(ExitReason::Lost),
                    },
                })
                .await;
            let _ = kernel.detach_terminal(target, attachment_id).await;
            return;
        }

        loop {
            let next = tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                ev = attached.stream_rx.recv() => ev,
            };
            match next {
                Ok(ev) => {
                    let is_exit = matches!(ev, TerminalStreamEvent::Exited { .. });
                    if tx
                        .send(WireFrame::TerminalStream {
                            attachment_id,
                            event: ev,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if is_exit {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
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
                }
            }
        }
        let _ = kernel.detach_terminal(target, attachment_id).await;
    })
}

pub(crate) fn spawn_event_stream(
    kernel: Microkernel,
    mut events: SubscribedEventStream,
    tx: mpsc::Sender<WireFrame>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let sub_id = events.sub_id;
        loop {
            let next = tokio::select! {
                biased;
                _ = shutdown.changed() => None,
                ev = events.next_event() => ev,
            };
            let Some(event) = next else {
                break;
            };
            if tx
                .send(WireFrame::KernelEvent { sub_id, event })
                .await
                .is_err()
            {
                break;
            }
        }
        kernel.unwatch_events(sub_id);
    })
}
