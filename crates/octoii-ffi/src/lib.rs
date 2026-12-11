//! UniFFI 0.33 4-object facade (`Client`, `Node`, `Session`, `Terminal`) for Apple & mobile clients.

pub mod dto;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use octoii_client::OctoiiClient;
use octoii_core::{
    AccessMode, FsScope, MountMode, ParentExitPolicy, ProcInstance, PtySize, SessionId,
    SignedGrant, TerminalAttachmentId, TerminalKey, VerifiedMount,
};
use octoii_layout::SessionLayout;
use octoii_protocol::{SpawnProcRequest, TerminalStreamEvent};
use octoii_tunnel::{Keypair, PeerAddr, Tunnel};
use tokio::sync::{Mutex, mpsc};

pub use dto::{
    FfiError, FfiFileSlice, FfiHistoryPage, FfiNodeInfo, FfiNodeMetrics, FfiProc, FfiSession,
    FfiSessionStatus, FfiSizeClaimMode, FfiSizeOwner, FfiTerminalEvent, FfiTerminalRole,
    FfiViewportCheckpoint,
};
use dto::{convert_terminal_event, parse_proc_id_hex, parse_session_id_hex};

uniffi::setup_scaffolding!();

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
                cascade,
            )
            .await?;
        Ok(u32::try_from(stopped.len()).unwrap_or(u32::MAX))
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
            rx: Mutex::new(rx),
        }))
    }
}

/// `Terminal` FFI object exposing binary stream consumption, input keys, `SizeOwner`, and history paging.
#[derive(uniffi::Object)]
pub struct OctoiiTerminalFfi {
    client: OctoiiClient,
    target: ProcInstance,
    attachment_id: TerminalAttachmentId,
    checkpoint: FfiViewportCheckpoint,
    size_owner: FfiSizeOwner,
    rx: Mutex<mpsc::UnboundedReceiver<TerminalStreamEvent>>,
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
    pub async fn next_event(&self) -> Option<FfiTerminalEvent> {
        let mut rx = self.rx.lock().await;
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
        ExitReason, HostId, HostPressureLevel, KernelError, ProcActivity, ProcId, Ring0Session,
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
            host_id: HostId([0x11; 32]),
            name: "mac-studio".to_string(),
            os: "macos".to_string(),
            arch: "aarch64".to_string(),
            version: "0.0.1".to_string(),
            vault_proxy_addr: Some("127.0.0.1:41234".to_string()),
        });
        assert_eq!(info.host_id_hex, "11".repeat(32));
        assert_eq!(info.vault_proxy_addr.as_deref(), Some("127.0.0.1:41234"));

        let metrics = FfiNodeMetrics::from(NodeMetrics {
            uptime_ms: 10_000,
            active_local_procs: 3,
            disk_available_percent: Some(72),
            disk_pressure: HostPressureLevel::Normal,
            memory_pressure: HostPressureLevel::Elevated,
            cpu_io_pressure: HostPressureLevel::Critical,
        });
        assert_eq!(metrics.disk_pressure, "normal");
        assert_eq!(metrics.memory_pressure, "elevated");
        assert_eq!(metrics.cpu_io_pressure, "critical");

        let scope = FsScope::empty(PathBuf::from("/tmp")).unwrap();
        let mut session = Ring0Session::open(SessionId([0x22; 16]), HostId([0x11; 32]), scope, 50);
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
            host_id: HostId([0x11; 32]),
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
        });
        assert_eq!(proc_ffi.state, "exited");
        assert_eq!(proc_ffi.exit_code, Some(0));
        assert_eq!(proc_ffi.instance_gen, 7);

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
}
