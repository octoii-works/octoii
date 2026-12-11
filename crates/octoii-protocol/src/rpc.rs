//! Ring 0 `octoii/v1` RPC request/reply and terminal stream event vocabulary.

use std::collections::BTreeMap;
use std::path::PathBuf;

use octoii_core::{
    AccessMode, ActorId, ArtifactBlob, ArtifactMeta, AskId, AskKind, AskRecord, DeliveryMode,
    EventSubId, ExitReason, FsScope, GrantId, GrepMatch, GrepQuery, NetScope, NodeId,
    ParentExitPolicy, PressureLevel, ProcActivity, ProcId, ProcInstance, ProcIo, ProcReadSnapshot,
    PtySize, QueueItem, QueueItemId, Session, SessionId, SessionStatus, SizeClaimMode,
    SizeOwnerSnapshot, StopSignal, TerminalAttachmentId, TerminalKey, TerminalRole,
};
use octoii_layout::SessionLayout;
use octoii_osc::filter::StreamEvent;
use octoii_stream::checkpoint::{HistoryPage, ViewportCheckpoint};
use octoii_stream::codec::EncodedFrame;
use serde::{Deserialize, Serialize};

/// Static metadata identifying a Ring 0 Node.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub node_id: NodeId,
    pub name: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub vault_proxy_addr: Option<String>,
}

/// Live Ring 0 host resource & pressure sample (`node.metrics`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NodeMetrics {
    pub uptime_ms: u64,
    pub active_local_procs: u32,
    pub disk_available_percent: Option<u8>,
    pub disk_pressure: PressureLevel,
    pub memory_pressure: PressureLevel,
    pub cpu_io_pressure: PressureLevel,
}

/// Bounded line slice returned by `session.fs_read` (e.g. `OSC 8` hover micro-preview).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileSlice {
    pub path: PathBuf,
    pub content: String,
    pub start_line: u32,
    pub total_lines: u32,
    pub truncated: bool,
}

/// Request envelope for `proc.spawn`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpawnProcRequest {
    pub session_id: SessionId,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub size: PtySize,
    pub access_mode: AccessMode,
    pub parent: Option<ProcInstance>,
    pub parent_exit_policy: ParentExitPolicy,
    pub sandboxed: bool,
    #[serde(default)]
    pub io: ProcIo,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Secret references resolved from the kernel Vault and injected at spawn boundary
    /// (with automatic output redaction so secret values never echo back out of PTY).
    #[serde(default)]
    pub secret_refs: Vec<String>,
    /// Optional explicit network ceiling (`None` defaults to `NetScope::None` when `sandboxed`,
    /// or `NetScope::Full` otherwise; never exceeds parent grant/proc `NetScope`).
    #[serde(default)]
    pub net_scope: Option<NetScope>,
}

/// Public Ring 0 process lifecycle state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcStateView {
    Running,
    Paused,
    Exited {
        code: Option<i32>,
        reason: ExitReason,
    },
    Failed {
        reason: String,
    },
}

impl ProcStateView {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Exited { .. } | Self::Failed { .. })
    }
}

/// Snapshot of a Ring 0 `Proc`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcView {
    pub instance: ProcInstance,
    pub session_id: SessionId,
    pub node_id: NodeId,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    pub access_mode: AccessMode,
    pub parent: Option<ProcInstance>,
    pub parent_exit_policy: ParentExitPolicy,
    pub state: ProcStateView,
    pub activity: ProcActivity,
    pub created_ms: u64,
    pub exited_ms: Option<u64>,
    #[serde(default)]
    pub io: ProcIo,
}

/// Bounded raw byte chunk drained from a headless `ProcIo::Pipe` child process.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PipeChunk {
    #[serde(with = "serde_bytes")]
    pub stdout: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub stderr: Vec<u8>,
    pub eof: bool,
}

