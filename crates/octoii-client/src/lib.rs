//! Multiplexed async Rust client for the Octoii Ring 0 microkernel (`octoii/v1`).

#![forbid(unsafe_code)]

pub mod outbox;

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use octoii_core::{
    ArtifactBlob, ArtifactMeta, AskId, AskRecord, EventSubId, FsScope, GrepMatch, GrepQuery,
    KernelError, KernelEvent, ProcId, ProcInstance, ProcReadSnapshot, PtySize, QueueItem,
    QueueItemId, Session, SessionId, SessionStatus, SignedGrant, SizeClaimMode, SizeOwnerSnapshot,
    StopSignal, TerminalAttachmentId, TerminalKey, TerminalRole,
};
use octoii_layout::SessionLayout;
use octoii_protocol::{
    EventSubscription, FileSlice, MAX_FRAME_BYTES, NodeInfo, NodeMetrics, OpenAskRequest,
    PROTOCOL_ALPN, PipeChunk, ProcView, RpcCall, RpcReply, SendProcMessageRequest,
    SpawnProcRequest, TerminalAttached, TerminalStreamEvent, WireFrame, decode_frame,
    encode_frame,
};
use octoii_stream::checkpoint::HistoryPage;
use octoii_tunnel::{FramedStream, PeerAddr, StreamPriority, Tunnel};
pub use outbox::{Outbox, OutboxAction, OutboxEntry, OutboxFlushReport};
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
type EventStreamMap = HashMap<EventSubId, mpsc::UnboundedSender<KernelEvent>>;
type PendingEventRxMap = HashMap<EventSubId, mpsc::UnboundedReceiver<KernelEvent>>;

#[derive(Clone, Default)]
struct ClientMux {
    closed: Arc<AtomicBool>,
    hello_waiter: Arc<Mutex<Option<oneshot::Sender<Vec<String>>>>>,
    pending: Arc<Mutex<PendingMap>>,
    streams: Arc<Mutex<StreamMap>>,
    pending_rxs: Arc<Mutex<PendingStreamRxMap>>,
    event_streams: Arc<Mutex<EventStreamMap>>,
    pending_event_rxs: Arc<Mutex<PendingEventRxMap>>,
}

impl ClientMux {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
    fn dispatch_inbound(&self, frame: WireFrame) {
        match frame {
            WireFrame::Response { id, result } => {
                match &result {
                    Ok(RpcReply::Attached(attached)) => {
                        let (stx, srx) = mpsc::unbounded_channel();
                        if let Ok(mut map) = self.streams.lock() {
                            map.insert(attached.attachment_id, stx);
                        }
                        if let Ok(mut rxs) = self.pending_rxs.lock() {
                            rxs.insert(attached.attachment_id, srx);
                        }
                    }
                    Ok(RpcReply::EventSubscribed(sub)) => {
                        let (etx, erx) = mpsc::unbounded_channel();
                        if let Ok(mut map) = self.event_streams.lock() {
                            map.insert(sub.sub_id, etx);
                        }
                        if let Ok(mut rxs) = self.pending_event_rxs.lock() {
                            rxs.insert(sub.sub_id, erx);
                        }
                    }
                    _ => {}
                }
                if let Ok(mut map) = self.pending.lock()
                    && let Some(waiter) = map.remove(&id)
                {
                    let _ = waiter.send(result);
                }
            }
            WireFrame::TerminalStream {
                attachment_id,
                event,
            } => {
                if let Ok(mut map) = self.streams.lock()
                    && let Some(sub) = map.get(&attachment_id)
                    && sub.send(event).is_err()
                {
                    map.remove(&attachment_id);
                }
            }
            WireFrame::KernelEvent { sub_id, event } => {
                if let Ok(mut map) = self.event_streams.lock()
                    && let Some(sub) = map.get(&sub_id)
                    && sub.send(event).is_err()
                {
                    map.remove(&sub_id);
                }
            }
            WireFrame::Hello { features, .. } => {
                if let Ok(mut slot) = self.hello_waiter.lock()
                    && let Some(waiter) = slot.take()
                {
                    let _ = waiter.send(features);
                }
            }
            WireFrame::Request { .. } => {}
        }
    }

