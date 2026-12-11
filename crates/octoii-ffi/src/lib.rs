//! UniFFI 0.33 4-object facade (`Client`, `Node`, `Session`, `Terminal`) for Apple & mobile clients.

pub mod dto;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use octoii_client::{OctoiiClient, Outbox, OutboxAction};
use octoii_core::{
    AccessMode, EventSubId, FsScope, JoinInvite, KernelEvent, MountMode, PairInvite,
    ParentExitPolicy, ProcInstance, ProcIo, PtySize, SessionId, SignedGrant, TerminalAttachmentId,
    TerminalKey, VerifiedMount,
};
use octoii_layout::SessionLayout;
use octoii_protocol::{
    OpenAskRequest, SendProcMessageRequest, SpawnProcRequest, TerminalStreamEvent,
};
use octoii_stream::codec::decode_payload;
use octoii_tunnel::{Keypair, PeerAddr, Tunnel};
use tokio::sync::{Mutex, mpsc};

pub use dto::{
    FfiArtifactBlob, FfiArtifactMeta, FfiAskKind, FfiAskRecord, FfiAskStatus, FfiBadgeItem,
    FfiChatMessage, FfiDeliveryMode, FfiError, FfiFileSlice, FfiGrepMatch, FfiGrepQuery,
    FfiGrepSpan, FfiHistoryPage, FfiJoinInvite, FfiKernelEvent, FfiNodeInfo, FfiNodeMetrics,
    FfiOscEvent, FfiOutboxFlushReport, FfiPairInvite, FfiProc, FfiProcSnapshot, FfiPromptAction,
    FfiPromptState, FfiQueueItem, FfiQueueItemStatus, FfiRegionMark, FfiSession, FfiSessionStatus,
    FfiSizeClaimMode, FfiSizeOwner, FfiStopSignal, FfiTerminalEvent, FfiTerminalRole,
    FfiViewportCheckpoint, parse_queue_item_id_hex,
};
use dto::{
    convert_terminal_event, parse_actor_id_hex, parse_ask_id_hex, parse_digest_hex,
    parse_proc_id_hex, parse_session_id_hex,
};

uniffi::setup_scaffolding!();

/// 120Hz push callback implemented by Swift/Kotlin UI shells to receive decompressed
/// terminal bytes and strongly-typed OSC events directly from Rust without async-hop overhead.
#[uniffi::export(with_foreign)]
pub trait TerminalStreamCallback: Send + Sync {
    fn on_output(&self, bytes: Vec<u8>);
    fn on_size_owner_changed(&self, owner: FfiSizeOwner);
    fn on_osc_event(&self, event: FfiOscEvent);
    fn on_exited(&self, code: Option<i32>, reason: String);
    fn on_closed(&self);
}

/// Parses and validates a compact CBOR `octoii://pair?p=...` QR pairing URI.
#[uniffi::export]
pub fn parse_pair_uri(uri: String) -> Result<FfiPairInvite, FfiError> {
    let inv = PairInvite::decode_uri(&uri).map_err(|e| FfiError::InvalidArgument(e.message))?;
    Ok(FfiPairInvite::from(inv))
}

/// Parses and validates a compact CBOR `octoii://join?p=...` invite URI with anti-phishing summary.
#[uniffi::export]
pub fn parse_join_uri(uri: String) -> Result<FfiJoinInvite, FfiError> {
    let inv = JoinInvite::decode_uri(&uri).map_err(|e| FfiError::InvalidArgument(e.message))?;
    FfiJoinInvite::try_from(inv)
}

/// Durable client-side offline outbox (`RFC-0002 §2.2`) for zero-loss mobile reconnect replay.
#[derive(uniffi::Object)]
pub struct OctoiiOutboxFfi {
    inner: Mutex<Outbox>,
}