/// Initial Viewport-First reply returned immediately on `terminal.attach`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalAttached {
    pub target: ProcInstance,
    pub attachment_id: TerminalAttachmentId,
    pub role: TerminalRole,
    pub size_owner: SizeOwnerSnapshot,
    pub checkpoint: ViewportCheckpoint,
}

/// Server-to-client multiplexed terminal stream event.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalStreamEvent {
    /// Clean, filtered, batched, and adaptively compressed PTY output frame.
    Output(EncodedFrame),
    /// Active `SizeOwner` or PTY dimensions changed.
    SizeOwnerChanged(SizeOwnerSnapshot),
    /// Typed RFC-0000 / RFC-0001 semantic event (`OSC 7900/7901/7501/7577/3008/133/...`).
    OscEvent(StreamEvent),
    /// Process exited; stream will close after flushing final frames.
    Exited {
        code: Option<i32>,
        reason: ExitReason,
    },
}

/// Subscription acknowledgement returned by `events.watch`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EventSubscription {
    pub sub_id: EventSubId,
    pub latest_seq: u64,
}

/// Request envelope for `ask.request`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OpenAskRequest {
    pub session_id: SessionId,
    pub proc: Option<ProcInstance>,
    pub kind: AskKind,
    pub summary: String,
    pub choices: Vec<String>,
    pub digest: [u8; 32],
    pub allowed_approvers: Vec<ActorId>,
    pub idempotency_key: Option<String>,
}

/// Request envelope for `proc.send`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SendProcMessageRequest {
    pub session_id: SessionId,
    pub target: Option<ProcInstance>,
    pub text: String,
    pub mode: DeliveryMode,
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub attribute_sender: bool,
}

/// Unified `octoii/v1` RPC calls.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RpcCall {
    // --- Node ---
    NodeInfo,
    NodeMetrics,

    // --- Session ---
    SessionCreate {
        title: String,
        fs_scope: FsScope,
        tags: Vec<String>,
    },
    SessionList,
    SessionGet {
        session_id: SessionId,
    },
    SessionUpdateState {
        session_id: SessionId,
        expected_rev: u64,
        status: SessionStatus,
    },
    SessionUpdateLayout {
        session_id: SessionId,
        expected_rev: u64,
        layout: SessionLayout,
    },
    SessionFsRead {
        session_id: SessionId,
        path: PathBuf,
        start_line: u32,
        max_lines: u16,
    },

    // --- Proc ---
    ProcSpawn(SpawnProcRequest),
    ProcList {
        session_id: Option<SessionId>,
    },
    ProcGet {
        target: ProcInstance,
    },
    ProcStop {
        target: ProcInstance,
        signal: StopSignal,
        cascade: bool,
    },
    ProcRead {
        target: ProcInstance,
        history_lines: u16,
    },
    ProcGrep {
        target: ProcInstance,
        query: GrepQuery,
    },
    ProcPause {
        target: ProcInstance,
    },
    ProcResume {
        target: ProcInstance,
    },
    ProcWait {
        waiter: Option<ProcId>,
        targets: Vec<ProcInstance>,
        timeout_ms: Option<u64>,
    },
    ProcPipeWrite {
        target: ProcInstance,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
        close_stdin: bool,
    },
    ProcPipeRead {
        target: ProcInstance,
        max_bytes: u32,
        timeout_ms: Option<u64>,
    },

    // --- Terminal ---
    TerminalAttach {
        target: ProcInstance,
        role: TerminalRole,
        initial_size: Option<PtySize>,
    },
    TerminalDetach {
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
    },
    TerminalInput {
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
        keys: Vec<TerminalKey>,
        /// Optional `OSC 7900 prompt` ID for atomic anti-race validation (RFC-0001 §2.3).
        #[serde(default)]
        expected_prompt_id: Option<String>,
    },
    TerminalClaimSize {
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
        mode: SizeClaimMode,
        size: PtySize,
    },
    TerminalReleaseSize {
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
    },
    TerminalHistory {
        target: ProcInstance,
        before_line: u64,
        max_lines: u16,
    },

    // --- Grant & Vault ---
    GrantRevoke {
        grant_id: GrantId,
    },
    ActorRevoke {
        actor: ActorId,
    },
    VaultBindSecret {
        caller_token: String,
        secret_ref: String,
        allowed_hosts: Vec<String>,
        header_name: String,
        header_prefix: String,
        secret_value: String,
    },
    VaultRevokeCaller {
        caller_token: String,
    },

    // --- Event Bus & Human-in-the-Loop Ask ---
    EventsWatch {
        /// Replay events strictly newer than `after_seq` (0 = replay retained log from start).
        after_seq: u64,
        /// Optional session filter.
        session_id: Option<SessionId>,
    },
    EventsUnwatch {
        sub_id: EventSubId,
    },
    AskRequest(OpenAskRequest),
    AskReply {
        id: AskId,
        digest: [u8; 32],
        answer: String,
        idempotency_key: Option<String>,
    },
    AskList {
        session_id: Option<SessionId>,
        pending_only: bool,
    },

    // --- Artifacts ---
    ArtifactPut {
        session_id: SessionId,
        mime: String,
        name: Option<String>,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
        idempotency_key: Option<String>,
    },
    ArtifactGet {
        session_id: SessionId,
        hash_hex: String,
    },
    ArtifactStat {
        session_id: SessionId,
        hash_hex: String,
    },
    ArtifactList {
        session_id: SessionId,
    },

    // --- Delivery Queue ---
    ProcSend(SendProcMessageRequest),
    QueueList {
        session_id: SessionId,
        target: Option<ProcInstance>,
        pending_only: bool,
    },
    QueueCancel {
        session_id: SessionId,
        item_id: QueueItemId,
    },
    QueueClear {
        session_id: SessionId,
        target: Option<ProcInstance>,
    },
}

