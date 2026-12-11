//! Multiplexed async Rust client for the Octoii Ring 0 microkernel (`octoii/v1`).

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use octoii_core::{
    FsScope, KernelError, ProcId, ProcInstance, PtySize, Ring0Session, SessionId, SessionStatus,
    SignedGrant, SizeClaimMode, SizeOwnerSnapshot, TerminalAttachmentId, TerminalKey, TerminalRole,
};
use octoii_layout::SessionLayout;
use octoii_protocol::{
    FileSlice, MAX_FRAME_BYTES, NodeInfo, NodeMetrics, PROTOCOL_ALPN, ProcView, RpcCall, RpcReply,
    SpawnProcRequest, TerminalAttached, TerminalStreamEvent, WireFrame, decode_frame, encode_frame,
};
use octoii_stream::checkpoint::HistoryPage;
use octoii_tunnel::{FramedStream, PeerAddr, Tunnel};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(String),
    #[error("kernel error: {0}")]
    Kernel(#[from] KernelError),
    #[error("unexpected reply variant from daemon")]
    UnexpectedReply,
    #[error("connection closed")]
    Closed,
}

type PendingMap = HashMap<u64, oneshot::Sender<Result<RpcReply, KernelError>>>;
type StreamMap = HashMap<TerminalAttachmentId, mpsc::UnboundedSender<TerminalStreamEvent>>;
type PendingStreamRxMap =
    HashMap<TerminalAttachmentId, mpsc::UnboundedReceiver<TerminalStreamEvent>>;

fn dispatch_inbound_frame(
    frame: WireFrame,
    pending: &Mutex<PendingMap>,
    streams: &Mutex<StreamMap>,
    pending_rxs: &Mutex<PendingStreamRxMap>,
) {
    match frame {
        WireFrame::Response { id, result } => {
            if let Ok(RpcReply::Attached(ref attached)) = result {
                let (stx, srx) = mpsc::unbounded_channel();
                if let Ok(mut map) = streams.lock() {
                    map.insert(attached.attachment_id, stx);
                }
                if let Ok(mut rxs) = pending_rxs.lock() {
                    rxs.insert(attached.attachment_id, srx);
                }
            }
            if let Ok(mut map) = pending.lock()
                && let Some(waiter) = map.remove(&id)
            {
                let _ = waiter.send(result);
            }
        }
        WireFrame::TerminalStream {
            attachment_id,
            event,
        } => {
            if let Ok(mut map) = streams.lock()
                && let Some(sub) = map.get(&attachment_id)
                && sub.send(event).is_err()
            {
                map.remove(&attachment_id);
            }
        }
        WireFrame::Request { .. } => {}
    }
}

/// Connected `octoii/v1` client supporting concurrent RPCs and live terminal streams.
#[derive(Clone)]
pub struct OctoiiClient {
    tx: mpsc::Sender<WireFrame>,
    pending: Arc<Mutex<PendingMap>>,
    streams: Arc<Mutex<StreamMap>>,
    pending_rxs: Arc<Mutex<PendingStreamRxMap>>,
    next_id: Arc<AtomicU64>,
    grant_chain: Arc<Vec<SignedGrant>>,
}

impl OctoiiClient {
    pub async fn connect(socket_path: impl AsRef<Path>) -> Result<Self, ClientError> {
        Self::connect_with_grants(socket_path, Vec::new()).await
    }

