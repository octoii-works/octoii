//! UniFFI 0.33 DTO records, enums, error mapping, and pure conversion helpers.

use octoii_client::ClientError;
use octoii_core::{
    ExitReason, HostPressureLevel, ProcId, Ring0Session, SessionId, SessionStatus, SizeClaimMode,
    SizeOwnerSnapshot, TerminalRole,
};
use octoii_osc::filter::StreamEvent;
use octoii_protocol::{FileSlice, NodeInfo, NodeMetrics, ProcStateView, ProcView, TerminalStreamEvent};
use octoii_stream::checkpoint::{HistoryPage, ViewportCheckpoint};
use octoii_stream::codec::decode_payload;

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("{code}: {message}")]
    Kernel { code: String, message: String },

    #[error("transport error: {0}")]
    Transport(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("connection closed")]
    Closed,
}

impl From<ClientError> for FfiError {
    fn from(err: ClientError) -> Self {
        match err {
            ClientError::Kernel(k) => Self::Kernel {
                code: k.code.as_str().to_string(),
                message: k.message,
            },
            ClientError::Closed => Self::Closed,
            ClientError::Io(e) => Self::Transport(e.to_string()),
            ClientError::Wire(s) => Self::Transport(s),
            ClientError::UnexpectedReply => {
                Self::Transport("unexpected reply variant from daemon".to_string())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiTerminalRole {
    Observer,
    Controller,
}

impl From<FfiTerminalRole> for TerminalRole {
    fn from(role: FfiTerminalRole) -> Self {
        match role {
            FfiTerminalRole::Observer => Self::Observer,
            FfiTerminalRole::Controller => Self::Controller,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSizeClaimMode {
    Request,
    Take,
}

impl From<FfiSizeClaimMode> for SizeClaimMode {
    fn from(mode: FfiSizeClaimMode) -> Self {
        match mode {
            FfiSizeClaimMode::Request => Self::Request,
            FfiSizeClaimMode::Take => Self::Take,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSessionStatus {
    Active,
    Archived,
    Deleted,
}

impl From<SessionStatus> for FfiSessionStatus {
    fn from(status: SessionStatus) -> Self {
        match status {
            SessionStatus::Active => Self::Active,
            SessionStatus::Archived => Self::Archived,
            SessionStatus::Deleted => Self::Deleted,
        }
    }
}

impl From<FfiSessionStatus> for SessionStatus {
    fn from(status: FfiSessionStatus) -> Self {
        match status {
            FfiSessionStatus::Active => Self::Active,
            FfiSessionStatus::Archived => Self::Archived,
            FfiSessionStatus::Deleted => Self::Deleted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiNodeInfo {
    pub host_id_hex: String,
    pub name: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub vault_proxy_addr: Option<String>,
}

impl From<NodeInfo> for FfiNodeInfo {
    fn from(info: NodeInfo) -> Self {
        Self {
            host_id_hex: hex::encode(info.host_id.0),
            name: info.name,
            os: info.os,
            arch: info.arch,
            version: info.version,
            vault_proxy_addr: info.vault_proxy_addr,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiNodeMetrics {
    pub uptime_ms: u64,
    pub active_local_procs: u32,
    pub disk_available_percent: Option<u8>,
    pub disk_pressure: String,
    pub memory_pressure: String,
    pub cpu_io_pressure: String,
}

impl From<NodeMetrics> for FfiNodeMetrics {
    fn from(m: NodeMetrics) -> Self {
        Self {
            uptime_ms: m.uptime_ms,
            active_local_procs: m.active_local_procs,
            disk_available_percent: m.disk_available_percent,
            disk_pressure: pressure_to_str(m.disk_pressure).to_string(),
            memory_pressure: pressure_to_str(m.memory_pressure).to_string(),
            cpu_io_pressure: pressure_to_str(m.cpu_io_pressure).to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiSession {
    pub id_hex: String,
    pub home_node_hex: String,
    pub status: FfiSessionStatus,
    pub rev: u64,
    pub cwd: String,
    pub metadata_json: String,
    pub created_ms: u64,
    pub updated_ms: u64,
}

impl From<Ring0Session> for FfiSession {
    fn from(s: Ring0Session) -> Self {
        Self {
            id_hex: hex::encode(s.id.0),
            home_node_hex: hex::encode(s.home_node.0),
            status: s.status.into(),
            rev: s.rev,
            cwd: s.fs_scope.cwd.to_string_lossy().into_owned(),
            metadata_json: String::from_utf8_lossy(&s.metadata).into_owned(),
            created_ms: s.created_ms,
            updated_ms: s.updated_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiFileSlice {
    pub path: String,
    pub content: String,
    pub start_line: u32,
    pub total_lines: u32,
    pub truncated: bool,
}

impl From<FileSlice> for FfiFileSlice {
    fn from(slice: FileSlice) -> Self {
        Self {
            path: slice.path.to_string_lossy().into_owned(),
            content: slice.content,
            start_line: slice.start_line,
            total_lines: slice.total_lines,
            truncated: slice.truncated,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiProc {
    pub proc_id_hex: String,
    pub instance_gen: u64,
    pub session_id_hex: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub state: String,
    pub exit_code: Option<i32>,
    pub created_ms: u64,
    pub exited_ms: Option<u64>,
}

impl From<ProcView> for FfiProc {
    fn from(p: ProcView) -> Self {
        let (state, exit_code) = match p.state {
            ProcStateView::Running => ("running".to_string(), None),
            ProcStateView::Paused => ("paused".to_string(), None),
            ProcStateView::Exited { code, .. } => ("exited".to_string(), code),
            ProcStateView::Failed { .. } => ("failed".to_string(), None),
        };
        Self {
            proc_id_hex: hex::encode(p.instance.proc_id.0),
            instance_gen: p.instance.instance_gen,
            session_id_hex: hex::encode(p.session_id.0),
            program: p.program,
            args: p.args,
            cwd: p.cwd.to_string_lossy().into_owned(),
            state,
            exit_code,
            created_ms: p.created_ms,
            exited_ms: p.exited_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiSizeOwner {
    pub owner_attachment_id: Option<u64>,
    pub size_epoch: u64,
    pub cols: u16,
    pub rows: u16,
}

impl From<SizeOwnerSnapshot> for FfiSizeOwner {
    fn from(snap: SizeOwnerSnapshot) -> Self {
        Self {
            owner_attachment_id: snap.owner.map(|id| id.0),
            size_epoch: snap.size_epoch,
            cols: snap.size.cols,
            rows: snap.size.rows,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiViewportCheckpoint {
    pub viewport_ansi: Vec<u8>,
    pub stream_offset: u64,
    pub cols: u16,
    pub rows: u16,
    pub has_scrollback_history: bool,
    pub total_scrollback_lines: u64,
}

impl TryFrom<ViewportCheckpoint> for FfiViewportCheckpoint {
    type Error = FfiError;

    fn try_from(ckpt: ViewportCheckpoint) -> Result<Self, Self::Error> {
        let viewport_ansi = decode_payload(&ckpt.viewport_ansi)
            .map_err(|e| FfiError::Transport(format!("failed to decode viewport checkpoint: {e}")))?
            .to_vec();
        Ok(Self {
            viewport_ansi,
            stream_offset: ckpt.stream_offset,
            cols: ckpt.cols,
            rows: ckpt.rows,
            has_scrollback_history: ckpt.has_scrollback_history,
            total_scrollback_lines: ckpt.total_scrollback_lines,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiHistoryPage {
    pub lines_ansi: Vec<u8>,
    pub start_line: u64,
    pub end_line: u64,
    pub has_more: bool,
}

impl TryFrom<HistoryPage> for FfiHistoryPage {
    type Error = FfiError;

    fn try_from(page: HistoryPage) -> Result<Self, Self::Error> {
        let lines_ansi = decode_payload(&page.encoded_lines)
            .map_err(|e| FfiError::Transport(format!("failed to decode history page: {e}")))?
            .to_vec();
        Ok(Self {
            lines_ansi,
            start_line: page.start_line,
            end_line: page.end_line,
            has_more: page.has_more,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiTerminalEvent {
    Output { bytes: Vec<u8> },
    SizeOwnerChanged { owner: FfiSizeOwner },
    OscEvent { kind: String, json: String },
    Exited { code: Option<i32>, reason: String },
}

pub(crate) fn convert_terminal_event(event: TerminalStreamEvent) -> Result<FfiTerminalEvent, FfiError> {
    match event {
        TerminalStreamEvent::Output(frame) => {
            let bytes = decode_payload(&frame)
                .map_err(|e| FfiError::Transport(format!("failed to decode output frame: {e}")))?
                .to_vec();
            Ok(FfiTerminalEvent::Output { bytes })
        }
        TerminalStreamEvent::SizeOwnerChanged(owner) => Ok(FfiTerminalEvent::SizeOwnerChanged {
            owner: FfiSizeOwner::from(owner),
        }),
        TerminalStreamEvent::OscEvent(osc) => {
            let kind = osc_event_kind(&osc).to_string();
            let json = serde_json::to_string(&osc)
                .map_err(|e| FfiError::Transport(format!("failed to serialize OSC event: {e}")))?;
            Ok(FfiTerminalEvent::OscEvent { kind, json })
        }
        TerminalStreamEvent::Exited { code, reason } => Ok(FfiTerminalEvent::Exited {
            code,
            reason: exit_reason_to_string(reason),
        }),
    }
}

pub(crate) fn parse_session_id_hex(raw: &str) -> Result<SessionId, FfiError> {
    parse_id_16(raw, "session_id_hex").map(SessionId)
}

pub(crate) fn parse_proc_id_hex(raw: &str) -> Result<ProcId, FfiError> {
    parse_id_16(raw, "proc_id_hex").map(ProcId)
}

fn parse_id_16(raw: &str, field: &str) -> Result<[u8; 16], FfiError> {
    if raw.len() != 32 {
        return Err(FfiError::InvalidArgument(format!(
            "{field} must be 32 hex characters, got {}",
            raw.len()
        )));
    }
    let mut out = [0u8; 16];
    hex::decode_to_slice(raw, &mut out)
        .map_err(|e| FfiError::InvalidArgument(format!("invalid {field}: {e}")))?;
    Ok(out)
}

fn pressure_to_str(level: HostPressureLevel) -> &'static str {
    match level {
        HostPressureLevel::Normal => "normal",
        HostPressureLevel::Elevated => "elevated",
        HostPressureLevel::Critical => "critical",
    }
}

fn osc_event_kind(event: &StreamEvent) -> &'static str {
    match event {
        StreamEvent::Osc7501(_) => "osc7501",
        StreamEvent::Osc7577(_) => "osc7577",
        StreamEvent::Osc3008(_) => "osc3008",
        StreamEvent::Osc133(_) => "osc133",
        StreamEvent::Osc7900(_) => "osc7900",
        StreamEvent::Osc7901(_) => "osc7901",
        StreamEvent::Cwd(_) => "cwd",
        StreamEvent::Title(_) => "title",
        StreamEvent::Progress(_) => "progress",
        StreamEvent::Notify(_) => "notify",
        StreamEvent::Bel => "bel",
    }
}

fn exit_reason_to_string(reason: ExitReason) -> String {
    match reason {
        ExitReason::Code(c) => format!("code:{c}"),
        ExitReason::Signal(s) => format!("signal:{s}"),
        ExitReason::OomKilled => "oom_killed".to_string(),
        ExitReason::HostPressureKilled => "host_pressure_killed".to_string(),
        ExitReason::BudgetExceeded => "budget_exceeded".to_string(),
        ExitReason::StoppedByCaller => "stopped_by_caller".to_string(),
        ExitReason::Lost => "lost".to_string(),
    }
}