    fn clear_all(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut slot) = self.hello_waiter.lock() {
            slot.take();
        }
        if let Ok(mut map) = self.pending.lock() {
            map.clear();
        }
        if let Ok(mut map) = self.streams.lock() {
            map.clear();
        }
        if let Ok(mut map) = self.pending_rxs.lock() {
            map.clear();
        }
        if let Ok(mut map) = self.event_streams.lock() {
            map.clear();
        }
        if let Ok(mut map) = self.pending_event_rxs.lock() {
            map.clear();
        }
    }
}

/// Connected `octoii/v1` client supporting concurrent RPCs, event streams, and live terminals.
#[derive(Clone)]
pub struct OctoiiClient {
    tx: mpsc::Sender<WireFrame>,
    mux: ClientMux,
    next_id: Arc<AtomicU64>,
    grant_chain: Arc<Vec<SignedGrant>>,
    proc_token: Arc<Option<String>>,
}

impl OctoiiClient {
    pub async fn connect(socket_path: impl AsRef<Path>) -> Result<Self, ClientError> {
        Self::connect_with_grants(socket_path, Vec::new()).await
    }

    /// Connects to the local UDS daemon, automatically presenting `$OCTOII_TOKEN` if set
    /// in the environment (RFC-0003 §1 child-process identity auto-detection).
    pub async fn connect_auto(socket_path: impl AsRef<Path>) -> Result<Self, ClientError> {
        match std::env::var("OCTOII_TOKEN") {
            Ok(tok) if !tok.is_empty() => Self::connect_with_proc_token(socket_path, tok).await,
            _ => Self::connect(socket_path).await,
        }
    }

    /// Connects to the local UDS daemon authenticated as a spawned child `Proc` via `OCTOII_TOKEN`.
    pub async fn connect_with_proc_token(
        socket_path: impl AsRef<Path>,
        proc_token: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Self::connect_unix_inner(socket_path, Vec::new(), Some(proc_token.into())).await
    }

    pub async fn connect_with_grants(
        socket_path: impl AsRef<Path>,
        grant_chain: Vec<SignedGrant>,
    ) -> Result<Self, ClientError> {
        Self::connect_unix_inner(socket_path, grant_chain, None).await
    }

    async fn connect_unix_inner(
        socket_path: impl AsRef<Path>,
        grant_chain: Vec<SignedGrant>,
        proc_token: Option<String>,
    ) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(socket_path.as_ref()).await?;
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<WireFrame>(256);
        let mux = ClientMux::default();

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