    pub async fn connect_with_grants(
        socket_path: impl AsRef<Path>,
        grant_chain: Vec<SignedGrant>,
    ) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(socket_path.as_ref()).await?;
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<WireFrame>(256);
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let streams: Arc<Mutex<StreamMap>> = Arc::new(Mutex::new(HashMap::new()));
        let pending_rxs: Arc<Mutex<PendingStreamRxMap>> = Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                let Ok(payload) = encode_frame(&frame) else {
                    break;
                };
                let Ok(len) = u32::try_from(payload.len()) else {
                    break;
                };
                if writer.write_all(&len.to_be_bytes()).await.is_err()
                    || writer.write_all(&payload).await.is_err()
                    || writer.flush().await.is_err()
                {
                    break;
                }
            }
        });

        let pending_reader = Arc::clone(&pending);
        let streams_reader = Arc::clone(&streams);
        let pending_rxs_reader = Arc::clone(&pending_rxs);
        tokio::spawn(async move {
            loop {
                let mut len_buf = [0u8; 4];
                if reader.read_exact(&mut len_buf).await.is_err() {
                    break;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                if len > MAX_FRAME_BYTES {
                    break;
                }
                let mut payload = vec![0u8; len];
                if reader.read_exact(&mut payload).await.is_err() {
                    break;
                }
                let Ok(frame) = decode_frame(&payload) else {
                    break;
                };
                dispatch_inbound_frame(
                    frame,
                    &pending_reader,
                    &streams_reader,
                    &pending_rxs_reader,
                );
            }
            if let Ok(mut map) = pending_reader.lock() {
                map.clear();
            }
            if let Ok(mut map) = streams_reader.lock() {
                map.clear();
            }
            if let Ok(mut map) = pending_rxs_reader.lock() {
                map.clear();
            }
        });

        Ok(Self {
            tx,
            pending,
            streams,
            pending_rxs,
            next_id: Arc::new(AtomicU64::new(1)),
            grant_chain: Arc::new(grant_chain),
        })
    }

    /// Connects to a remote Node over `octoii-tunnel` E2EE QUIC using unified `octoii/v1`.
    pub async fn connect_tunnel(
        tunnel: &Tunnel,
        peer: PeerAddr,
        grant_chain: Vec<SignedGrant>,
    ) -> Result<Self, ClientError> {
        let session = tunnel
            .connect(peer, PROTOCOL_ALPN)
            .await
            .map_err(|e| ClientError::Wire(e.to_string()))?;
        let (send, recv) = session
            .open_bi()
            .await
            .map_err(|e| ClientError::Wire(e.to_string()))?;
        let mut framed = FramedStream::with_max_frame_len(send, recv, MAX_FRAME_BYTES)
            .map_err(|e| ClientError::Wire(e.to_string()))?;

        let (tx, mut rx) = mpsc::channel::<WireFrame>(256);
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let streams: Arc<Mutex<StreamMap>> = Arc::new(Mutex::new(HashMap::new()));
        let pending_rxs: Arc<Mutex<PendingStreamRxMap>> = Arc::new(Mutex::new(HashMap::new()));

        let pending_loop = Arc::clone(&pending);
        let streams_loop = Arc::clone(&streams);
        let pending_rxs_loop = Arc::clone(&pending_rxs);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    out = rx.recv() => {
                        let Some(frame) = out else { break };
                        let Ok(payload) = encode_frame(&frame) else { break };
                        if framed.send(bytes::Bytes::from(payload)).await.is_err() {
                            break;
                        }
                    }
                    inc = framed.recv() => {
                        let Ok(Some(raw)) = inc else { break };
                        let Ok(frame) = decode_frame(&raw.into_bytes()) else { break };
                        dispatch_inbound_frame(
                            frame,
                            &pending_loop,
                            &streams_loop,
                            &pending_rxs_loop,
                        );
                    }
                }
            }
            if let Ok(mut map) = pending_loop.lock() {
                map.clear();
            }
            if let Ok(mut map) = streams_loop.lock() {
                map.clear();
            }
            if let Ok(mut map) = pending_rxs_loop.lock() {
                map.clear();
            }
        });

        Ok(Self {
            tx,
            pending,
            streams,
            pending_rxs,
            next_id: Arc::new(AtomicU64::new(1)),
            grant_chain: Arc::new(grant_chain),
        })
    }

    pub async fn call(&self, call: RpcCall) -> Result<RpcReply, ClientError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().map_err(|_| ClientError::Closed)?;
            map.insert(id, reply_tx);
        }
        let frame = WireFrame::request(id, (*self.grant_chain).clone(), call);
        if self.tx.send(frame).await.is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(ClientError::Closed);
        }
        let res = reply_rx.await.map_err(|_| ClientError::Closed)?;
        Ok(res?)
    }

    pub async fn node_info(&self) -> Result<NodeInfo, ClientError> {
        match self.call(RpcCall::NodeInfo).await? {
            RpcReply::NodeInfo(info) => Ok(info),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn node_metrics(&self) -> Result<NodeMetrics, ClientError> {
        match self.call(RpcCall::NodeMetrics).await? {
            RpcReply::NodeMetrics(m) => Ok(m),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn session_create(
        &self,
        title: impl Into<String>,
        fs_scope: FsScope,
        tags: Vec<String>,
    ) -> Result<Ring0Session, ClientError> {
        match self
            .call(RpcCall::SessionCreate {
                title: title.into(),
                fs_scope,
                tags,
            })
            .await?
        {
            RpcReply::Session(s) => Ok(s),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn session_list(&self) -> Result<Vec<Ring0Session>, ClientError> {
        match self.call(RpcCall::SessionList).await? {
            RpcReply::Sessions(list) => Ok(list),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn session_get(&self, session_id: SessionId) -> Result<Ring0Session, ClientError> {
        match self.call(RpcCall::SessionGet { session_id }).await? {
            RpcReply::Session(s) => Ok(s),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn session_update_state(
        &self,
        session_id: SessionId,
        expected_rev: u64,
        status: SessionStatus,
    ) -> Result<Ring0Session, ClientError> {
        match self
            .call(RpcCall::SessionUpdateState {
                session_id,
                expected_rev,
                status,
            })
            .await?
        {
            RpcReply::Session(s) => Ok(s),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn session_update_layout(
        &self,
        session_id: SessionId,
        expected_rev: u64,
        layout: SessionLayout,
    ) -> Result<Ring0Session, ClientError> {
        match self
            .call(RpcCall::SessionUpdateLayout {
                session_id,
                expected_rev,
                layout,
            })
            .await?
        {
            RpcReply::Session(s) => Ok(s),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn session_fs_read(
        &self,
        session_id: SessionId,
        path: PathBuf,
        start_line: u32,
        max_lines: u16,
    ) -> Result<FileSlice, ClientError> {
        match self
            .call(RpcCall::SessionFsRead {
                session_id,
                path,
                start_line,
                max_lines,
            })
            .await?
        {
            RpcReply::FileSlice(slice) => Ok(slice),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_spawn(&self, req: SpawnProcRequest) -> Result<ProcView, ClientError> {
        match self.call(RpcCall::ProcSpawn(req)).await? {
            RpcReply::Proc(proc_view) => Ok(proc_view),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_list(
        &self,
        session_id: Option<SessionId>,
    ) -> Result<Vec<ProcView>, ClientError> {
        match self.call(RpcCall::ProcList { session_id }).await? {
            RpcReply::Procs(list) => Ok(list),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_stop(
        &self,
        target: ProcInstance,
        cascade: bool,
    ) -> Result<Vec<ProcInstance>, ClientError> {
        match self.call(RpcCall::ProcStop { target, cascade }).await? {
            RpcReply::Stopped(stopped) => Ok(stopped),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_pause(&self, target: ProcInstance) -> Result<(), ClientError> {
        match self.call(RpcCall::ProcPause { target }).await? {
            RpcReply::Ack => Ok(()),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_resume(&self, target: ProcInstance) -> Result<(), ClientError> {
        match self.call(RpcCall::ProcResume { target }).await? {
            RpcReply::Ack => Ok(()),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_wait(
        &self,
        waiter: Option<ProcId>,
        targets: Vec<ProcInstance>,
        timeout_ms: Option<u64>,
    ) -> Result<ProcView, ClientError> {
        match self
            .call(RpcCall::ProcWait {
                waiter,
                targets,
                timeout_ms,
            })
            .await?
        {
            RpcReply::Proc(view) => Ok(view),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn terminal_attach(
        &self,
        target: ProcInstance,
        role: TerminalRole,
        initial_size: Option<PtySize>,
    ) -> Result<(TerminalAttached, mpsc::UnboundedReceiver<TerminalStreamEvent>), ClientError> {
        let attached = match self
            .call(RpcCall::TerminalAttach {
                target,
                role,
                initial_size,
            })
            .await?
        {
            RpcReply::Attached(a) => a,
            _ => return Err(ClientError::UnexpectedReply),
        };
        let rx = if let Ok(mut rxs) = self.pending_rxs.lock()
            && let Some(rx) = rxs.remove(&attached.attachment_id)
        {
            rx
        } else {
            let (tx, rx) = mpsc::unbounded_channel();
            if let Ok(mut map) = self.streams.lock() {
                map.insert(attached.attachment_id, tx);
            }
            rx
        };
        Ok((attached, rx))
    }

    pub async fn terminal_detach(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
    ) -> Result<(), ClientError> {
        if let Ok(mut map) = self.streams.lock() {
            map.remove(&attachment_id);
        }
        match self
            .call(RpcCall::TerminalDetach {
                target,
                attachment_id,
            })
            .await?
        {
            RpcReply::Ack => Ok(()),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn terminal_input(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
        keys: Vec<TerminalKey>,
    ) -> Result<(), ClientError> {
        match self
            .call(RpcCall::TerminalInput {
                target,
                attachment_id,
                keys,
            })
            .await?
        {
            RpcReply::Ack => Ok(()),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn terminal_claim_size(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
        mode: SizeClaimMode,
        size: PtySize,
    ) -> Result<SizeOwnerSnapshot, ClientError> {
        match self
            .call(RpcCall::TerminalClaimSize {
                target,
                attachment_id,
                mode,
                size,
            })
            .await?
        {
            RpcReply::SizeOwner(snap) => Ok(snap),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn terminal_release_size(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
    ) -> Result<SizeOwnerSnapshot, ClientError> {
        match self
            .call(RpcCall::TerminalReleaseSize {
                target,
                attachment_id,
            })
            .await?
        {
            RpcReply::SizeOwner(snap) => Ok(snap),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn terminal_history(
        &self,
        target: ProcInstance,
        before_line: u64,
        max_lines: u16,
    ) -> Result<HistoryPage, ClientError> {
        match self
            .call(RpcCall::TerminalHistory {
                target,
                before_line,
                max_lines,
            })
            .await?
        {
            RpcReply::History(page) => Ok(page),
            _ => Err(ClientError::UnexpectedReply),
        }
    }
}