/// Typed `octoii/v1` RPC replies.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RpcReply {
    Ack,
    NodeInfo(NodeInfo),
    NodeMetrics(NodeMetrics),
    Session(Session),
    Sessions(Vec<Session>),
    FileSlice(FileSlice),
    Proc(ProcView),
    Procs(Vec<ProcView>),
    Stopped(Vec<ProcInstance>),
    ProcSnapshot(ProcReadSnapshot),
    GrepMatches(Vec<GrepMatch>),
    PipeChunk(PipeChunk),
    Attached(TerminalAttached),
    SizeOwner(SizeOwnerSnapshot),
    History(HistoryPage),
    EventSubscribed(EventSubscription),
    Ask(AskRecord),
    Asks(Vec<AskRecord>),
    ArtifactMeta(ArtifactMeta),
    ArtifactBlob(ArtifactBlob),
    Artifacts(Vec<ArtifactMeta>),
    QueueItem(QueueItem),
    QueueItems(Vec<QueueItem>),
    ClearedCount(u32),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{WireFrame, decode_frame, encode_frame};

    #[test]
    fn artifact_rpc_frames_roundtrip_via_postcard() {
        let sid = SessionId([0x12; 16]);
        let hash_hex = "ab".repeat(32);
        let meta = ArtifactMeta {
            hash_hex: hash_hex.clone(),
            session_id: sid,
            size_bytes: 4,
            mime: "application/octet-stream".to_string(),
            name: Some("blob.bin".to_string()),
            created_ms: 12345,
        };
        let blob = ArtifactBlob {
            meta: meta.clone(),
            bytes: vec![1, 2, 3, 4],
        };

        let frames = [
            WireFrame::request(
                1,
                vec![],
                RpcCall::ArtifactPut {
                    session_id: sid,
                    mime: "application/octet-stream".to_string(),
                    name: Some("blob.bin".to_string()),
                    bytes: vec![1, 2, 3, 4],
                    idempotency_key: Some("idem-1".to_string()),
                },
            ),
            WireFrame::request(
                2,
                vec![],
                RpcCall::ArtifactGet {
                    session_id: sid,
                    hash_hex: hash_hex.clone(),
                },
            ),
            WireFrame::request(
                3,
                vec![],
                RpcCall::ArtifactStat {
                    session_id: sid,
                    hash_hex,
                },
            ),
            WireFrame::request(4, vec![], RpcCall::ArtifactList { session_id: sid }),
            WireFrame::response(1, Ok(RpcReply::ArtifactMeta(meta.clone()))),
            WireFrame::response(2, Ok(RpcReply::ArtifactBlob(blob))),
            WireFrame::response(4, Ok(RpcReply::Artifacts(vec![meta]))),
        ];

        for frame in frames {
            let wire = encode_frame(&frame).unwrap();
            assert_eq!(decode_frame(&wire).unwrap(), frame);
        }
    }

    #[test]
    fn queue_rpc_frames_roundtrip_via_cbor() {
        let sid = SessionId([0x21; 16]);
        let inst = ProcInstance {
            proc_id: ProcId([0x32; 16]),
            instance_gen: 2,
        };
        let item_id = QueueItemId([0x43; 16]);
        let item = QueueItem {
            id: item_id,
            session_id: sid,
            target: Some(inst),
            sender: ActorId([0x54; 32]),
            text: "continue".to_string(),
            mode: DeliveryMode::Steer,
            status: octoii_core::QueueItemStatus::Queued,
            created_ms: 9001,
            delivered_ms: None,
            attribute_sender: false,
        };

        let frames = [
            WireFrame::request(
                10,
                vec![],
                RpcCall::ProcSend(SendProcMessageRequest {
                    session_id: sid,
                    target: Some(inst),
                    text: "continue".to_string(),
                    mode: DeliveryMode::Steer,
                    idempotency_key: Some("k-1".to_string()),
                    attribute_sender: false,
                }),
            ),
            WireFrame::request(
                11,
                vec![],
                RpcCall::QueueList {
                    session_id: sid,
                    target: Some(inst),
                    pending_only: true,
                },
            ),
            WireFrame::request(
                12,
                vec![],
                RpcCall::QueueCancel {
                    session_id: sid,
                    item_id,
                },
            ),
            WireFrame::request(
                13,
                vec![],
                RpcCall::QueueClear {
                    session_id: sid,
                    target: None,
                },
            ),
            WireFrame::response(10, Ok(RpcReply::QueueItem(item.clone()))),
            WireFrame::response(11, Ok(RpcReply::QueueItems(vec![item]))),
            WireFrame::response(13, Ok(RpcReply::ClearedCount(3))),
        ];

        for frame in frames {
            let wire = encode_frame(&frame).unwrap();
            assert_eq!(decode_frame(&wire).unwrap(), frame);
        }
    }

    #[test]
    fn proc_stop_read_grep_rpc_frames_roundtrip_via_cbor() {
        let inst = ProcInstance {
            proc_id: ProcId([0x77; 16]),
            instance_gen: 4,
        };
        let snapshot = ProcReadSnapshot {
            target: inst,
            cols: 120,
            rows: 40,
            in_alt_screen: false,
            visible_text: "hello\nERR_NEEDLE_42\n".to_string(),
            history_tail: Some("older line".to_string()),
            last_resume_tool: Some("codex".to_string()),
            last_resume_id: Some("res-42".to_string()),
            last_command_output: Some("ok\n".to_string()),
            last_command_exit_code: Some(0),
            last_region_output: Some("region body".to_string()),
        };
        let matches = vec![GrepMatch {
            line: 12,
            text: "ERR_NEEDLE_42".to_string(),
            is_match: true,
            spans: vec![octoii_core::GrepSpan { start: 4, end: 13 }],
        }];

        let frames = [
            WireFrame::request(
                20,
                vec![],
                RpcCall::ProcStop {
                    target: inst,
                    signal: StopSignal::Interrupt,
                    cascade: false,
                },
            ),
            WireFrame::request(
                21,
                vec![],
                RpcCall::ProcStop {
                    target: inst,
                    signal: StopSignal::Terminate,
                    cascade: true,
                },
            ),
            WireFrame::request(
                22,
                vec![],
                RpcCall::ProcStop {
                    target: inst,
                    signal: StopSignal::Kill,
                    cascade: true,
                },
            ),
            WireFrame::request(
                23,
                vec![],
                RpcCall::ProcRead {
                    target: inst,
                    history_lines: 200,
                },
            ),
            WireFrame::request(
                24,
                vec![],
                RpcCall::ProcGrep {
                    target: inst,
                    query: GrepQuery {
                        pattern: "needle_\\d+".to_string(),
                        regex: true,
                        case_insensitive: true,
                        smart_case: false,
                        word: false,
                        invert_match: false,
                        context_before: 1,
                        context_after: 1,
                        max_matches: 25,
                    },
                },
            ),
            WireFrame::response(20, Ok(RpcReply::Stopped(vec![inst]))),
            WireFrame::response(23, Ok(RpcReply::ProcSnapshot(snapshot))),
            WireFrame::response(24, Ok(RpcReply::GrepMatches(matches))),
        ];

        for frame in frames {
            let wire = encode_frame(&frame).unwrap();
            assert_eq!(decode_frame(&wire).unwrap(), frame);
        }
    }

    #[test]
    fn pipe_rpc_frames_roundtrip_via_cbor() {
        let sid = SessionId([0x88; 16]);
        let nid = NodeId([0x99; 32]);
        let inst = ProcInstance {
            proc_id: ProcId([0xaa; 16]),
            instance_gen: 3,
        };
        let spawn_req = SpawnProcRequest {
            session_id: sid,
            program: "/usr/bin/python3".to_string(),
            args: vec!["-u".to_string(), "server.py".to_string()],
            cwd: Some(PathBuf::from("/tmp/ws")),
            env: BTreeMap::from([("MCP_MODE".to_string(), "stdio".to_string())]),
            size: PtySize::default(),
            access_mode: AccessMode::Auto,
            parent: None,
            parent_exit_policy: ParentExitPolicy::CascadeStop,
            sandboxed: true,
            io: ProcIo::Pipe,
            idempotency_key: None,
            secret_refs: Vec::new(),
            net_scope: None,
        };
        let proc_view = ProcView {
            instance: inst,
            session_id: sid,
            node_id: nid,
            program: "/usr/bin/python3".to_string(),
            args: vec!["-u".to_string(), "server.py".to_string()],
            cwd: PathBuf::from("/tmp/ws"),
            pid: Some(4242),
            pgid: Some(4242),
            access_mode: AccessMode::Auto,
            parent: None,
            parent_exit_policy: ParentExitPolicy::CascadeStop,
            state: ProcStateView::Running,
            activity: ProcActivity::Idle,
            created_ms: 1234,
            exited_ms: None,
            io: ProcIo::Pipe,
        };
        let chunk = PipeChunk {
            stdout: vec![0x00, b'{', b'"', b'o', b'k', b'"', b'}', b'\n', 0xff],
            stderr: b"warn\nline2\n".to_vec(),
            eof: true,
        };

        let frames = [
            WireFrame::request(30, vec![], RpcCall::ProcSpawn(spawn_req)),
            WireFrame::request(
                31,
                vec![],
                RpcCall::ProcPipeWrite {
                    target: inst,
                    bytes: vec![0x00, 0x01, b'\n', b'\r', 0xfe, 0xff],
                    close_stdin: true,
                },
            ),
            WireFrame::request(
                32,
                vec![],
                RpcCall::ProcPipeRead {
                    target: inst,
                    max_bytes: 65_536,
                    timeout_ms: Some(1500),
                },
            ),
            WireFrame::response(30, Ok(RpcReply::Proc(proc_view))),
            WireFrame::response(31, Ok(RpcReply::Ack)),
            WireFrame::response(32, Ok(RpcReply::PipeChunk(chunk))),
        ];

        for frame in frames {
            let wire = encode_frame(&frame).unwrap();
            assert_eq!(decode_frame(&wire).unwrap(), frame);
        }
    }
}
