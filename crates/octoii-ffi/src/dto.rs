//! UniFFI 0.33 DTO records, enums, error mapping, and pure conversion helpers.

use octoii_client::{ClientError, OutboxFlushReport};
use octoii_core::{
    ActorId, ArtifactBlob, ArtifactMeta, AskId, AskKind, AskRecord, AskStatus, DeliveryMode,
    ExitReason, GrepMatch, GrepQuery, GrepSpan, JoinInvite, KernelEvent, KernelEventKind,
    PairInvite, PressureLevel, ProcId, ProcIo, ProcReadSnapshot, QueueItem, QueueItemId,
    QueueItemStatus, Session, SessionId, SessionStatus, SizeClaimMode, SizeOwnerSnapshot,
    StopSignal, TerminalRole,
};
use octoii_osc::filter::StreamEvent;
use octoii_osc::open_osc::Osc7501State;
use octoii_osc::osc7900::{
    BadgeOp, BadgeScope, BadgeTone, Osc7900Frame, PromptInput, PromptMode, PromptOp, PromptStyle,
    RegionOp, RegionStatus,
};
use octoii_osc::osc7901::Osc7901Op;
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
    pub node_id_hex: String,
    pub name: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub vault_proxy_addr: Option<String>,
}

impl From<NodeInfo> for FfiNodeInfo {
    fn from(info: NodeInfo) -> Self {
        Self {
            node_id_hex: hex::encode(info.node_id.0),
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
    pub title: String,
    pub tags: Vec<String>,
    pub status: FfiSessionStatus,
    pub rev: u64,
    pub cwd: String,
    pub metadata_json: String,
    pub created_ms: u64,
    pub updated_ms: u64,
}

impl From<Session> for FfiSession {
    fn from(s: Session) -> Self {
        Self {
            id_hex: hex::encode(s.id.0),
            home_node_hex: hex::encode(s.home_node.0),
            title: s.title,
            tags: s.tags,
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
    pub io: String,
    pub state: String,
    pub exit_code: Option<i32>,
    pub created_ms: u64,
    pub exited_ms: Option<u64>,
}

impl From<ProcView> for FfiProc {
    fn from(p: ProcView) -> Self {
        let io = match p.io {
            ProcIo::Pty => "pty".to_string(),
            ProcIo::Pipe => "pipe".to_string(),
        };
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
            io,
            state,
            exit_code,
            created_ms: p.created_ms,
            exited_ms: p.exited_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiStopSignal {
    Interrupt,
    Terminate,
    Kill,
}

impl From<FfiStopSignal> for StopSignal {
    fn from(signal: FfiStopSignal) -> Self {
        match signal {
            FfiStopSignal::Interrupt => Self::Interrupt,
            FfiStopSignal::Terminate => Self::Terminate,
            FfiStopSignal::Kill => Self::Kill,
        }
    }
}

impl From<StopSignal> for FfiStopSignal {
    fn from(signal: StopSignal) -> Self {
        match signal {
            StopSignal::Interrupt => Self::Interrupt,
            StopSignal::Terminate => Self::Terminate,
            StopSignal::Kill => Self::Kill,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiGrepSpan {
    pub start: u32,
    pub end: u32,
}

impl From<GrepSpan> for FfiGrepSpan {
    fn from(s: GrepSpan) -> Self {
        Self {
            start: s.start,
            end: s.end,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiGrepQuery {
    pub pattern: String,
    pub regex: bool,
    pub case_insensitive: bool,
    pub smart_case: bool,
    pub word: bool,
    pub invert_match: bool,
    pub context_before: u8,
    pub context_after: u8,
    pub max_matches: u16,
}

impl From<FfiGrepQuery> for GrepQuery {
    fn from(q: FfiGrepQuery) -> Self {
        Self {
            pattern: q.pattern,
            regex: q.regex,
            case_insensitive: q.case_insensitive,
            smart_case: q.smart_case,
            word: q.word,
            invert_match: q.invert_match,
            context_before: q.context_before,
            context_after: q.context_after,
            max_matches: q.max_matches,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiGrepMatch {
    pub line: u64,
    pub text: String,
    pub is_match: bool,
    pub spans: Vec<FfiGrepSpan>,
}

impl From<GrepMatch> for FfiGrepMatch {
    fn from(m: GrepMatch) -> Self {
        Self {
            line: m.line,
            text: m.text,
            is_match: m.is_match,
            spans: m.spans.into_iter().map(FfiGrepSpan::from).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiProcSnapshot {
    pub proc_id_hex: String,
    pub instance_gen: u64,
    pub cols: u16,
    pub rows: u16,
    pub in_alt_screen: bool,
    pub visible_text: String,
    pub history_tail: Option<String>,
    pub last_resume_tool: Option<String>,
    pub last_resume_id: Option<String>,
    pub last_command_output: Option<String>,
    pub last_command_exit_code: Option<i32>,
    pub last_region_output: Option<String>,
}

impl From<ProcReadSnapshot> for FfiProcSnapshot {
    fn from(snap: ProcReadSnapshot) -> Self {
        Self {
            proc_id_hex: hex::encode(snap.target.proc_id.0),
            instance_gen: snap.target.instance_gen,
            cols: snap.cols,
            rows: snap.rows,
            in_alt_screen: snap.in_alt_screen,
            visible_text: snap.visible_text,
            history_tail: snap.history_tail,
            last_resume_tool: snap.last_resume_tool,
            last_resume_id: snap.last_resume_id,
            last_command_output: snap.last_command_output,
            last_command_exit_code: snap.last_command_exit_code,
            last_region_output: snap.last_region_output,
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
    pub alt_screen: bool,
    pub bracketed_paste: bool,
    pub sync_output: bool,
    pub sgr_mouse_1006: bool,
    pub termios_echo: bool,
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
            alt_screen: ckpt.modes.alt_screen,
            bracketed_paste: ckpt.modes.bracketed_paste,
            sync_output: ckpt.modes.sync_output,
            sgr_mouse_1006: ckpt.modes.sgr_mouse_1006,
            termios_echo: ckpt.modes.termios_echo,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiAskKind {
    Confirm,
    Text,
    Secret,
}

impl From<AskKind> for FfiAskKind {
    fn from(kind: AskKind) -> Self {
        match kind {
            AskKind::Confirm => Self::Confirm,
            AskKind::Text => Self::Text,
            AskKind::Secret => Self::Secret,
        }
    }
}

impl From<FfiAskKind> for AskKind {
    fn from(kind: FfiAskKind) -> Self {
        match kind {
            FfiAskKind::Confirm => Self::Confirm,
            FfiAskKind::Text => Self::Text,
            FfiAskKind::Secret => Self::Secret,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiAskStatus {
    Pending,
    Replied,
    Cancelled,
}

impl From<AskStatus> for FfiAskStatus {
    fn from(status: AskStatus) -> Self {
        match status {
            AskStatus::Pending => Self::Pending,
            AskStatus::Replied => Self::Replied,
            AskStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<FfiAskStatus> for AskStatus {
    fn from(status: FfiAskStatus) -> Self {
        match status {
            FfiAskStatus::Pending => Self::Pending,
            FfiAskStatus::Replied => Self::Replied,
            FfiAskStatus::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAskRecord {
    pub id_hex: String,
    pub session_id_hex: String,
    pub proc_id_hex: Option<String>,
    pub proc_gen: Option<u64>,
    pub kind: FfiAskKind,
    pub summary: String,
    pub choices: Vec<String>,
    pub digest_hex: String,
    pub allowed_approvers_hex: Vec<String>,
    pub status: FfiAskStatus,
    pub approver_hex: Option<String>,
    pub answer: Option<String>,
    pub created_ms: u64,
    pub replied_ms: Option<u64>,
}

impl From<AskRecord> for FfiAskRecord {
    fn from(r: AskRecord) -> Self {
        Self {
            id_hex: hex::encode(r.request.id.0),
            session_id_hex: hex::encode(r.request.session_id.0),
            proc_id_hex: r.request.proc.map(|p| hex::encode(p.proc_id.0)),
            proc_gen: r.request.proc.map(|p| p.instance_gen),
            kind: r.request.kind.into(),
            summary: r.request.summary,
            choices: r.request.choices,
            digest_hex: hex::encode(r.request.digest),
            allowed_approvers_hex: r
                .request
                .allowed_approvers
                .into_iter()
                .map(|a| hex::encode(a.0))
                .collect(),
            status: r.status.into(),
            approver_hex: r
                .resolution
                .as_ref()
                .map(|res| hex::encode(res.approver.0)),
            answer: r.resolution.as_ref().and_then(|res| res.answer.clone()),
            created_ms: r.request.created_ms,
            replied_ms: r.resolution.as_ref().map(|res| res.replied_ms),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiArtifactMeta {
    pub hash_hex: String,
    pub uri: String,
    pub session_id_hex: String,
    pub size_bytes: u64,
    pub mime: String,
    pub name: Option<String>,
    pub created_ms: u64,
}

impl From<ArtifactMeta> for FfiArtifactMeta {
    fn from(meta: ArtifactMeta) -> Self {
        let uri = meta.uri();
        Self {
            hash_hex: meta.hash_hex,
            uri,
            session_id_hex: hex::encode(meta.session_id.0),
            size_bytes: meta.size_bytes,
            mime: meta.mime,
            name: meta.name,
            created_ms: meta.created_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiArtifactBlob {
    pub meta: FfiArtifactMeta,
    pub bytes: Vec<u8>,
}

impl From<ArtifactBlob> for FfiArtifactBlob {
    fn from(blob: ArtifactBlob) -> Self {
        Self {
            meta: FfiArtifactMeta::from(blob.meta),
            bytes: blob.bytes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiDeliveryMode {
    Enqueue,
    Steer,
    Coalesce,
}

impl From<DeliveryMode> for FfiDeliveryMode {
    fn from(mode: DeliveryMode) -> Self {
        match mode {
            DeliveryMode::Enqueue => Self::Enqueue,
            DeliveryMode::Steer => Self::Steer,
            DeliveryMode::Coalesce => Self::Coalesce,
        }
    }
}

impl From<FfiDeliveryMode> for DeliveryMode {
    fn from(mode: FfiDeliveryMode) -> Self {
        match mode {
            FfiDeliveryMode::Enqueue => Self::Enqueue,
            FfiDeliveryMode::Steer => Self::Steer,
            FfiDeliveryMode::Coalesce => Self::Coalesce,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiQueueItemStatus {
    Queued,
    Delivered,
    Cancelled,
}

impl From<QueueItemStatus> for FfiQueueItemStatus {
    fn from(status: QueueItemStatus) -> Self {
        match status {
            QueueItemStatus::Queued => Self::Queued,
            QueueItemStatus::Delivered => Self::Delivered,
            QueueItemStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<FfiQueueItemStatus> for QueueItemStatus {
    fn from(status: FfiQueueItemStatus) -> Self {
        match status {
            FfiQueueItemStatus::Queued => Self::Queued,
            FfiQueueItemStatus::Delivered => Self::Delivered,
            FfiQueueItemStatus::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiQueueItem {
    pub id_hex: String,
    pub session_id_hex: String,
    pub target_proc_id_hex: Option<String>,
    pub target_proc_gen: Option<u64>,
    pub sender_hex: String,
    pub text: String,
    pub mode: FfiDeliveryMode,
    pub status: FfiQueueItemStatus,
    pub created_ms: u64,
    pub delivered_ms: Option<u64>,
}

impl From<QueueItem> for FfiQueueItem {
    fn from(item: QueueItem) -> Self {
        Self {
            id_hex: hex::encode(item.id.0),
            session_id_hex: hex::encode(item.session_id.0),
            target_proc_id_hex: item.target.map(|t| hex::encode(t.proc_id.0)),
            target_proc_gen: item.target.map(|t| t.instance_gen),
            sender_hex: hex::encode(item.sender.0),
            text: item.text,
            mode: item.mode.into(),
            status: item.status.into(),
            created_ms: item.created_ms,
            delivered_ms: item.delivered_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiKernelEvent {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub actor_hex: String,
    pub session_id_hex: Option<String>,
    pub kind: String,
    pub payload_json: String,
}

impl From<KernelEvent> for FfiKernelEvent {
    fn from(event: KernelEvent) -> Self {
        let kind = kernel_event_kind_str(&event.kind).to_string();
        let payload_json = serde_json::to_string(&event.kind).unwrap_or_else(|_| "{}".to_string());
        Self {
            seq: event.seq,
            timestamp_ms: event.timestamp_ms,
            actor_hex: hex::encode(event.actor.0),
            session_id_hex: event.session_id.map(|sid| hex::encode(sid.0)),
            kind,
            payload_json,
        }
    }
}

/// Strongly-typed `OSC 7900 t=badge` record (RFC-0001 §2.1 / RFC-0005 §2).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiBadgeItem {
    pub id: String,
    pub op: String,
    pub scope: String,
    pub tone: String,
    pub value: Option<String>,
    pub label: Option<String>,
}

/// Strongly-typed `OSC 7900 t=region` record (RFC-0001 §2.2 / RFC-0005 §2).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiRegionMark {
    pub id: String,
    pub op: String,
    pub kind: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
    pub reference: Option<String>,
    pub truncated: bool,
}

/// Single anti-spoofing action button inside `OSC 7900 t=prompt`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPromptAction {
    pub label: String,
    pub button_display: String,
    pub key_display_label: String,
    pub send_bytes: Vec<u8>,
    pub style: String,
    pub mode: String,
}

/// Strongly-typed `OSC 7900 t=prompt` record (RFC-0001 §2.3 / RFC-0005 §2).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPromptState {
    pub id: String,
    pub op: String,
    pub input: String,
    pub placeholder: Option<String>,
    pub submit_bytes: Vec<u8>,
    pub items: Vec<FfiPromptAction>,
}

/// Strongly-typed verified `OSC 7901` outbound message (RFC-0001 §3 / RFC-0005 §2).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiChatMessage {
    pub id: String,
    pub op: String,
    pub to: Option<String>,
    pub body: Option<String>,
    pub body_ref: Option<String>,
    pub refs: Vec<String>,
}

/// Strongly-typed OSC event delivered to native UI shells without JSON parsing on the hot path.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiOscEvent {
    Badge { item: FfiBadgeItem },
    Region { mark: FfiRegionMark },
    Prompt { state: FfiPromptState },
    ChatMessage { msg: FfiChatMessage },
    Status { state: String, label: Option<String> },
    ResumeAnchor { tool: Option<String>, resume_id: Option<String>, cwd: Option<String> },
    Cwd { path: String },
    Title { title: String },
    Notify { title: Option<String>, body: String },
    Other { kind: String, json: String },
}

impl From<&StreamEvent> for FfiOscEvent {
    fn from(event: &StreamEvent) -> Self {
        match event {
            StreamEvent::Osc7900(Osc7900Frame::Badge(b)) => Self::Badge {
                item: FfiBadgeItem {
                    id: b.id.clone(),
                    op: match b.op {
                        BadgeOp::Set => "set",
                        BadgeOp::Del => "del",
                        BadgeOp::Clear => "clear",
                    }
                    .to_string(),
                    scope: match b.scope {
                        BadgeScope::Cmd => "cmd",
                        BadgeScope::Shell => "shell",
                    }
                    .to_string(),
                    tone: match b.tone {
                        BadgeTone::Neutral => "neutral",
                        BadgeTone::Info => "info",
                        BadgeTone::Warn => "warn",
                        BadgeTone::Error => "error",
                    }
                    .to_string(),
                    value: b.value.clone(),
                    label: b.label.clone(),
                },
            },
            StreamEvent::Osc7900(Osc7900Frame::Region(r)) => Self::Region {
                mark: FfiRegionMark {
                    id: r.id.clone(),
                    op: match r.op {
                        RegionOp::Start => "start",
                        RegionOp::End => "end",
                    }
                    .to_string(),
                    kind: r.kind.as_ref().map(|k| k.as_str().to_string()),
                    title: r.title.clone(),
                    status: r.status.map(|s| {
                        match s {
                            RegionStatus::Ok => "ok",
                            RegionStatus::Err => "err",
                            RegionStatus::Cancel => "cancel",
                        }
                        .to_string()
                    }),
                    reference: r.reference.clone(),
                    truncated: r.truncated,
                },
            },
            StreamEvent::Osc7900(Osc7900Frame::Prompt(p)) => Self::Prompt {
                state: FfiPromptState {
                    id: p.id.clone(),
                    op: match p.op {
                        PromptOp::Set => "set",
                        PromptOp::Clear => "clear",
                    }
                    .to_string(),
                    input: match p.input {
                        PromptInput::None => "none",
                        PromptInput::Text => "text",
                        PromptInput::Number => "number",
                        PromptInput::Secret => "secret",
                    }
                    .to_string(),
                    placeholder: p.placeholder.clone(),
                    submit_bytes: p.submit.clone(),
                    items: p
                        .items
                        .iter()
                        .map(|item| FfiPromptAction {
                            label: item.label.clone(),
                            button_display: item.button_display(),
                            key_display_label: item.key_display_label(),
                            send_bytes: item.send.clone(),
                            style: match item.style {
                                PromptStyle::Default => "default",
                                PromptStyle::Primary => "primary",
                                PromptStyle::Danger => "danger",
                            }
                            .to_string(),
                            mode: match item.mode {
                                PromptMode::Send => "send",
                                PromptMode::Prefill => "prefill",
                            }
                            .to_string(),
                        })
                        .collect(),
                },
            },
            StreamEvent::Osc7901(m) => Self::ChatMessage {
                msg: FfiChatMessage {
                    id: m.id.clone(),
                    op: match m.op {
                        Osc7901Op::Upsert => "upsert",
                        Osc7901Op::Delete => "delete",
                    }
                    .to_string(),
                    to: m.to.clone(),
                    body: m.body.clone(),
                    body_ref: m.body_ref.clone(),
                    refs: m.refs.iter().map(|r| r.uri.clone()).collect(),
                },
            },
            StreamEvent::Osc7501(st) => Self::Status {
                state: match st.state {
                    Osc7501State::Idle => "idle",
                    Osc7501State::Working => "working",
                    Osc7501State::Blocked => "blocked",
                    Osc7501State::Done => "done",
                    Osc7501State::Error => "error",
                    Osc7501State::Clear => "clear",
                }
                .to_string(),
                label: st.msg.clone(),
            },
            StreamEvent::Osc7577(anchor) => Self::ResumeAnchor {
                tool: anchor
                    .fields
                    .get("tool")
                    .or(anchor.cmd.as_ref())
                    .cloned(),
                resume_id: anchor
                    .id
                    .as_ref()
                    .or_else(|| anchor.fields.get("resume_id"))
                    .cloned(),
                cwd: anchor.cwd.clone(),
            },
            StreamEvent::Cwd(cwd) => Self::Cwd {
                path: cwd.path.clone(),
            },
            StreamEvent::Title(title) => Self::Title {
                title: title.clone(),
            },
            StreamEvent::Notify(n) => Self::Notify {
                title: n.title.clone(),
                body: n.body.clone(),
            },
            other => Self::Other {
                kind: osc_event_kind(other).to_string(),
                json: serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
            },
        }
    }
}

/// Decoded `octoii://pair` QR invitation with human-verifiable node fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPairInvite {
    pub node_id_hex: String,
    pub fingerprint: String,
    pub node_name: String,
    pub addrs: Vec<String>,
    pub relay_url: Option<String>,
    pub expires_ms: u64,
    pub nonce_hex: String,
}

impl From<PairInvite> for FfiPairInvite {
    fn from(inv: PairInvite) -> Self {
        let fingerprint = inv.fingerprint();
        Self {
            node_id_hex: hex::encode(inv.node_id.0),
            fingerprint,
            node_name: inv.node_name,
            addrs: inv.addrs,
            relay_url: inv.relay_url,
            expires_ms: inv.expires_ms,
            nonce_hex: hex::encode(&inv.nonce),
        }
    }
}

/// Decoded `octoii://join` link with anti-phishing summary and ready-to-pass `grant_chain_json`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiJoinInvite {
    pub node_id_hex: String,
    pub fingerprint: String,
    pub node_name: String,
    pub addrs: Vec<String>,
    pub relay_url: Option<String>,
    pub grant_chain_json: String,
    pub granted_caps_bits: u8,
    pub is_wildcard_sessions: bool,
    pub session_count: u32,
    pub expires_ms: Option<u64>,
}

impl TryFrom<JoinInvite> for FfiJoinInvite {
    type Error = FfiError;

    fn try_from(inv: JoinInvite) -> Result<Self, Self::Error> {
        let summary = inv.summary().map_err(|e| FfiError::InvalidArgument(e.message))?;
        let grant_chain_json = serde_json::to_string(&inv.grant_chain)
            .map_err(|e| FfiError::Transport(format!("failed to encode grant chain JSON: {e}")))?;
        Ok(Self {
            node_id_hex: hex::encode(summary.node_id.0),
            fingerprint: summary.node_fingerprint,
            node_name: summary.node_name,
            addrs: inv.addrs,
            relay_url: inv.relay_url,
            grant_chain_json,
            granted_caps_bits: summary.granted_caps.0,
            is_wildcard_sessions: summary.is_wildcard_sessions,
            session_count: summary.session_count as u32,
            expires_ms: summary.expires_ms,
        })
    }
}

/// Summary returned by [`crate::OctoiiOutboxFfi::flush`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiOutboxFlushReport {
    pub delivered: u32,
    pub dropped_permanent: u32,
    pub remaining: u32,
}

impl From<OutboxFlushReport> for FfiOutboxFlushReport {
    fn from(r: OutboxFlushReport) -> Self {
        Self {
            delivered: r.delivered as u32,
            dropped_permanent: r.dropped_permanent as u32,
            remaining: r.remaining as u32,
        }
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
    parse_hex_bytes::<16>(raw, "session_id_hex").map(SessionId)
}

pub(crate) fn parse_proc_id_hex(raw: &str) -> Result<ProcId, FfiError> {
    parse_hex_bytes::<16>(raw, "proc_id_hex").map(ProcId)
}

pub(crate) fn parse_ask_id_hex(raw: &str) -> Result<AskId, FfiError> {
    parse_hex_bytes::<16>(raw, "ask_id_hex").map(AskId)
}

pub fn parse_queue_item_id_hex(raw: &str) -> Result<QueueItemId, FfiError> {
    parse_hex_bytes::<16>(raw, "item_id_hex").map(QueueItemId)
}

pub(crate) fn parse_digest_hex(raw: &str) -> Result<[u8; 32], FfiError> {
    parse_hex_bytes::<32>(raw, "digest_hex")
}

pub(crate) fn parse_actor_id_hex(raw: &str) -> Result<ActorId, FfiError> {
    parse_hex_bytes::<32>(raw, "actor_id_hex").map(ActorId)
}

fn parse_hex_bytes<const N: usize>(raw: &str, field: &str) -> Result<[u8; N], FfiError> {
    let expected_chars = N * 2;
    if raw.len() != expected_chars {
        return Err(FfiError::InvalidArgument(format!(
            "{field} must be {expected_chars} hex characters, got {}",
            raw.len()
        )));
    }
    let mut out = [0u8; N];
    hex::decode_to_slice(raw, &mut out)
        .map_err(|e| FfiError::InvalidArgument(format!("invalid {field}: {e}")))?;
    Ok(out)
}

fn kernel_event_kind_str(kind: &KernelEventKind) -> &'static str {
    match kind {
        KernelEventKind::SessionUpdated { .. } => "session_updated",
        KernelEventKind::ProcStarted { .. } => "proc_started",
        KernelEventKind::ProcActivity { .. } => "proc_activity",
        KernelEventKind::ProcResumeUpdated { .. } => "proc_resume_updated",
        KernelEventKind::ProcExited { .. } => "proc_exited",
        KernelEventKind::QueueEnqueued { .. } => "queue_enqueued",
        KernelEventKind::QueueDelivered { .. } => "queue_delivered",
        KernelEventKind::AskOpened { .. } => "ask_opened",
        KernelEventKind::AskReplied { .. } => "ask_replied",
        KernelEventKind::ArtifactStored { .. } => "artifact_stored",
        KernelEventKind::NodePressure { .. } => "node_pressure",
        KernelEventKind::Osc7901Message { .. } => "osc7901_message",
    }
}

fn pressure_to_str(level: PressureLevel) -> &'static str {
    match level {
        PressureLevel::Normal => "normal",
        PressureLevel::Elevated => "elevated",
        PressureLevel::Critical => "critical",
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
