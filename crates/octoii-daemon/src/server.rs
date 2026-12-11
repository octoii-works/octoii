//! Unified `octoii/v1` Unix Domain Socket server and Daemon lifecycle wrapper.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use octoii_core::{ExitReason, KernelError, NodeId};
use octoii_protocol::{
    MAX_FRAME_BYTES, TerminalStreamEvent, WireFrame, decode_frame, encode_frame,
};
use octoii_runtime::{Clock, LocalNode};
use octoii_term::{AttachFrame, EngineEvent, TermState};
use octoii_vault_proxy::server::VaultProxyServer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::kernel::{AttachedStream, Microkernel};
use crate::runtime::SubscribedEventStream;
use crate::tunnel::TunnelServer;

/// Running Octoii Ring 0 Microkernel daemon listening on its Unix Domain Socket + loopback VaultProxy.
pub struct Daemon {
    node: LocalNode,
    kernel: Microkernel,
    vault_proxy: Option<VaultProxyServer>,
    tunnel: Option<TunnelServer>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: JoinHandle<()>,
}

impl Daemon {
    pub async fn start(node: LocalNode) -> io::Result<Self> {
        Self::start_with_clock(node, Clock::system()).await
    }

    pub async fn start_with_clock(node: LocalNode, clock: Clock) -> io::Result<Self> {
        let kernel = Microkernel::new(node.clone(), clock)?;
        Self::start_with_kernel(node, kernel).await
    }

    pub async fn start_with_holder_exe(
        node: LocalNode,
        clock: Clock,
        holder_exe: PathBuf,
    ) -> io::Result<Self> {
        let kernel = Microkernel::with_holder_exe(node.clone(), clock, holder_exe)?;
        Self::start_with_kernel(node, kernel).await
    }

    async fn start_with_kernel(node: LocalNode, kernel: Microkernel) -> io::Result<Self> {
        let vault_proxy = match kernel.runtime().bind_vault_proxy().await {
            Ok(proxy) => {
                kernel.set_vault_proxy_addr(Some(format!("http://{}", proxy.local_addr())));
                Some(proxy)
            }
            Err(err) => {
                tracing::warn!(%err, "failed to bind loopback vault.proxy");
                None
            }
        };

        let sock_path = node.socket_path();
        if sock_path.exists() {
            let _ = std::fs::remove_file(&sock_path);
        }
        let listener = UnixListener::bind(&sock_path)?;
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let k = kernel.clone();
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => break,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            let conn_kernel = k.clone();
                            let conn_shutdown = shutdown_rx.clone();
                            tokio::spawn(async move {
                                if let Err(err) = serve_connection(stream, conn_kernel, conn_shutdown).await {
                                    tracing::debug!(%err, "client connection closed");
                                }
                            });
                        }
                        Err(err) => {
                            tracing::warn!(%err, "UDS accept failed");
                        }
                    }
                }
            }
        });

        Ok(Self {
            node,
            kernel,
            vault_proxy,
            tunnel: None,
            shutdown_tx,
            accept_task,
        })
    }

    /// Starts the E2EE QUIC `octoii/v1` listener backed by `octoii-tunnel` and returns its `PeerAddr`.
    pub async fn enable_tunnel(&mut self) -> io::Result<octoii_tunnel::PeerAddr> {
        if let Some(existing) = &self.tunnel {
            return Ok(existing.addr());
        }
        let server = TunnelServer::bind(self.kernel.clone()).await?;
        let addr = server.addr();
        self.tunnel = Some(server);
        Ok(addr)
    }

    pub fn tunnel_addr(&self) -> Option<octoii_tunnel::PeerAddr> {
        self.tunnel.as_ref().map(TunnelServer::addr)
    }

    pub fn node_id(&self) -> NodeId {
        self.node.node_id()
    }

    pub fn socket_path(&self) -> PathBuf {
        self.node.socket_path()
    }

    pub fn vault_proxy_addr(&self) -> Option<String> {
        self.kernel.vault_proxy_addr()
    }

    pub fn kernel(&self) -> &Microkernel {
        &self.kernel
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        self.accept_task.abort();
        let _ = self.accept_task.await;
        if let Some(tunnel) = self.tunnel {
            tunnel.shutdown().await;
        }
        if let Some(proxy) = self.vault_proxy {
            proxy.shutdown().await;
        }
        let _ = std::fs::remove_file(self.node.socket_path());
    }
}

async fn read_wire_frame(stream: &mut tokio::net::unix::OwnedReadHalf) -> io::Result<Option<WireFrame>> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds limit"),
        ));
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await?;
    let frame = decode_frame(&payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(frame))
}