#[uniffi::export]
impl OctoiiOutboxFfi {
    #[uniffi::constructor]
    pub fn open(path: String) -> Result<Arc<Self>, FfiError> {
        if path.trim().is_empty() {
            return Err(FfiError::InvalidArgument("outbox path cannot be empty".into()));
        }
        let outbox = Outbox::open(PathBuf::from(path))
            .map_err(|e| FfiError::Transport(format!("failed to open outbox: {e}")))?;
        Ok(Arc::new(Self {
            inner: Mutex::new(outbox),
        }))
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl OctoiiOutboxFfi {
    pub async fn pending_count(&self) -> u32 {
        self.inner.lock().await.len() as u32
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_proc_send(
        &self,
        idempotency_key: String,
        session_id_hex: String,
        target_proc_id_hex: Option<String>,
        target_proc_gen: Option<u64>,
        text: String,
        mode: FfiDeliveryMode,
        now_ms: u64,
    ) -> Result<bool, FfiError> {
        let session_id = parse_session_id_hex(&session_id_hex)?;
        let target = parse_optional_proc_instance(target_proc_id_hex, target_proc_gen)?;
        let mut guard = self.inner.lock().await;
        guard
            .enqueue(
                idempotency_key.clone(),
                OutboxAction::ProcSend(SendProcMessageRequest {
                    session_id,
                    target,
                    text,
                    mode: mode.into(),
                    idempotency_key: Some(idempotency_key),
                    attribute_sender: false,
                }),
                now_ms,
            )
            .map_err(|e| FfiError::Transport(e.to_string()))
    }

    pub async fn enqueue_ask_reply(
        &self,
        idempotency_key: String,
        ask_id_hex: String,
        digest_hex: String,
        answer: String,
        now_ms: u64,
    ) -> Result<bool, FfiError> {
        let id = parse_ask_id_hex(&ask_id_hex)?;
        let digest = parse_digest_hex(&digest_hex)?;
        let mut guard = self.inner.lock().await;
        guard
            .enqueue(
                idempotency_key,
                OutboxAction::AskReply { id, digest, answer },
                now_ms,
            )
            .map_err(|e| FfiError::Transport(e.to_string()))
    }

    pub async fn flush(&self, client: Arc<OctoiiClientFfi>) -> Result<FfiOutboxFlushReport, FfiError> {
        let mut guard = self.inner.lock().await;
        let report = guard
            .flush(&client.client)
            .await
            .map_err(|e| FfiError::Transport(e.to_string()))?;
        Ok(FfiOutboxFlushReport::from(report))
    }
}

/// Top-level `Client` FFI object managing the multiplexed `octoii/v1` connection.
#[derive(uniffi::Object)]
pub struct OctoiiClientFfi {
    client: OctoiiClient,
    tunnel: Mutex<Option<Tunnel>>,
}

#[uniffi::export(async_runtime = "tokio")]
impl OctoiiClientFfi {
    #[uniffi::constructor]
    pub async fn connect_unix(socket_path: String) -> Result<Arc<Self>, FfiError> {
        if socket_path.trim().is_empty() {
            return Err(FfiError::InvalidArgument(
                "socket_path cannot be empty".to_string(),
            ));
        }
        let client = OctoiiClient::connect(&socket_path).await?;
        Ok(Arc::new(Self {
            client,
            tunnel: Mutex::new(None),
        }))
    }

    #[uniffi::constructor]
    pub async fn connect_tunnel(
        client_signing_key: Vec<u8>,
        peer_addr_json: String,
        grant_chain_json: String,
    ) -> Result<Arc<Self>, FfiError> {
        let key_bytes: [u8; 32] = client_signing_key.as_slice().try_into().map_err(|_| {
            FfiError::InvalidArgument(format!(
                "client_signing_key must be 32 bytes, got {}",
                client_signing_key.len()
            ))
        })?;
        let keypair = Keypair::from_bytes(key_bytes);

        let peer_addr: PeerAddr = serde_json::from_str(&peer_addr_json)
            .map_err(|e| FfiError::InvalidArgument(format!("invalid peer_addr_json: {e}")))?;
        let grant_chain: Vec<SignedGrant> = serde_json::from_str(&grant_chain_json)
            .map_err(|e| FfiError::InvalidArgument(format!("invalid grant_chain_json: {e}")))?;

        let tunnel = Tunnel::builder(keypair)
            .without_ice()
            .bind()
            .await
            .map_err(|e| FfiError::Transport(e.to_string()))?;

        match OctoiiClient::connect_tunnel(&tunnel, peer_addr, grant_chain).await {
            Ok(client) => Ok(Arc::new(Self {
                client,
                tunnel: Mutex::new(Some(tunnel)),
            })),
            Err(err) => {
                tunnel.close().await;
                Err(err.into())
            }
        }
    }

    pub async fn watch_events(
        &self,
        after_seq: u64,
        session_id_hex: Option<String>,
    ) -> Result<Arc<OctoiiEventStreamFfi>, FfiError> {
        let session_id = session_id_hex
            .as_deref()
            .map(parse_session_id_hex)
            .transpose()?;
        let (sub, rx) = self.client.events_watch(after_seq, session_id).await?;
        Ok(Arc::new(OctoiiEventStreamFfi {
            client: self.client.clone(),
            sub_id: sub.sub_id,
            latest_seq: sub.latest_seq,
            rx: Mutex::new(rx),
        }))
    }

    pub async fn close(&self) {
        let tunnel = self.tunnel.lock().await.take();
        if let Some(tunnel) = tunnel {
            tunnel.close().await;
        }
    }
}

#[uniffi::export]
impl OctoiiClientFfi {
    pub fn node(&self) -> Arc<OctoiiNodeFfi> {
        Arc::new(OctoiiNodeFfi {
            client: self.client.clone(),
        })
    }
}

/// `Node` FFI object exposing host health, pressure metrics, and session lifecycle.
#[derive(uniffi::Object)]
pub struct OctoiiNodeFfi {
    client: OctoiiClient,
}

#[uniffi::export(async_runtime = "tokio")]
impl OctoiiNodeFfi {
    pub async fn info(&self) -> Result<FfiNodeInfo, FfiError> {
        let info = self.client.node_info().await?;
        Ok(FfiNodeInfo::from(info))
    }

    pub async fn metrics(&self) -> Result<FfiNodeMetrics, FfiError> {
        let metrics = self.client.node_metrics().await?;
        Ok(FfiNodeMetrics::from(metrics))
    }

    pub async fn create_session(
        &self,
        title: String,
        root_path: String,
        read_only: bool,
        tags: Vec<String>,
    ) -> Result<Arc<OctoiiSessionFfi>, FfiError> {
        let fs_scope = build_fs_scope(&root_path, read_only)?;
        let session = self.client.session_create(title, fs_scope, tags).await?;
        Ok(Arc::new(OctoiiSessionFfi {
            client: self.client.clone(),
            session_id: session.id,
        }))
    }

    pub async fn list_sessions(&self) -> Result<Vec<FfiSession>, FfiError> {
        let sessions = self.client.session_list().await?;
        Ok(sessions.into_iter().map(FfiSession::from).collect())
    }

    pub async fn open_session(&self, session_id_hex: String) -> Result<Arc<OctoiiSessionFfi>, FfiError> {
        let session_id = parse_session_id_hex(&session_id_hex)?;
        let _ = self.client.session_get(session_id).await?;
        Ok(Arc::new(OctoiiSessionFfi {
            client: self.client.clone(),
            session_id,
        }))
    }

    pub async fn list_asks(
        &self,
        session_id_hex: Option<String>,
        pending_only: bool,
    ) -> Result<Vec<FfiAskRecord>, FfiError> {
        let session_id = session_id_hex
            .as_deref()
            .map(parse_session_id_hex)
            .transpose()?;
        let asks = self.client.ask_list(session_id, pending_only).await?;
        Ok(asks.into_iter().map(FfiAskRecord::from).collect())
    }
}

/// `Session` FFI object managing logical layout CAS updates, `fs.read`, and `Proc` lifecycle.
#[derive(uniffi::Object)]
pub struct OctoiiSessionFfi {
    client: OctoiiClient,
    session_id: SessionId,
}

#[uniffi::export(async_runtime = "tokio")]
impl OctoiiSessionFfi {
    pub async fn snapshot(&self) -> Result<FfiSession, FfiError> {
        let session = self.client.session_get(self.session_id).await?;
        Ok(FfiSession::from(session))
    }

    pub async fn update_status(
        &self,
        expected_rev: u64,
        status: FfiSessionStatus,
    ) -> Result<FfiSession, FfiError> {
        let session = self
            .client
            .session_update_state(self.session_id, expected_rev, status.into())
            .await?;
        Ok(FfiSession::from(session))
    }

    pub async fn update_layout_json(
        &self,
        expected_rev: u64,
        layout_json: String,
    ) -> Result<FfiSession, FfiError> {
        let layout = validate_layout_json(self.session_id, &layout_json)?;
        let session = self
            .client
            .session_update_layout(self.session_id, expected_rev, layout)
            .await?;
        Ok(FfiSession::from(session))
    }

    pub async fn fs_read(
        &self,
        path: String,
        start_line: u32,
        max_lines: u16,
    ) -> Result<FfiFileSlice, FfiError> {
        let slice = self
            .client
            .session_fs_read(self.session_id, PathBuf::from(path), start_line, max_lines)
            .await?;
        Ok(FfiFileSlice::from(slice))
    }

    pub async fn spawn_proc(
        &self,
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        cols: u16,
        rows: u16,
        sandboxed: bool,
    ) -> Result<FfiProc, FfiError> {
        if program.is_empty() {
            return Err(FfiError::InvalidArgument(
                "program cannot be empty".to_string(),
            ));
        }
        let size = PtySize { cols, rows };
        if !size.is_valid() {
            return Err(FfiError::InvalidArgument(format!(
                "invalid PTY size {cols}x{rows}"
            )));
        }
        let proc_view = self
            .client
            .proc_spawn(SpawnProcRequest {
                session_id: self.session_id,
                program,
                args,
                cwd: cwd.map(PathBuf::from),
                env: BTreeMap::new(),
                size,
                access_mode: AccessMode::Auto,
                parent: None,
                parent_exit_policy: ParentExitPolicy::Detached,
                sandboxed,
                io: ProcIo::Pty,
                idempotency_key: None,
                secret_refs: Vec::new(),
                net_scope: None,
            })
            .await?;
        Ok(FfiProc::from(proc_view))
    }

    pub async fn list_procs(&self) -> Result<Vec<FfiProc>, FfiError> {
        let procs = self.client.proc_list(Some(self.session_id)).await?;
        Ok(procs.into_iter().map(FfiProc::from).collect())
    }

    pub async fn stop_proc(
        &self,
        proc_id_hex: String,
        instance_gen: u64,
        signal: FfiStopSignal,
        cascade: bool,
    ) -> Result<u32, FfiError> {
        let proc_id = parse_proc_id_hex(&proc_id_hex)?;
        let stopped = self
            .client
            .proc_stop(
                ProcInstance {
                    proc_id,
                    instance_gen,
                },
                signal.into(),
                cascade,
            )
            .await?;
        Ok(u32::try_from(stopped.len()).unwrap_or(u32::MAX))
    }

    pub async fn read_proc(
        &self,
        proc_id_hex: String,
        instance_gen: u64,
        history_lines: u16,
    ) -> Result<FfiProcSnapshot, FfiError> {
        let proc_id = parse_proc_id_hex(&proc_id_hex)?;
        let snap = self
            .client
            .proc_read(
                ProcInstance {
                    proc_id,
                    instance_gen,
                },
                history_lines,
            )
            .await?;
        Ok(FfiProcSnapshot::from(snap))
    }

    pub async fn grep_proc(
        &self,
        proc_id_hex: String,
        instance_gen: u64,
        query: FfiGrepQuery,
    ) -> Result<Vec<FfiGrepMatch>, FfiError> {
        let proc_id = parse_proc_id_hex(&proc_id_hex)?;
        let matches = self
            .client
            .proc_grep(
                ProcInstance {
                    proc_id,
                    instance_gen,
                },
                query.into(),
            )
            .await?;
        Ok(matches.into_iter().map(FfiGrepMatch::from).collect())
    }

    pub async fn pause_proc(&self, proc_id_hex: String, instance_gen: u64) -> Result<(), FfiError> {
        let proc_id = parse_proc_id_hex(&proc_id_hex)?;
        self.client
            .proc_pause(ProcInstance {
                proc_id,
                instance_gen,
            })
            .await?;
        Ok(())
    }

    pub async fn resume_proc(
        &self,
        proc_id_hex: String,
        instance_gen: u64,
    ) -> Result<(), FfiError> {
        let proc_id = parse_proc_id_hex(&proc_id_hex)?;
        self.client
            .proc_resume(ProcInstance {
                proc_id,
                instance_gen,
            })
            .await?;
        Ok(())
    }

    pub async fn open_ask(
        &self,
        kind: FfiAskKind,
        summary: String,
        choices: Vec<String>,
        digest_hex: String,
        allowed_approvers_hex: Vec<String>,
        idempotency_key: Option<String>,
    ) -> Result<FfiAskRecord, FfiError> {
        let digest = parse_digest_hex(&digest_hex)?;
        let allowed_approvers = allowed_approvers_hex
            .iter()
            .map(|raw| parse_actor_id_hex(raw))
            .collect::<Result<Vec<_>, _>>()?;
        let record = self
            .client
            .ask_request(OpenAskRequest {
                session_id: self.session_id,
                proc: None,
                kind: kind.into(),
                summary,
                choices,
                digest,
                allowed_approvers,
                idempotency_key,
            })
            .await?;
        Ok(FfiAskRecord::from(record))
    }

    pub async fn reply_ask(
        &self,
        ask_id_hex: String,
        digest_hex: String,
        answer: String,
        idempotency_key: Option<String>,
    ) -> Result<FfiAskRecord, FfiError> {
        let id = parse_ask_id_hex(&ask_id_hex)?;
        let digest = parse_digest_hex(&digest_hex)?;
        let record = self
            .client
            .ask_reply(id, digest, answer, idempotency_key)
            .await?;
        Ok(FfiAskRecord::from(record))
    }

    pub async fn put_artifact(
        &self,
        mime: String,
        name: Option<String>,
        bytes: Vec<u8>,
        idempotency_key: Option<String>,
    ) -> Result<FfiArtifactMeta, FfiError> {
        let meta = self
            .client
            .artifact_put(self.session_id, mime, name, bytes, idempotency_key)
            .await?;
        Ok(FfiArtifactMeta::from(meta))
    }

    pub async fn get_artifact(&self, hash_hex: String) -> Result<FfiArtifactBlob, FfiError> {
        let blob = self
            .client
            .artifact_get(self.session_id, hash_hex)
            .await?;
        Ok(FfiArtifactBlob::from(blob))
    }

    pub async fn stat_artifact(&self, hash_hex: String) -> Result<FfiArtifactMeta, FfiError> {
        let meta = self
            .client
            .artifact_stat(self.session_id, hash_hex)
            .await?;
        Ok(FfiArtifactMeta::from(meta))
    }

    pub async fn list_artifacts(&self) -> Result<Vec<FfiArtifactMeta>, FfiError> {
        let artifacts = self.client.artifact_list(self.session_id).await?;
        Ok(artifacts.into_iter().map(FfiArtifactMeta::from).collect())
    }

    pub async fn send_message(
        &self,
        target_proc_id_hex: Option<String>,
        target_proc_gen: Option<u64>,
        text: String,
        mode: FfiDeliveryMode,
        idempotency_key: Option<String>,
    ) -> Result<FfiQueueItem, FfiError> {
        let target = parse_optional_proc_instance(target_proc_id_hex, target_proc_gen)?;
        let item = self
            .client
            .proc_send(SendProcMessageRequest {
                session_id: self.session_id,
                target,
                text,
                mode: mode.into(),
                idempotency_key,
                attribute_sender: false,
            })
            .await?;
        Ok(FfiQueueItem::from(item))
    }

    pub async fn list_queue(
        &self,
        target_proc_id_hex: Option<String>,
        target_proc_gen: Option<u64>,
        pending_only: bool,
    ) -> Result<Vec<FfiQueueItem>, FfiError> {
        let target = parse_optional_proc_instance(target_proc_id_hex, target_proc_gen)?;
        let items = self
            .client
            .queue_list(self.session_id, target, pending_only)
            .await?;
        Ok(items.into_iter().map(FfiQueueItem::from).collect())
    }

    pub async fn cancel_queue_item(&self, item_id_hex: String) -> Result<FfiQueueItem, FfiError> {
        let item_id = parse_queue_item_id_hex(&item_id_hex)?;
        let item = self.client.queue_cancel(self.session_id, item_id).await?;
        Ok(FfiQueueItem::from(item))
    }

    pub async fn clear_queue(
        &self,
        target_proc_id_hex: Option<String>,
        target_proc_gen: Option<u64>,
    ) -> Result<u32, FfiError> {
        let target = parse_optional_proc_instance(target_proc_id_hex, target_proc_gen)?;
        let cleared = self.client.queue_clear(self.session_id, target).await?;
        Ok(cleared)
    }

    pub async fn attach_terminal(
        &self,
        proc_id_hex: String,
        instance_gen: u64,
        role: FfiTerminalRole,
        initial_cols: Option<u16>,
        initial_rows: Option<u16>,
    ) -> Result<Arc<OctoiiTerminalFfi>, FfiError> {
        let proc_id = parse_proc_id_hex(&proc_id_hex)?;
        let initial_size = match (initial_cols, initial_rows) {
            (Some(cols), Some(rows)) => {
                let sz = PtySize { cols, rows };
                if !sz.is_valid() {
                    return Err(FfiError::InvalidArgument(format!(
                        "invalid initial PTY size {cols}x{rows}"
                    )));
                }
                Some(sz)
            }
            (None, None) => None,
            _ => {
                return Err(FfiError::InvalidArgument(
                    "initial_cols and initial_rows must both be specified or both omitted"
                        .to_string(),
                ));
            }
        };

        let target = ProcInstance {
            proc_id,
            instance_gen,
        };
        let (attached, rx) = self
            .client
            .terminal_attach(target, role.into(), initial_size)
            .await?;
        let checkpoint = FfiViewportCheckpoint::try_from(attached.checkpoint)?;
        let size_owner = FfiSizeOwner::from(attached.size_owner);

        Ok(Arc::new(OctoiiTerminalFfi {
            client: self.client.clone(),
            target,
            attachment_id: attached.attachment_id,
            checkpoint,
            size_owner,
            rx: Mutex::new(Some(rx)),
        }))
    }
}

/// `Terminal` FFI object exposing 120Hz binary push callbacks, pull stream consumption,
/// input keys, `SizeOwner`, and history paging.
#[derive(uniffi::Object)]
pub struct OctoiiTerminalFfi {
    client: OctoiiClient,
    target: ProcInstance,
    attachment_id: TerminalAttachmentId,
    checkpoint: FfiViewportCheckpoint,
    size_owner: FfiSizeOwner,
    rx: Mutex<Option<mpsc::UnboundedReceiver<TerminalStreamEvent>>>,
}

#[uniffi::export]
impl OctoiiTerminalFfi {
    pub fn attachment_id(&self) -> u64 {
        self.attachment_id.0
    }

    pub fn initial_checkpoint(&self) -> FfiViewportCheckpoint {
        self.checkpoint.clone()
    }

    pub fn initial_size_owner(&self) -> FfiSizeOwner {
        self.size_owner.clone()
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl OctoiiTerminalFfi {
    /// Starts a dedicated Rust push task delivering decompressed PTY output bytes and
    /// strongly-typed `FfiOscEvent`s directly into `callback` (120Hz zero-polling hot path).
    pub async fn start_streaming(
        &self,
        callback: Arc<dyn TerminalStreamCallback>,
    ) -> Result<(), FfiError> {
        let mut rx = {
            let mut slot = self.rx.lock().await;
            slot.take().ok_or_else(|| {
                FfiError::InvalidArgument("terminal stream is already being consumed".to_string())
            })?
        };
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    TerminalStreamEvent::Output(frame) => {
                        if let Ok(bytes) = decode_payload(&frame) {
                            callback.on_output(bytes.to_vec());
                        }
                    }
                    TerminalStreamEvent::SizeOwnerChanged(owner) => {
                        callback.on_size_owner_changed(FfiSizeOwner::from(owner));
                    }
                    TerminalStreamEvent::OscEvent(osc) => {
                        callback.on_osc_event(FfiOscEvent::from(&osc));
                    }
                    TerminalStreamEvent::Exited { code, reason } => {
                        let reason_str = match convert_terminal_event(
                            TerminalStreamEvent::Exited { code, reason },
                        ) {
                            Ok(FfiTerminalEvent::Exited { reason, .. }) => reason,
                            _ => "lost".to_string(),
                        };
                        callback.on_exited(code, reason_str);
                    }
                }
            }
            callback.on_closed();
        });
        Ok(())
    }

    pub async fn next_event(&self) -> Option<FfiTerminalEvent> {
        let mut slot = self.rx.lock().await;
        let rx = slot.as_mut()?;
        while let Some(ev) = rx.recv().await {
            if let Ok(converted) = convert_terminal_event(ev) {
                return Some(converted);
            }
        }
        None
    }

    pub async fn send_bytes(&self, data: Vec<u8>) -> Result<(), FfiError> {
        if data.is_empty() {
            return Ok(());
        }
        self.client
            .terminal_input(self.target, self.attachment_id, vec![TerminalKey::Bytes(data)])
            .await?;
        Ok(())
    }

    /// Sends an interactive `OSC 7900 prompt` button payload with atomic `expected_prompt_id`
    /// verification (`EREV_CONFLICT` if the prompt was dismissed or superseded).
    pub async fn send_prompt_action(
        &self,
        data: Vec<u8>,
        expected_prompt_id: String,
    ) -> Result<(), FfiError> {
        if data.is_empty() || expected_prompt_id.is_empty() {
            return Err(FfiError::InvalidArgument(
                "data and expected_prompt_id must be non-empty".to_string(),
            ));
        }
        self.client
            .terminal_input_with_prompt(
                self.target,
                self.attachment_id,
                vec![TerminalKey::Bytes(data)],
                Some(expected_prompt_id),
            )
            .await?;
        Ok(())
    }

    pub async fn claim_size(
        &self,
        mode: FfiSizeClaimMode,
        cols: u16,
        rows: u16,
    ) -> Result<FfiSizeOwner, FfiError> {
        let size = PtySize { cols, rows };
        if !size.is_valid() {
            return Err(FfiError::InvalidArgument(format!(
                "invalid PTY size {cols}x{rows}"
            )));
        }
        let snap = self
            .client
            .terminal_claim_size(self.target, self.attachment_id, mode.into(), size)
            .await?;
        Ok(FfiSizeOwner::from(snap))
    }

    pub async fn release_size(&self) -> Result<FfiSizeOwner, FfiError> {
        let snap = self
            .client
            .terminal_release_size(self.target, self.attachment_id)
            .await?;
        Ok(FfiSizeOwner::from(snap))
    }

    pub async fn fetch_history(
        &self,
        before_line: u64,
        max_lines: u16,
    ) -> Result<FfiHistoryPage, FfiError> {
        let page = self
            .client
            .terminal_history(self.target, before_line, max_lines)
            .await?;
        FfiHistoryPage::try_from(page)
    }

    pub async fn detach(&self) -> Result<(), FfiError> {
        self.client
            .terminal_detach(self.target, self.attachment_id)
            .await?;
        Ok(())
    }
}

/// Lightweight FFI event stream handle backed by `events.watch`.
#[derive(uniffi::Object)]
pub struct OctoiiEventStreamFfi {
    client: OctoiiClient,
    sub_id: EventSubId,
    latest_seq: u64,
    rx: Mutex<mpsc::UnboundedReceiver<KernelEvent>>,
}

#[uniffi::export]
impl OctoiiEventStreamFfi {
    pub fn sub_id(&self) -> u64 {
        self.sub_id.0
    }