        let reader_mux = mux.clone();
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
                reader_mux.dispatch_inbound(frame);
            }
            reader_mux.clear_all();
        });

        Ok(Self {
            tx,
            mux,
            next_id: Arc::new(AtomicU64::new(1)),
            grant_chain: Arc::new(grant_chain),
            proc_token: Arc::new(proc_token),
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
            .open_bi_with_priority(StreamPriority::Urgent)
            .await
            .map_err(|e| ClientError::Wire(e.to_string()))?;
        let mut framed = FramedStream::with_max_frame_len(send, recv, MAX_FRAME_BYTES)
            .map_err(|e| ClientError::Wire(e.to_string()))?;

        let (tx, mut rx) = mpsc::channel::<WireFrame>(256);
        let mux = ClientMux::default();

        let loop_mux = mux.clone();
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
                        loop_mux.dispatch_inbound(frame);
                    }
                }
            }
            loop_mux.clear_all();
        });

        Ok(Self {
            tx,
            mux,
            next_id: Arc::new(AtomicU64::new(1)),
            grant_chain: Arc::new(grant_chain),
            proc_token: Arc::new(None),
        })
    }

    /// Performs an optional `octoii/v1` `WireFrame::Hello` capability negotiation handshake
    /// and returns the server's advertised feature flags.
    pub async fn negotiate_hello(&self) -> Result<Vec<String>, ClientError> {
        if self.mux.is_closed() {
            return Err(ClientError::Closed);
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut slot = self
                .mux
                .hello_waiter
                .lock()
                .map_err(|_| ClientError::Closed)?;
            if self.mux.is_closed() {
                return Err(ClientError::Closed);
            }
            *slot = Some(tx);
        }
        if self.tx.send(WireFrame::hello()).await.is_err() {
            if let Ok(mut slot) = self.mux.hello_waiter.lock() {
                slot.take();
            }
            return Err(ClientError::Closed);
        }
        rx.await.map_err(|_| ClientError::Closed)
    }

    pub async fn call(&self, call: RpcCall) -> Result<RpcReply, ClientError> {
        if self.mux.is_closed() {
            return Err(ClientError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel();
        {
            let mut map = self.mux.pending.lock().map_err(|_| ClientError::Closed)?;
            if self.mux.is_closed() {
                return Err(ClientError::Closed);
            }
            map.insert(id, reply_tx);
        }
        let frame = match self.proc_token.as_ref() {
            Some(tok) => WireFrame::proc_request(id, tok.clone(), call),
            None => WireFrame::request(id, (*self.grant_chain).clone(), call),
        };
        if self.tx.send(frame).await.is_err() {
            if let Ok(mut map) = self.mux.pending.lock() {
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
    ) -> Result<Session, ClientError> {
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

    pub async fn session_list(&self) -> Result<Vec<Session>, ClientError> {
        match self.call(RpcCall::SessionList).await? {
            RpcReply::Sessions(list) => Ok(list),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn session_get(&self, session_id: SessionId) -> Result<Session, ClientError> {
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
    ) -> Result<Session, ClientError> {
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
    ) -> Result<Session, ClientError> {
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

    pub async fn proc_get(&self, target: ProcInstance) -> Result<ProcView, ClientError> {
        match self.call(RpcCall::ProcGet { target }).await? {
            RpcReply::Proc(view) => Ok(view),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_stop(
        &self,
        target: ProcInstance,
        signal: StopSignal,
        cascade: bool,
    ) -> Result<Vec<ProcInstance>, ClientError> {
        match self
            .call(RpcCall::ProcStop {
                target,
                signal,
                cascade,
            })
            .await?
        {
            RpcReply::Stopped(stopped) => Ok(stopped),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_read(
        &self,
        target: ProcInstance,
        history_lines: u16,
    ) -> Result<ProcReadSnapshot, ClientError> {
        match self
            .call(RpcCall::ProcRead {
                target,
                history_lines,
            })
            .await?
        {
            RpcReply::ProcSnapshot(snapshot) => Ok(snapshot),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_grep(
        &self,
        target: ProcInstance,
        query: GrepQuery,
    ) -> Result<Vec<GrepMatch>, ClientError> {
        match self.call(RpcCall::ProcGrep { target, query }).await? {
            RpcReply::GrepMatches(matches) => Ok(matches),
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

    pub async fn proc_pipe_write(
        &self,
        target: ProcInstance,
        bytes: Vec<u8>,
        close_stdin: bool,
    ) -> Result<(), ClientError> {
        match self
            .call(RpcCall::ProcPipeWrite {
                target,
                bytes,
                close_stdin,
            })
            .await?
        {
            RpcReply::Ack => Ok(()),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_pipe_read(
        &self,
        target: ProcInstance,
        max_bytes: u32,
        timeout_ms: Option<u64>,
    ) -> Result<PipeChunk, ClientError> {
        match self
            .call(RpcCall::ProcPipeRead {
                target,
                max_bytes,
                timeout_ms,
            })
            .await?
        {
            RpcReply::PipeChunk(chunk) => Ok(chunk),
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
        let rx = if let Ok(mut rxs) = self.mux.pending_rxs.lock()
            && let Some(rx) = rxs.remove(&attached.attachment_id)
        {
            rx
        } else if self.mux.is_closed() {
            return Err(ClientError::Closed);
        } else {
            let (tx, rx) = mpsc::unbounded_channel();
            if let Ok(mut map) = self.mux.streams.lock() {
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
        if let Ok(mut map) = self.mux.streams.lock() {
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
        self.terminal_input_with_prompt(target, attachment_id, keys, None)
            .await
    }

    /// Sends raw terminal keys while atomically validating an `OSC 7900 prompt` ID
    /// (`EREV_CONFLICT` if the prompt has already been dismissed or superseded).
    pub async fn terminal_input_with_prompt(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
        keys: Vec<TerminalKey>,
        expected_prompt_id: Option<String>,
    ) -> Result<(), ClientError> {
        match self
            .call(RpcCall::TerminalInput {
                target,
                attachment_id,
                keys,
                expected_prompt_id,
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

    pub async fn events_watch(
        &self,
        after_seq: u64,
        session_id: Option<SessionId>,
    ) -> Result<(EventSubscription, mpsc::UnboundedReceiver<KernelEvent>), ClientError> {
        let sub = match self
            .call(RpcCall::EventsWatch {
                after_seq,
                session_id,
            })
            .await?
        {
            RpcReply::EventSubscribed(s) => s,
            _ => return Err(ClientError::UnexpectedReply),
        };
        let rx = if let Ok(mut rxs) = self.mux.pending_event_rxs.lock()
            && let Some(rx) = rxs.remove(&sub.sub_id)
        {
            rx
        } else if self.mux.is_closed() {
            return Err(ClientError::Closed);
        } else {
            let (tx, rx) = mpsc::unbounded_channel();
            if let Ok(mut map) = self.mux.event_streams.lock() {
                map.insert(sub.sub_id, tx);
            }
            rx
        };
        Ok((sub, rx))
    }

    pub async fn events_unwatch(&self, sub_id: EventSubId) -> Result<(), ClientError> {
        if let Ok(mut map) = self.mux.event_streams.lock() {
            map.remove(&sub_id);
        }
        match self.call(RpcCall::EventsUnwatch { sub_id }).await? {
            RpcReply::Ack => Ok(()),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn ask_request(&self, req: OpenAskRequest) -> Result<AskRecord, ClientError> {
        match self.call(RpcCall::AskRequest(req)).await? {
            RpcReply::Ask(record) => Ok(record),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn ask_reply(
        &self,
        id: AskId,
        digest: [u8; 32],
        answer: String,
        idempotency_key: Option<String>,
    ) -> Result<AskRecord, ClientError> {
        match self
            .call(RpcCall::AskReply {
                id,
                digest,
                answer,
                idempotency_key,
            })
            .await?
        {
            RpcReply::Ask(record) => Ok(record),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn ask_list(
        &self,
        session_id: Option<SessionId>,
        pending_only: bool,
    ) -> Result<Vec<AskRecord>, ClientError> {
        match self
            .call(RpcCall::AskList {
                session_id,
                pending_only,
            })
            .await?
        {
            RpcReply::Asks(list) => Ok(list),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn artifact_put(
        &self,
        session_id: SessionId,
        mime: impl Into<String>,
        name: Option<String>,
        bytes: Vec<u8>,
        idempotency_key: Option<String>,
    ) -> Result<ArtifactMeta, ClientError> {
        match self
            .call(RpcCall::ArtifactPut {
                session_id,
                mime: mime.into(),
                name,
                bytes,
                idempotency_key,
            })
            .await?
        {
            RpcReply::ArtifactMeta(meta) => Ok(meta),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn artifact_get(
        &self,
        session_id: SessionId,
        hash_hex: impl Into<String>,
    ) -> Result<ArtifactBlob, ClientError> {
        match self
            .call(RpcCall::ArtifactGet {
                session_id,
                hash_hex: hash_hex.into(),
            })
            .await?
        {
            RpcReply::ArtifactBlob(blob) => Ok(blob),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn artifact_stat(
        &self,
        session_id: SessionId,
        hash_hex: impl Into<String>,
    ) -> Result<ArtifactMeta, ClientError> {
        match self
            .call(RpcCall::ArtifactStat {
                session_id,
                hash_hex: hash_hex.into(),
            })
            .await?
        {
            RpcReply::ArtifactMeta(meta) => Ok(meta),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn artifact_list(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<ArtifactMeta>, ClientError> {
        match self.call(RpcCall::ArtifactList { session_id }).await? {
            RpcReply::Artifacts(list) => Ok(list),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn proc_send(&self, req: SendProcMessageRequest) -> Result<QueueItem, ClientError> {
        match self.call(RpcCall::ProcSend(req)).await? {
            RpcReply::QueueItem(item) => Ok(item),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn queue_list(
        &self,
        session_id: SessionId,
        target: Option<ProcInstance>,
        pending_only: bool,
    ) -> Result<Vec<QueueItem>, ClientError> {
        match self
            .call(RpcCall::QueueList {
                session_id,
                target,
                pending_only,
            })
            .await?
        {
            RpcReply::QueueItems(items) => Ok(items),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn queue_cancel(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> Result<QueueItem, ClientError> {
        match self
            .call(RpcCall::QueueCancel {
                session_id,
                item_id,
            })
            .await?
        {
            RpcReply::QueueItem(item) => Ok(item),
            _ => Err(ClientError::UnexpectedReply),
        }
    }

    pub async fn queue_clear(
        &self,
        session_id: SessionId,
        target: Option<ProcInstance>,
    ) -> Result<u32, ClientError> {
        match self.call(RpcCall::QueueClear { session_id, target }).await? {
            RpcReply::ClearedCount(count) => Ok(count),
            _ => Err(ClientError::UnexpectedReply),
        }
    }
}