async fn write_wire_frame(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    frame: &WireFrame,
) -> io::Result<()> {
    let payload = encode_frame(frame)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

async fn serve_connection(
    stream: UnixStream,
    kernel: Microkernel,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<WireFrame>(256);

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if write_wire_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    let active_streams = Arc::new(tokio::sync::Mutex::new(Vec::<JoinHandle<()>>::new()));

    loop {
        let frame = tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            next = read_wire_frame(&mut reader) => match next? {
                Some(f) => f,
                None => break,
            }
        };

        match frame {
            WireFrame::Request {
                id,
                grant_chain,
                call,
                ..
            } => {
                let k = kernel.clone();
                let tx_reply = tx.clone();
                let streams = Arc::clone(&active_streams);
                let conn_shutdown = shutdown.clone();
                tokio::spawn(async move {
                    match k.dispatch(true, &grant_chain, call).await {
                        Ok(outcome) => {
                            let _ = tx_reply.send(WireFrame::response(id, Ok(outcome.reply))).await;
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
                                let handle = spawn_event_stream(
                                    k,
                                    events,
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
                        Err(KernelError::eperm("unexpected frame from client")),
                    ))
                    .await;
            }
        }
    }

    for task in active_streams.lock().await.drain(..) {
        task.abort();
    }
    drop(tx);
    let _ = writer_task.await;
    Ok(())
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
        let mut lifecycle_rx = attached.handle.subscribe_events();
        let mut exited_info: Option<Option<i32>> = match attached.handle.info().state {
            TermState::Exited(exit) => Some(exit.code),
            _ => None,
        };

        loop {
            if let Some(code) = exited_info {
                // Drain any final PTY chunks already queued before flushing batcher & signaling exit.
                while let Ok(Some(AttachFrame::Data { bytes, .. })) = tokio::time::timeout(
                    std::time::Duration::from_millis(20),
                    attached.pty_stream.next_frame(),
                )
                .await
                {
                    let (events, _) = attached.process_chunk(&bytes, kernel.clock().now_ms());
                    for ev in events {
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
                if let Some(ev) = attached.flush_now(kernel.clock().now_ms()) {
                    let _ = tx
                        .send(WireFrame::TerminalStream {
                            attachment_id,
                            event: ev,
                        })
                        .await;
                }
                let _ = tx
                    .send(WireFrame::TerminalStream {
                        attachment_id,
                        event: TerminalStreamEvent::Exited {
                            code,
                            reason: code.map(ExitReason::Code).unwrap_or(ExitReason::Lost),
                        },
                    })
                    .await;
                break;
            }

            let now_ms = kernel.clock().now_ms();
            let pending_deadline = attached.next_deadline_ms();
            enum StreamTick {
                Shutdown,
                Frame(Option<AttachFrame>),
                Flush(u64),
                Exited(Option<i32>),
                Ignore,
            }
            let tick = if let Some(deadline) = pending_deadline {
                let wait_ms = deadline.saturating_sub(now_ms).clamp(1, 50);
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => StreamTick::Shutdown,
                    frame = attached.pty_stream.next_frame() => StreamTick::Frame(frame),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(wait_ms)) => StreamTick::Flush(deadline),
                    ev = lifecycle_rx.recv() => match ev {
                        Ok(EngineEvent::Lifecycle(TermState::Exited(exit))) => StreamTick::Exited(exit.code),
                        _ => StreamTick::Ignore,
                    },
                }
            } else {
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => StreamTick::Shutdown,
                    frame = attached.pty_stream.next_frame() => StreamTick::Frame(frame),
                    ev = lifecycle_rx.recv() => match ev {
                        Ok(EngineEvent::Lifecycle(TermState::Exited(exit))) => StreamTick::Exited(exit.code),
                        _ => StreamTick::Ignore,
                    },
                }
            };

            match tick {
                StreamTick::Shutdown => break,
                StreamTick::Ignore => continue,
                StreamTick::Exited(code) => {
                    exited_info = Some(code);
                    continue;
                }
                StreamTick::Flush(deadline) => {
                    let flush_now_ms = kernel.clock().now_ms().max(deadline);
                    if let Some(ev) = attached.poll_flush(flush_now_ms)
                        && tx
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
                StreamTick::Frame(None) => {
                    if let Some(ev) = attached.flush_now(kernel.clock().now_ms()) {
                        let _ = tx
                            .send(WireFrame::TerminalStream {
                                attachment_id,
                                event: ev,
                            })
                            .await;
                    }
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
                StreamTick::Frame(Some(AttachFrame::Data { bytes, .. })) => {
                    let (events, local_replies) =
                        attached.process_chunk(&bytes, kernel.clock().now_ms());
                    if !local_replies.is_empty() {
                        let _ = attached.handle.write_query_response(local_replies).await;
                    }
                    for ev in events {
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
                StreamTick::Frame(Some(AttachFrame::ResyncRequired)) => {
                    if let Some(ev) = attached.flush_now(kernel.clock().now_ms()) {
                        let _ = tx
                            .send(WireFrame::TerminalStream {
                                attachment_id,
                                event: ev,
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

/// Ensures a socket path exists and is reachable (helper for diagnostics/tests).
pub fn socket_exists(path: &Path) -> bool {
    path.exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{FsScope, MountMode, SessionStatus, VerifiedMount};
    use octoii_layout::SessionLayout;
    use octoii_protocol::{RpcCall, RpcReply};

    #[tokio::test]
    async fn daemon_end_to_end_session_layout_fs_read_and_metrics_over_uds() {
        let dir = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("hello.txt"), "line1\nline2\nline3\n").unwrap();

        let node = LocalNode::open(dir.path().join("node")).unwrap();
        let daemon = Daemon::start_with_clock(node, Clock::fixed(10_000))
            .await
            .unwrap();
        assert!(daemon.vault_proxy_addr().is_some());

        let stream = UnixStream::connect(daemon.socket_path()).await.unwrap();
        let (mut reader, mut writer) = stream.into_split();

        // 1. NodeInfo
        write_wire_frame(&mut writer, &WireFrame::request(1, vec![], RpcCall::NodeInfo))
            .await
            .unwrap();
        let WireFrame::Response {
            id: 1,
            result: Ok(RpcReply::NodeInfo(info)),
        } = read_wire_frame(&mut reader).await.unwrap().unwrap()
        else {
            panic!("expected NodeInfo");
        };
        assert_eq!(info.node_id, daemon.node_id());
        assert!(info.vault_proxy_addr.is_some());

        // 2. SessionCreate + SessionFsRead + SessionUpdateLayout CAS
        let mount = VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap();
        let scope = FsScope::new(ws.clone(), vec![mount]).unwrap();
        write_wire_frame(
            &mut writer,
            &WireFrame::request(
                2,
                vec![],
                RpcCall::SessionCreate {
                    title: "demo".into(),
                    fs_scope: scope,
                    tags: vec!["dev".into()],
                },
            ),
        )
        .await
        .unwrap();
        let WireFrame::Response {
            id: 2,
            result: Ok(RpcReply::Session(session)),
        } = read_wire_frame(&mut reader).await.unwrap().unwrap()
        else {
            panic!("expected Session");
        };
        assert_eq!(session.rev, 1);
        assert_eq!(session.status, SessionStatus::Active);

        // 3. SessionFsRead inside FsScope succeeds
        write_wire_frame(
            &mut writer,
            &WireFrame::request(
                3,
                vec![],
                RpcCall::SessionFsRead {
                    session_id: session.id,
                    path: PathBuf::from("hello.txt"),
                    start_line: 2,
                    max_lines: 2,
                },
            ),
        )
        .await
        .unwrap();
        let WireFrame::Response {
            id: 3,
            result: Ok(RpcReply::FileSlice(slice)),
        } = read_wire_frame(&mut reader).await.unwrap().unwrap()
        else {
            panic!("expected FileSlice");
        };
        assert_eq!(slice.content, "line2\nline3\n");
        assert_eq!(slice.total_lines, 3);

        // 4. SessionUpdateLayout CAS succeeds at rev 1 -> rev 2, conflicts on stale rev 1
        let layout = SessionLayout::new(session.id);
        write_wire_frame(
            &mut writer,
            &WireFrame::request(
                4,
                vec![],
                RpcCall::SessionUpdateLayout {
                    session_id: session.id,
                    expected_rev: 1,
                    layout: layout.clone(),
                },
            ),
        )
        .await
        .unwrap();
        let WireFrame::Response {
            id: 4,
            result: Ok(RpcReply::Session(updated)),
        } = read_wire_frame(&mut reader).await.unwrap().unwrap()
        else {
            panic!("expected updated Session");
        };
        assert_eq!(updated.rev, 2);

        write_wire_frame(
            &mut writer,
            &WireFrame::request(
                5,
                vec![],
                RpcCall::SessionUpdateLayout {
                    session_id: session.id,
                    expected_rev: 1,
                    layout,
                },
            ),
        )
        .await
        .unwrap();
        let WireFrame::Response {
            id: 5,
            result: Err(err),
        } = read_wire_frame(&mut reader).await.unwrap().unwrap()
        else {
            panic!("expected CAS conflict");
        };
        assert_eq!(err.code, octoii_core::KernelErrorCode::ErevConflict);

        // 5. NodeMetrics
        write_wire_frame(
            &mut writer,
            &WireFrame::request(6, vec![], RpcCall::NodeMetrics),
        )
        .await
        .unwrap();
        let WireFrame::Response {
            id: 6,
            result: Ok(RpcReply::NodeMetrics(metrics)),
        } = read_wire_frame(&mut reader).await.unwrap().unwrap()
        else {
            panic!("expected NodeMetrics");
        };
        assert_eq!(metrics.active_local_procs, 0);
        assert!(metrics.disk_available_percent.is_some());

        drop(reader);
        drop(writer);
        daemon.shutdown().await;
    }
}