    pub fn latest_seq(&self) -> u64 {
        self.latest_seq
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl OctoiiEventStreamFfi {
    pub async fn next_event(&self) -> Option<FfiKernelEvent> {
        let mut rx = self.rx.lock().await;
        rx.recv().await.map(FfiKernelEvent::from)
    }

    pub async fn unwatch(&self) -> Result<(), FfiError> {
        self.client.events_unwatch(self.sub_id).await?;
        Ok(())
    }
}

fn parse_optional_proc_instance(
    proc_id_hex: Option<String>,
    instance_gen: Option<u64>,
) -> Result<Option<ProcInstance>, FfiError> {
    match (proc_id_hex, instance_gen) {
        (Some(hex), Some(instance_gen)) => Ok(Some(ProcInstance {
            proc_id: parse_proc_id_hex(&hex)?,
            instance_gen,
        })),
        (None, None) => Ok(None),
        _ => Err(FfiError::InvalidArgument(
            "target_proc_id_hex and target_proc_gen must both be specified or both omitted"
                .to_string(),
        )),
    }
}

fn build_fs_scope(root_path: &str, read_only: bool) -> Result<FsScope, FfiError> {
    if root_path.trim().is_empty() {
        return FsScope::empty(PathBuf::new())
            .map_err(|e| FfiError::InvalidArgument(e.to_string()));
    }
    let raw_path = PathBuf::from(root_path);
    let path = std::fs::canonicalize(&raw_path).unwrap_or(raw_path);
    let (dev, ino) = stat_dev_ino(&path);
    let mode = if read_only {
        MountMode::ReadOnly
    } else {
        MountMode::ReadWrite
    };
    let mount = VerifiedMount::new(path.clone(), dev, ino, mode)
        .map_err(|e| FfiError::InvalidArgument(e.to_string()))?;
    FsScope::new(path, vec![mount]).map_err(|e| FfiError::InvalidArgument(e.to_string()))
}

#[cfg(unix)]
fn stat_dev_ino(path: &std::path::Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => (meta.dev(), meta.ino()),
        Err(_) => (0, 0),
    }
}

#[cfg(not(unix))]
fn stat_dev_ino(_path: &std::path::Path) -> (u64, u64) {
    (0, 0)
}

pub(crate) fn validate_layout_json(
    expected_session: SessionId,
    layout_json: &str,
) -> Result<SessionLayout, FfiError> {
    let layout = SessionLayout::from_metadata_bytes(layout_json.as_bytes())
        .map_err(|e| FfiError::InvalidArgument(format!("invalid SessionLayout JSON: {e}")))?;
    if layout.session_id != expected_session {
        return Err(FfiError::InvalidArgument(format!(
            "layout session_id {} does not match session {}",
            layout.session_id, expected_session
        )));
    }
    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_client::ClientError;
    use octoii_core::{
        ExitReason, KernelError, NodeId, PressureLevel, ProcActivity, ProcId, Session,
        SessionStatus, SizeClaimMode, SizeOwnerSnapshot, TerminalRole,
    };
    use octoii_layout::SplitAxis;
    use octoii_osc::filter::StreamEvent;
    use octoii_osc::osc7900::{BadgeOp, BadgePayload, BadgeScope, BadgeTone, Osc7900Frame};
    use octoii_protocol::{FileSlice, NodeInfo, NodeMetrics, ProcStateView, ProcView};
    use octoii_stream::checkpoint::{HistoryPage, ViewportCheckpoint, VtModeBits};
    use octoii_stream::codec::{WireEncoding, encode_payload};

    #[test]
    fn hex_id_parsing_and_error_mapping() {
        let expected = [0xab; 16];
        let hex_str = "ab".repeat(16);
        assert_eq!(parse_session_id_hex(&hex_str).unwrap(), SessionId(expected));
        assert_eq!(parse_proc_id_hex(&hex_str).unwrap(), ProcId(expected));

        // Short / long / invalid hex rejected
        assert!(matches!(
            parse_session_id_hex("abcd"),
            Err(FfiError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse_proc_id_hex(&"zz".repeat(16)),
            Err(FfiError::InvalidArgument(_))
        ));

        // KernelError & ClientError mapping
        let k_err = FfiError::from(ClientError::Kernel(KernelError::erev_conflict("cas")));
        assert!(matches!(
            k_err,
            FfiError::Kernel { ref code, ref message } if code == "EREV_CONFLICT" && message == "cas"
        ));
        assert!(matches!(
            FfiError::from(ClientError::Closed),
            FfiError::Closed
        ));
    }

    #[test]
    fn dto_conversions_and_compressed_checkpoint_history_decoding() {
        let info = FfiNodeInfo::from(NodeInfo {
            node_id: NodeId([0x11; 32]),
            name: "mac-studio".to_string(),
            os: "macos".to_string(),
            arch: "aarch64".to_string(),
            version: "0.0.1".to_string(),
            vault_proxy_addr: Some("127.0.0.1:41234".to_string()),
        });
        assert_eq!(info.node_id_hex, "11".repeat(32));
        assert_eq!(info.vault_proxy_addr.as_deref(), Some("127.0.0.1:41234"));

        let metrics = FfiNodeMetrics::from(NodeMetrics {
            uptime_ms: 10_000,
            active_local_procs: 3,
            disk_available_percent: Some(72),
            disk_pressure: PressureLevel::Normal,
            memory_pressure: PressureLevel::Elevated,
            cpu_io_pressure: PressureLevel::Critical,
        });
        assert_eq!(metrics.disk_pressure, "normal");
        assert_eq!(metrics.memory_pressure, "elevated");
        assert_eq!(metrics.cpu_io_pressure, "critical");

        let scope = FsScope::empty(PathBuf::from("/tmp")).unwrap();
        let mut session = Session::open(SessionId([0x22; 16]), NodeId([0x11; 32]), scope, 50);
        session.metadata = b"{\"schema_version\":1}".to_vec();
        let ffi_sess = FfiSession::from(session);
        assert_eq!(ffi_sess.id_hex, "22".repeat(16));
        assert_eq!(ffi_sess.status, FfiSessionStatus::Active);
        assert_eq!(ffi_sess.cwd, "/tmp");
        assert_eq!(ffi_sess.metadata_json, "{\"schema_version\":1}");

        let slice = FfiFileSlice::from(FileSlice {
            path: PathBuf::from("/tmp/main.rs"),
            content: "fn main() {}".to_string(),
            start_line: 1,
            total_lines: 10,
            truncated: false,
        });
        assert_eq!(slice.path, "/tmp/main.rs");

        let proc_ffi = FfiProc::from(ProcView {
            instance: ProcInstance {
                proc_id: ProcId([0x33; 16]),
                instance_gen: 7,
            },
            session_id: SessionId([0x22; 16]),
            node_id: NodeId([0x11; 32]),
            program: "/bin/zsh".to_string(),
            args: vec!["-l".to_string()],
            cwd: PathBuf::from("/tmp"),
            pid: Some(42),
            pgid: Some(42),
            access_mode: AccessMode::Auto,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            state: ProcStateView::Exited {
                code: Some(0),
                reason: ExitReason::Code(0),
            },
            activity: ProcActivity::Done,
            created_ms: 100,
            exited_ms: Some(200),
            io: ProcIo::Pty,
        });
        assert_eq!(proc_ffi.io, "pty");
        assert_eq!(proc_ffi.state, "exited");
        assert_eq!(proc_ffi.exit_code, Some(0));
        assert_eq!(proc_ffi.instance_gen, 7);

        let pipe_ffi = FfiProc::from(ProcView {
            instance: ProcInstance {
                proc_id: ProcId([0x34; 16]),
                instance_gen: 1,
            },
            session_id: SessionId([0x22; 16]),
            node_id: NodeId([0x11; 32]),
            program: "python3".to_string(),
            args: vec![],
            cwd: PathBuf::from("/tmp"),
            pid: Some(43),
            pgid: Some(43),
            access_mode: AccessMode::Auto,
            parent: None,
            parent_exit_policy: ParentExitPolicy::CascadeStop,
            state: ProcStateView::Running,
            activity: ProcActivity::Idle,
            created_ms: 100,
            exited_ms: None,
            io: ProcIo::Pipe,
        });
        assert_eq!(pipe_ffi.io, "pipe");

        let owner = FfiSizeOwner::from(SizeOwnerSnapshot {
            owner: Some(TerminalAttachmentId(9)),
            size_epoch: 4,
            size: PtySize { cols: 120, rows: 40 },
        });
        assert_eq!(owner.owner_attachment_id, Some(9));
        assert_eq!(owner.cols, 120);

        assert_eq!(SessionStatus::from(FfiSessionStatus::Archived), SessionStatus::Archived);
        assert_eq!(TerminalRole::from(FfiTerminalRole::Controller), TerminalRole::Controller);
        assert_eq!(SizeClaimMode::from(FfiSizeClaimMode::Take), SizeClaimMode::Take);

        // Compressed ViewportCheckpoint & HistoryPage decompress transparently
        let raw_ansi = b"\x1b[2J\x1b[Hhello octoii!\n".repeat(64);
        let ckpt = ViewportCheckpoint::build(
            512,
            120,
            40,
            VtModeBits::default(),
            &raw_ansi,
            true,
            1000,
        );
        assert_eq!(ckpt.viewport_ansi.encoding, WireEncoding::Lz4);
        let ffi_ckpt = FfiViewportCheckpoint::try_from(ckpt).unwrap();
        assert_eq!(ffi_ckpt.viewport_ansi, raw_ansi);
        assert_eq!(ffi_ckpt.stream_offset, 512);

        let raw_hist = b"history line\n".repeat(80);
        let page = HistoryPage::build(10, 90, &raw_hist, true);
        assert_eq!(page.encoded_lines.encoding, WireEncoding::Lz4);
        let ffi_page = FfiHistoryPage::try_from(page).unwrap();
        assert_eq!(ffi_page.lines_ansi, raw_hist);
        assert!(ffi_page.has_more);
    }

    #[test]
    fn converts_compressed_output_and_osc_events_to_ffi_events() {
        let large_pty = b"output chunk \x1b[32mok\x1b[0m\n".repeat(64);
        let encoded = encode_payload(&large_pty);
        assert_eq!(encoded.encoding, WireEncoding::Lz4);

        let out_evt = convert_terminal_event(TerminalStreamEvent::Output(encoded)).unwrap();
        assert_eq!(
            out_evt,
            FfiTerminalEvent::Output {
                bytes: large_pty.clone()
            }
        );

        let osc_evt = convert_terminal_event(TerminalStreamEvent::OscEvent(
            StreamEvent::Osc7900(Osc7900Frame::Badge(BadgePayload {
                op: BadgeOp::Set,
                id: "model".to_string(),
                scope: BadgeScope::Cmd,
                tone: BadgeTone::Info,
                value: Some("opus-4".to_string()),
                label: None,
            })),
        ))
        .unwrap();
        match osc_evt {
            FfiTerminalEvent::OscEvent { kind, json } => {
                assert_eq!(kind, "osc7900");
                let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
                assert_eq!(parsed["Osc7900"]["Badge"]["id"], "model");
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let exited = convert_terminal_event(TerminalStreamEvent::Exited {
            code: Some(130),
            reason: ExitReason::Signal(2),
        })
        .unwrap();
        assert_eq!(
            exited,
            FfiTerminalEvent::Exited {
                code: Some(130),
                reason: "signal:2".to_string(),
            }
        );
    }

    #[test]
    fn validates_session_layout_json_and_blocks_invalid_payloads() {
        let sid = SessionId([0x44; 16]);
        let mut layout = SessionLayout::new(sid);
        let (t1, p1) = layout.open_tab("main", ProcId([0x01; 16]));
        layout
            .split_pane(t1, p1, SplitAxis::Horizontal, 500, ProcId([0x02; 16]))
            .unwrap();
        let json = String::from_utf8(layout.to_metadata_bytes().unwrap()).unwrap();

        let parsed = validate_layout_json(sid, &json).unwrap();
        assert_eq!(parsed, layout);

        // Wrong session ID blocked
        assert!(matches!(
            validate_layout_json(SessionId([0x55; 16]), &json),
            Err(FfiError::InvalidArgument(_))
        ));

        // Corrupt JSON or bad schema_version or invalid split ratio blocked
        assert!(matches!(
            validate_layout_json(sid, "{bad"),
            Err(FfiError::InvalidArgument(_))
        ));
        let mut bad_ver = layout.clone();
        bad_ver.schema_version = 99;
        let bad_ver_json = serde_json::to_string(&bad_ver).unwrap();
        assert!(matches!(
            validate_layout_json(sid, &bad_ver_json),
            Err(FfiError::InvalidArgument(_))
        ));
    }

    #[tokio::test]
    async fn connect_tunnel_rejects_invalid_arguments() {
        // Invalid signing key length (31 / 33 bytes)
        for bad_len in [31usize, 33] {
            let err = OctoiiClientFfi::connect_tunnel(
                vec![0x11; bad_len],
                "{}".to_string(),
                "[]".to_string(),
            )
            .await;
            assert!(matches!(err, Err(FfiError::InvalidArgument(_))));
        }

        // Invalid peer_addr_json
        let err_addr = OctoiiClientFfi::connect_tunnel(
            vec![0x22; 32],
            "not-valid-peer-addr".to_string(),
            "[]".to_string(),
        )
        .await;
        assert!(matches!(err_addr, Err(FfiError::InvalidArgument(_))));

        // Valid dummy PeerAddr JSON? Check invalid grant_chain_json even if peer_addr_json parses:
        let keypair = Keypair::from_bytes([0x33; 32]);
        let dummy_addr = PeerAddr::new(keypair.peer_id());
        let dummy_addr_json = serde_json::to_string(&dummy_addr).unwrap();
        let err_grants = OctoiiClientFfi::connect_tunnel(
            vec![0x33; 32],
            dummy_addr_json,
            "not-valid-grants".to_string(),
        )
        .await;
        assert!(matches!(err_grants, Err(FfiError::InvalidArgument(_))));
    }

    #[test]
    fn ask_and_event_hex_parsers_and_dto_conversions() {
        use octoii_core::{
            ActorId, AskId, AskKind, AskRecord, AskRequest, AskStatus, KernelEvent,
            KernelEventKind,
        };

        let ask_id_raw = [0xcd; 16];
        let digest_raw = [0xef; 32];
        let actor_raw = [0x12; 32];

        assert_eq!(parse_ask_id_hex(&"cd".repeat(16)).unwrap(), AskId(ask_id_raw));
        assert_eq!(parse_digest_hex(&"ef".repeat(32)).unwrap(), digest_raw);
        assert_eq!(
            parse_actor_id_hex(&"12".repeat(32)).unwrap(),
            ActorId(actor_raw)
        );

        assert!(matches!(
            parse_ask_id_hex("abcd"),
            Err(FfiError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse_digest_hex(&"ef".repeat(16)),
            Err(FfiError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse_digest_hex(&"zz".repeat(32)),
            Err(FfiError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse_actor_id_hex("not-hex"),
            Err(FfiError::InvalidArgument(_))
        ));

        let sid = SessionId([0x22; 16]);
        let pid = ProcInstance {
            proc_id: ProcId([0x33; 16]),
            instance_gen: 4,
        };
        let mut confirm_record = AskRecord::open(AskRequest {
            id: AskId(ask_id_raw),
            session_id: sid,
            proc: Some(pid),
            kind: AskKind::Confirm,
            summary: "Deploy release?".to_string(),
            choices: vec!["allow".to_string(), "deny".to_string()],
            digest: digest_raw,
            allowed_approvers: vec![ActorId(actor_raw)],
            created_ms: 1_000,
        })
        .unwrap();
        confirm_record
            .apply_reply(ActorId(actor_raw), digest_raw, "allow".to_string(), 2_000)
            .unwrap();

        let ffi_confirm = FfiAskRecord::from(confirm_record);
        assert_eq!(ffi_confirm.id_hex, "cd".repeat(16));
        assert_eq!(ffi_confirm.session_id_hex, "22".repeat(16));
        assert_eq!(ffi_confirm.proc_id_hex.as_deref(), Some("33".repeat(16).as_str()));
        assert_eq!(ffi_confirm.proc_gen, Some(4));
        assert_eq!(ffi_confirm.kind, FfiAskKind::Confirm);
        assert_eq!(ffi_confirm.digest_hex, "ef".repeat(32));
        assert_eq!(ffi_confirm.allowed_approvers_hex, vec!["12".repeat(32)]);
        assert_eq!(ffi_confirm.status, FfiAskStatus::Replied);
        assert_eq!(ffi_confirm.approver_hex.as_deref(), Some("12".repeat(32).as_str()));
        assert_eq!(ffi_confirm.answer.as_deref(), Some("allow"));
        assert_eq!(ffi_confirm.created_ms, 1_000);
        assert_eq!(ffi_confirm.replied_ms, Some(2_000));

        let mut secret_record = AskRecord::open(AskRequest {
            id: AskId([0xaa; 16]),
            session_id: sid,
            proc: None,
            kind: AskKind::Secret,
            summary: "Token".to_string(),
            choices: vec![],
            digest: digest_raw,
            allowed_approvers: vec![],
            created_ms: 3_000,
        })
        .unwrap();
        secret_record
            .apply_reply(
                ActorId(actor_raw),
                digest_raw,
                "top-secret".to_string(),
                3_500,
            )
            .unwrap();
        let ffi_secret = FfiAskRecord::from(secret_record);
        assert_eq!(ffi_secret.kind, FfiAskKind::Secret);
        assert_eq!(ffi_secret.status, FfiAskStatus::Replied);
        assert_eq!(ffi_secret.answer, None);

        let kinds = [
            (
                "session_updated",
                Some(sid),
                KernelEventKind::SessionUpdated {
                    session_id: sid,
                    rev: 2,
                    status: SessionStatus::Active,
                },
            ),
            (
                "proc_started",
                Some(sid),
                KernelEventKind::ProcStarted {
                    instance: pid,
                    session_id: sid,
                    program: "zsh".to_string(),
                },
            ),
            (
                "proc_activity",
                Some(sid),
                KernelEventKind::ProcActivity {
                    instance: pid,
                    session_id: sid,
                    activity: ProcActivity::Working { progress: Some(50) },
                },
            ),
            (
                "proc_resume_updated",
                Some(sid),
                KernelEventKind::ProcResumeUpdated {
                    instance: pid,
                    session_id: sid,
                    tool: "codex".to_string(),
                    resume_id: "res-1".to_string(),
                },
            ),
            (
                "proc_exited",
                Some(sid),
                KernelEventKind::ProcExited {
                    instance: pid,
                    session_id: sid,
                    code: Some(0),
                    reason: ExitReason::Code(0),
                },
            ),
            (
                "queue_enqueued",
                Some(sid),
                KernelEventKind::QueueEnqueued {
                    session_id: sid,
                    target: Some(pid),
                    item_id: [0x01; 16],
                },
            ),
            (
                "queue_delivered",
                Some(sid),
                KernelEventKind::QueueDelivered {
                    session_id: sid,
                    target: pid,
                    item_id: [0x01; 16],
                },
            ),
            (
                "ask_opened",
                Some(sid),
                KernelEventKind::AskOpened {
                    ask: AskRequest {
                        id: AskId(ask_id_raw),
                        session_id: sid,
                        proc: None,
                        kind: AskKind::Text,
                        summary: "Reason?".to_string(),
                        choices: vec![],
                        digest: digest_raw,
                        allowed_approvers: vec![],
                        created_ms: 4_000,
                    },
                },
            ),
            (
                "ask_replied",
                Some(sid),
                KernelEventKind::AskReplied {
                    id: AskId(ask_id_raw),
                    session_id: sid,
                    status: AskStatus::Replied,
                    approver: ActorId(actor_raw),
                },
            ),
            (
                "artifact_stored",
                Some(sid),
                KernelEventKind::ArtifactStored {
                    session_id: sid,
                    hash_hex: "ab".repeat(32),
                    size_bytes: 64,
                    mime: "text/plain".to_string(),
                },
            ),
            (
                "node_pressure",
                None,
                KernelEventKind::NodePressure {
                    disk: PressureLevel::Normal,
                    memory: PressureLevel::Elevated,
                    cpu_io: PressureLevel::Critical,
                },
            ),
        ];

        for (idx, (expected_kind, expected_sid, kind)) in kinds.into_iter().enumerate() {
            let expected_json = serde_json::to_string(&kind).unwrap();
            let ev = KernelEvent {
                seq: idx as u64 + 1,
                timestamp_ms: 5_000 + idx as u64,
                actor: ActorId(actor_raw),
                session_id: expected_sid,
                kind,
            };
            let ffi_ev = FfiKernelEvent::from(ev);
            assert_eq!(ffi_ev.seq, idx as u64 + 1);
            assert_eq!(ffi_ev.actor_hex, "12".repeat(32));
            assert_eq!(
                ffi_ev.session_id_hex,
                expected_sid.map(|s| hex::encode(s.0))
            );
            assert_eq!(ffi_ev.kind, expected_kind);
            assert_eq!(ffi_ev.payload_json, expected_json);
        }
    }

    #[test]
    fn queue_item_hex_parsers_and_dto_conversions() {
        use octoii_core::{ActorId, DeliveryMode, QueueItem, QueueItemId, QueueItemStatus};

        let raw_id = [0x9a; 16];
        let hex_id = "9a".repeat(16);
        assert_eq!(parse_queue_item_id_hex(&hex_id).unwrap(), QueueItemId(raw_id));
        assert!(matches!(
            parse_queue_item_id_hex("abcd"),
            Err(FfiError::InvalidArgument(_))
        ));

        assert!(matches!(
            parse_optional_proc_instance(Some("ab".repeat(16)), None),
            Err(FfiError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse_optional_proc_instance(None, Some(1)),
            Err(FfiError::InvalidArgument(_))
        ));
        assert_eq!(parse_optional_proc_instance(None, None).unwrap(), None);

        let sid = SessionId([0x22; 16]);
        let pid = ProcInstance {
            proc_id: ProcId([0x33; 16]),
            instance_gen: 5,
        };
        let item = QueueItem {
            id: QueueItemId(raw_id),
            session_id: sid,
            target: Some(pid),
            sender: ActorId([0x12; 32]),
            text: "hello".to_string(),
            mode: DeliveryMode::Coalesce,
            status: QueueItemStatus::Delivered,
            created_ms: 1000,
            delivered_ms: Some(1005),
            attribute_sender: false,
        };
        let ffi = FfiQueueItem::from(item);
        assert_eq!(ffi.id_hex, hex_id);
        assert_eq!(ffi.session_id_hex, "22".repeat(16));
        assert_eq!(ffi.target_proc_id_hex.as_deref(), Some("33".repeat(16).as_str()));
        assert_eq!(ffi.target_proc_gen, Some(5));
        assert_eq!(ffi.sender_hex, "12".repeat(32));
        assert_eq!(ffi.text, "hello");
        assert_eq!(ffi.mode, FfiDeliveryMode::Coalesce);
        assert_eq!(ffi.status, FfiQueueItemStatus::Delivered);
        assert_eq!(ffi.created_ms, 1000);
        assert_eq!(ffi.delivered_ms, Some(1005));
    }

    #[test]
    fn stop_signal_proc_snapshot_and_grep_match_dto_conversions() {
        use octoii_core::{GrepMatch, ProcReadSnapshot, StopSignal};

        assert_eq!(StopSignal::from(FfiStopSignal::Interrupt), StopSignal::Interrupt);
        assert_eq!(StopSignal::from(FfiStopSignal::Terminate), StopSignal::Terminate);
        assert_eq!(StopSignal::from(FfiStopSignal::Kill), StopSignal::Kill);
        assert_eq!(FfiStopSignal::from(StopSignal::Interrupt), FfiStopSignal::Interrupt);
        assert_eq!(FfiStopSignal::from(StopSignal::Terminate), FfiStopSignal::Terminate);
        assert_eq!(FfiStopSignal::from(StopSignal::Kill), FfiStopSignal::Kill);

        let snap = FfiProcSnapshot::from(ProcReadSnapshot {
            target: ProcInstance {
                proc_id: ProcId([0x44; 16]),
                instance_gen: 9,
            },
            cols: 100,
            rows: 30,
            in_alt_screen: true,
            visible_text: "ERR_NEEDLE_42".to_string(),
            history_tail: Some("prev line".to_string()),
            last_resume_tool: Some("claude".to_string()),
            last_resume_id: Some("res-77".to_string()),
            last_command_output: None,
            last_command_exit_code: None,
            last_region_output: None,
        });
        assert_eq!(snap.proc_id_hex, "44".repeat(16));
        assert_eq!(snap.instance_gen, 9);
        assert_eq!(snap.cols, 100);
        assert_eq!(snap.rows, 30);
        assert!(snap.in_alt_screen);
        assert_eq!(snap.visible_text, "ERR_NEEDLE_42");
        assert_eq!(snap.history_tail.as_deref(), Some("prev line"));
        assert_eq!(snap.last_resume_tool.as_deref(), Some("claude"));
        assert_eq!(snap.last_resume_id.as_deref(), Some("res-77"));

        let grep_match = FfiGrepMatch::from(GrepMatch {
            line: 42,
            text: "ERR_NEEDLE_42".to_string(),
            is_match: true,
            spans: vec![octoii_core::GrepSpan { start: 4, end: 13 }],
        });
        assert_eq!(grep_match.line, 42);
        assert_eq!(grep_match.text, "ERR_NEEDLE_42");
        assert!(grep_match.is_match);
        assert_eq!(grep_match.spans, vec![FfiGrepSpan { start: 4, end: 13 }]);
    }

    #[test]
    fn typed_osc_events_and_invite_uri_parsers_roundtrip() {
        use octoii_core::{
            ActorId, Caps, GrantBudget, GrantClaims, GrantId, GrantScope, NetScope, NodeId,
            SignedGrant,
        };
        use octoii_osc::osc7900::{
            BadgeOp, BadgePayload, BadgeScope, BadgeTone, Osc7900Frame, PromptInput, PromptItem,
            PromptMode, PromptOp, PromptPayload, PromptStyle, RegionKind, RegionOp, RegionPayload,
        };
        use octoii_osc::osc7901::{Osc7901Message, Osc7901Op};

        let badge = FfiOscEvent::from(&StreamEvent::Osc7900(Osc7900Frame::Badge(
            BadgePayload {
                op: BadgeOp::Set,
                id: "model".into(),
                scope: BadgeScope::Cmd,
                tone: BadgeTone::Info,
                value: Some("opus".into()),
                label: Some("Opus".into()),
            },
        )));
        assert!(matches!(
            badge,
            FfiOscEvent::Badge { item } if item.id == "model" && item.tone == "info"
        ));

        let region = FfiOscEvent::from(&StreamEvent::Osc7900(Osc7900Frame::Region(
            RegionPayload {
                op: RegionOp::Start,
                id: "r1".into(),
                kind: Some(RegionKind::Diff),
                title: Some("Patch".into()),
                status: None,
                reference: None,
                truncated: false,
            },
        )));
        assert!(matches!(
            region,
            FfiOscEvent::Region { mark } if mark.id == "r1" && mark.kind.as_deref() == Some("diff")
        ));

        let prompt = FfiOscEvent::from(&StreamEvent::Osc7900(Osc7900Frame::Prompt(
            PromptPayload {
                op: PromptOp::Set,
                id: "p1".into(),
                input: PromptInput::None,
                placeholder: None,
                submit: b"\r".to_vec(),
                items: vec![PromptItem {
                    label: "Allow".into(),
                    send: b"1\r".to_vec(),
                    style: PromptStyle::Primary,
                    mode: PromptMode::Send,
                }],
            },
        )));
        assert!(matches!(
            prompt,
            FfiOscEvent::Prompt { state } if state.id == "p1" && state.items[0].button_display.contains("Allow")
        ));

        let chat = FfiOscEvent::from(&StreamEvent::Osc7901(Osc7901Message {
            id: "m1".into(),
            op: Osc7901Op::Upsert,
            to: Some("user".into()),
            body: Some("done".into()),
            body_ref: None,
            refs: vec![],
        }));
        assert!(matches!(
            chat,
            FfiOscEvent::ChatMessage { msg } if msg.id == "m1" && msg.body.as_deref() == Some("done")
        ));

        // Pair URI parse roundtrip
        let node_id = NodeId([0xab; 32]);
        let pair_uri = PairInvite::new(
            node_id,
            "macbook-pro",
            vec!["127.0.0.1:4433".into()],
            None,
            999_999,
            [0x12; 16],
        )
        .encode_uri()
        .unwrap();
        let parsed_pair = parse_pair_uri(pair_uri).unwrap();
        assert_eq!(parsed_pair.node_name, "macbook-pro");
        assert_eq!(parsed_pair.node_id_hex, hex::encode(node_id.0));
        assert_eq!(parsed_pair.fingerprint.len(), 19);

        // Join URI parse roundtrip
        let tmp = tempfile::tempdir().unwrap();
        let host_node = octoii_runtime::LocalNode::open(tmp.path().join("host")).unwrap();
        let issuer = host_node.root_actor();
        let subject = ActorId([0x66; 32]);
        let grant = SignedGrant::sign(
            GrantClaims {
                id: GrantId([0x77; 16]),
                parent_grant_id: None,
                issuer,
                subject,
                caps: Caps::COLLABORATOR_RO,
                scope: GrantScope {
                    sessions: None,
                    fs_scope: None,
                    net_scope: NetScope::None,
                    max_access: AccessMode::ReadOnly,
                    allowed_secrets: Default::default(),
                    allowed_nodes: None,
                },
                budget: GrantBudget::default(),
                issued_ms: 1000,
                expires_ms: Some(2000),
            },
            host_node.signer(),
        )
        .unwrap();
        let join_uri = JoinInvite::new(node_id, "macbook-pro", vec![], None, vec![grant])
            .unwrap()
            .encode_uri()
            .unwrap();
        let parsed_join = parse_join_uri(join_uri).unwrap();
        assert_eq!(parsed_join.granted_caps_bits, Caps::COLLABORATOR_RO.0);
        assert!(parsed_join.is_wildcard_sessions);
    }
}
