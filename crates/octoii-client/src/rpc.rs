//! Authenticated local control and window transport for the resident daemon.
use std::{
    fmt, io,
    path::{Path, PathBuf},
    time::Duration,
};

pub use octoii_core::SessionId;
use octoii_core::llm::ReasoningEffort;
use octoii_core::{
    AccessMode, BlockKind, BlockRef, DispatchId, EntryDelta, GateError, ProcEntry, ProcId,
    ProcInstance, ProcRef, ProcToken, SendReceipt, Syscall, SyscallReply, TerminalActivityFrame,
    TerminalAttachment, TerminalFrame, TerminalKey, ViewerId, ViewerRole, WorkMode,
};
use octoii_storage::{Cursor, StoreError};
use serde::{Deserialize, Serialize};
use tokio::{net::UnixStream, time::timeout};
use zeroize::ZeroizeOnDrop;

use crate::ipc::{read_frame, write_frame};
use octoii_core::ProcRecord;
use octoii_core::SessionRecord;
use std::sync::Arc;

pub const SOCKET_NAME: &str = "octoii.sock";
pub const PROTOCOL: &str = "octoii/v1";
// This byte occupies the old credential tag position. A peer using the
// previous layout rejects it before interpreting any operation.
const FRAME_REVISION: u8 = 10;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
pub enum RpcCredential {
    Host([u8; 32]),
    Proc(#[serde(with = "proc_bearer")] ProcToken),
    Window([u8; 32]),
}

mod proc_bearer {
    use octoii_core::ProcToken;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        token: &ProcToken,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        token.with_secret(|bytes| bytes.serialize(serializer))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ProcToken, D::Error> {
        <[u8; 32]>::deserialize(deserializer).map(ProcToken::from_bytes)
    }
}

impl fmt::Debug for RpcCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(_) => f.write_str("Host([REDACTED])"),
            Self::Proc(_) => f.write_str("Proc([REDACTED])"),
            Self::Window(_) => f.write_str("Window([REDACTED])"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PaneRef {
    pub block: BlockRef,
    pub kind: BlockKind,
    pub owner: ProcInstance,
    pub source_cursor: Cursor,
    pub recorded: Option<RecordedFile>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MountedBlock {
    pub pane: PaneRef,
    pub title: String,
    /// Static authorized content. A Scene carries a validated `octara.scene/1` packet.
    /// Terminal and Agent Blocks use their own feeds.
    pub text: Option<String>,
    pub browser: Option<Box<crate::browser::BrowserPane>>,
    pub browser_evidence: Option<Box<octoii_core::entry::BrowserEvidence>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecordedFile {
    pub proc: ProcId,
    pub seq: u64,
    pub path: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BlockTarget {
    Terminal(ProcRef),
    Agent(ProcRef),
    Diff(RecordedFile),
    File(RecordedFile),
    Artifact(String),
    Scene(String),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum BlockPlacement {
    #[default]
    Replace,
    Right,
    Down,
    Peek,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CiteRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AnchoredDraft {
    pub pane: PaneRef,
    pub message_seq: Option<u64>,
    pub range: CiteRange,
    pub excerpt: String,
    pub comment: String,
}

impl AnchoredDraft {
    pub fn cite(block: &MountedBlock, range: CiteRange) -> Option<Self> {
        if !matches!(
            block.pane.kind,
            BlockKind::Artifact(_) | BlockKind::Diff(_) | BlockKind::File(_)
        ) {
            return None;
        }
        Self::from_source(&block.pane, None, block.text.as_deref()?, range)
    }

    pub fn cite_message(
        pane: &PaneRef,
        seq: u64,
        markdown: &str,
        range: CiteRange,
    ) -> Option<Self> {
        if pane.kind != BlockKind::Agent(pane.owner.proc_id)
            || pane.block != BlockRef::agent(pane.block.session_id, pane.owner.proc_id)
            || pane.recorded.is_some()
        {
            return None;
        }
        Self::from_source(pane, Some(seq), markdown, range)
    }

    fn from_source(
        pane: &PaneRef,
        message_seq: Option<u64>,
        source: &str,
        range: CiteRange,
    ) -> Option<Self> {
        let excerpt = source.get(range.start as usize..range.end as usize)?;
        if excerpt.is_empty() {
            return None;
        }
        Some(Self {
            pane: pane.clone(),
            message_seq,
            range,
            excerpt: excerpt.into(),
            comment: String::new(),
        })
    }

    pub fn owner(&self) -> ProcInstance {
        self.pane.owner
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum WindowAction {
    List,
    Status,
    Open {
        session: SessionId,
        target: BlockTarget,
        place: BlockPlacement,
        focus: Option<bool>,
    },
    Focus {
        block: BlockRef,
    },
    ToggleFocus,
    FocusFollow {
        enabled: bool,
    },
    Shot {
        path: Option<PathBuf>,
        include_terminal: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowMode {
    Standard,
    Focus,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowStatus {
    pub mode: WindowMode,
    pub follow: bool,
    pub pane: Option<PaneRef>,
    pub panes: Vec<PaneRef>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WindowSnapshot {
    pub session_cursors: std::collections::BTreeMap<SessionId, Cursor>,
    pub sessions: Vec<SessionRecord>,
    pub processes: Vec<ProcRecord>,
    pub pending: std::collections::BTreeMap<SessionId, Vec<crate::projection::PendingState>>,
    /// Sessions for which entry tails were requested.
    pub agent_sessions: std::collections::BTreeSet<SessionId>,
    pub proc_entries: std::collections::BTreeMap<ProcInstance, Arc<crate::projection::ProcEntries>>,
    /// A cancellable dispatch on the authenticated live entry feed.
    pub active_turn: Option<(ProcInstance, DispatchId)>,
    pub unavailable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Screenshot {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalHistory {
    pub lines: Vec<String>,
    pub next_before: Option<u64>,
    pub truncated: bool,
}

/// The ownership granted to this controller socket for one exact terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalControl {
    pub block: BlockRef,
    pub target: ProcInstance,
    pub viewer: ViewerId,
    pub attachment_gen: u64,
    pub owner_epoch: u64,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalInput {
    pub control: TerminalControl,
    pub keys: Vec<TerminalKey>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelSelection {
    pub reference: String,
    pub effort: Option<ReasoningEffort>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub reference: String,
    pub label: String,
    pub efforts: Vec<ReasoningEffort>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub selected: ModelSelection,
    pub choices: Vec<ModelChoice>,
    pub context_percent: Option<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum WindowResult {
    Panes(Vec<PaneRef>),
    Status(Box<WindowStatus>),
    Shot(Screenshot),
    Opened(BlockRef),
    History(TerminalHistory),
    Ack,
    TerminalControl(TerminalControl),
    Model(Option<Box<ModelInfo>>),
    BrowserDraft(Box<AnchoredDraft>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
pub enum WindowError {
    #[error("display command authorization failed")]
    Unauthorized,
    #[error("no authorized desktop is connected to this profile")]
    WindowUnavailable,
    #[error("this profile already has an active display connection")]
    WindowOccupied,
    #[error("the block is unavailable in the selected session")]
    UnknownBlock,
    #[error("the selected pane has changed")]
    PaneChanged,
    #[error("this frame is unavailable for controlled capture")]
    CaptureUnavailable,
    #[error("the output path is not authorized")]
    UnauthorizedPath,
    #[error("the original process instance cannot accept the draft")]
    DraftTargetUnavailable,
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("display operation failed: {message}")]
    Host { message: String },
    #[error("this terminal already has an input controller")]
    TerminalOccupied,
    #[error("terminal control has ended")]
    TerminalControlLost,
}

#[derive(ZeroizeOnDrop)]
pub struct WindowCredential([u8; 32]);

impl WindowCredential {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for WindowCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WindowCredential([REDACTED])")
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowRequest {
    pub id: u64,
    pub command: WindowCommand,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum WindowCommand {
    Status,
    Open {
        block: MountedBlock,
        place: BlockPlacement,
        focus: bool,
        scope: Option<SessionId>,
    },
    Focus {
        pane: PaneRef,
    },
    ToggleFocus {
        focus: bool,
        scope: Option<SessionId>,
    },
    FocusFollow {
        enabled: bool,
        focus: bool,
        scope: Option<SessionId>,
    },
    FollowBlock(MountedBlock),
    Capture {
        panes: Vec<PaneRef>,
    },
    Browser {
        pane: PaneRef,
        command: Box<crate::browser::BrowserCommand>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowResponse {
    pub id: u64,
    pub result: Result<WindowReply, WindowError>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum WindowReply {
    Status(Box<WindowStatus>),
    Capture {
        panes: Vec<PaneRef>,
        width: u32,
        height: u32,
        png: Vec<u8>,
    },
    Ack,
    Browser(crate::browser::BrowserCommandResult),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum EntryFrame {
    Live(EntryDelta),
    Committed {
        seq: u64,
        item: ProcEntry,
    },
    /// Discard provisional items and reopen after the last committed sequence.
    ResyncRequired,
    /// The verified store could not supply the next part of the committed log.
    ColdGap,
    /// The Proc is terminal and its committed log has been drained.
    Ended,
    /// The exact cancellable dispatch on a window entry feed.
    ActiveTurn(Option<DispatchId>),
}

#[derive(Debug, Serialize, Deserialize, thiserror::Error)]
pub enum RpcError {
    #[error(transparent)]
    Window(#[from] WindowError),
    #[error("Agent-OS authentication failed")]
    Unauthorized,
    #[error("Agent-OS protocol version is unsupported")]
    UnsupportedProtocol,
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{message}")]
    Host { message: String },
}

#[derive(Debug, thiserror::Error)]
pub enum RpcClientError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Remote(Box<RpcError>),
    #[error("unexpected response from the Agent-OS daemon")]
    InvalidReply,
    #[error("timed out opening the Agent-OS daemon connection")]
    Timeout,
}

#[derive(Serialize, Deserialize)]
pub struct RpcRequest {
    pub protocol: String,
    revision: u8,
    pub credential: RpcCredential,
    pub call: RpcCall,
}

impl RpcRequest {
    pub fn new(credential: RpcCredential, call: RpcCall) -> Self {
        Self {
            protocol: PROTOCOL.into(),
            revision: FRAME_REVISION,
            credential,
            call,
        }
    }

    pub fn is_current(&self) -> bool {
        self.protocol == PROTOCOL && self.revision == FRAME_REVISION
    }
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalTarget {
    Proc { target: ProcRef, role: ViewerRole },
    Pane(PaneRef),
}

/// Bytes from a confirmed native file selection. The source path stays with the picker.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ComposerAttachment {
    name: String,
    bytes: Vec<u8>,
}

impl ComposerAttachment {
    pub const MAX_COUNT: usize = 8;
    pub const MAX_TOTAL_BYTES: usize = octoii_core::ArtifactPointer::MAX_BYTES;

    pub fn new(name: String, bytes: Vec<u8>) -> Result<Self, &'static str> {
        let attachment = Self { name, bytes };
        Self::validate(std::slice::from_ref(&attachment))?;
        Ok(attachment)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn media_type(&self) -> Option<&'static str> {
        let bytes = self.bytes();
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some("image/png")
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            Some("image/jpeg")
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some("image/gif")
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some("image/webp")
        } else if bytes.starts_with(b"%PDF-") {
            Some("application/pdf")
        } else if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
            Some("text/plain")
        } else {
            None
        }
    }

    pub fn validate(attachments: &[Self]) -> Result<(), &'static str> {
        if attachments.len() > Self::MAX_COUNT {
            return Err("Choose at most eight attachments.");
        }
        let mut size = 0usize;
        for attachment in attachments {
            let name = attachment.name();
            if name.trim().is_empty()
                || name.len() > 255
                || matches!(name, "." | "..")
                || name.contains(['/', '\\'])
                || name.chars().any(char::is_control)
            {
                return Err("An attachment has an invalid name.");
            }
            size = size.saturating_add(attachment.bytes().len());
            if attachment.bytes().is_empty() || size > Self::MAX_TOTAL_BYTES {
                return Err("Attachments must be nonempty and fit within 8 MiB in total.");
            }
            if attachment.media_type().is_none() {
                return Err("Choose a text file, PDF, PNG, JPEG, GIF, or WebP image.");
            }
        }
        Ok(())
    }

    pub fn into_parts(self) -> (String, Vec<u8>) {
        (self.name, self.bytes)
    }
}

impl fmt::Debug for ComposerAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ComposerAttachment([REDACTED])")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SessionHealthView {
    Healthy {
        lease_gen: u64,
    },
    Degraded {
        since_ms: u64,
        attempts: u32,
        next_retry_ms: u64,
    },
    FenceLost {
        observed_at_ms: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionHealthChanged {
    pub session: SessionId,
    pub health: SessionHealthView,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
pub enum RpcCall {
    Syscall(Syscall),
    WindowAction(WindowAction),
    WindowIssueTicket,
    WindowAttach {
        ticket: [u8; 32],
    },
    WindowOpenBlock {
        session: SessionId,
        target: BlockTarget,
        place: BlockPlacement,
    },
    WindowSendDraft {
        draft: AnchoredDraft,
    },
    WindowBrowserCite {
        pane: PaneRef,
        target: ProcInstance,
        citation: Box<crate::browser::BrowserCitation>,
    },
    WindowControlTerminal {
        pane: PaneRef,
    },
    WindowTerminalInput(TerminalInput),
    WindowTerminalHistory {
        pane: PaneRef,
        before_line: u64,
        limit: u16,
    },
    ObserveTerminal {
        target: TerminalTarget,
    },
    ObserveEntries {
        target: ProcInstance,
        after: Option<u64>,
    },
    WindowSend {
        target: ProcInstance,
        text: String,
    },
    WindowConfigure {
        target: ProcInstance,
        work_mode: WorkMode,
        access_mode: AccessMode,
    },
    WindowInspectModel {
        target: ProcInstance,
    },
    WindowSelectModel {
        target: ProcInstance,
        selection: ModelSelection,
    },
    WindowObserveTerminalActivity,
    WindowCancelTurn {
        target: ProcInstance,
        dispatch: DispatchId,
    },
    WindowObserveEntries {
        target: ProcInstance,
        after: Option<u64>,
    },
    WindowSendAttachments {
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    },
    ObserveSessionHealth {
        session: SessionId,
    },
    RecoverSessionWriter {
        session: SessionId,
    },
}

#[derive(Serialize, Deserialize)]
pub enum RpcReply {
    Syscall(Box<SyscallReply>),
    Window(WindowResult),
    WindowTicket([u8; 32]),
    SessionHealth(SessionHealthChanged),
}

#[derive(Serialize, Deserialize)]
pub enum RpcFrame {
    Reply(Box<Result<RpcReply, RpcError>>),
    WindowAttached { draft_token: [u8; 32] },
    WindowRequest(Box<WindowRequest>),
    WindowResponse(Box<WindowResponse>),
    Terminal(TerminalFrame),
    Entry(EntryFrame),
    TerminalActivity(Box<TerminalActivityFrame>),
    SessionHealthChanged(SessionHealthChanged),
}

impl RpcFrame {
    pub fn reply(result: Result<RpcReply, RpcError>) -> Self {
        Self::Reply(Box::new(result))
    }

    pub fn syscall(result: Result<SyscallReply, RpcError>) -> Self {
        Self::reply(result.map(|reply| RpcReply::Syscall(Box::new(reply))))
    }

    pub fn window(result: Result<WindowResult, WindowError>) -> Self {
        Self::reply(result.map(RpcReply::Window).map_err(RpcError::Window))
    }

    fn into_reply(self) -> Result<RpcReply, RpcClientError> {
        match self {
            Self::Reply(reply) => (*reply).map_err(|error| RpcClientError::Remote(Box::new(error))),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    fn into_syscall_result(self) -> Result<SyscallReply, RpcClientError> {
        match self.into_reply()? {
            RpcReply::Syscall(reply) => Ok(*reply),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    fn into_window_result(self) -> Result<WindowResult, RpcClientError> {
        match self.into_reply()? {
            RpcReply::Window(reply) => Ok(reply),
            _ => Err(RpcClientError::InvalidReply),
        }
    }
}

#[derive(Clone)]
pub struct OctoiiClient {
    socket: PathBuf,
    credential: RpcCredential,
}

impl OctoiiClient {
    pub fn new(socket: PathBuf, credential: RpcCredential) -> Self {
        Self { socket, credential }
    }

    pub fn window(directory: &Path, credential: &WindowCredential) -> Self {
        Self::new(
            directory.join(SOCKET_NAME),
            RpcCredential::Window(*credential.bytes()),
        )
    }

    async fn connect(&self, call: RpcCall) -> Result<UnixStream, RpcClientError> {
        timeout(CONNECT_TIMEOUT, async {
            let mut stream = UnixStream::connect(&self.socket).await?;
            write_frame(&mut stream, &RpcRequest::new(self.credential.clone(), call)).await?;
            Ok(stream)
        })
        .await
        .map_err(|_| RpcClientError::Timeout)?
    }

    pub async fn call_syscall(&self, syscall: Syscall) -> Result<SyscallReply, RpcClientError> {
        // Operations such as Wait define their own duration after admission.
        let mut stream = self.connect(RpcCall::Syscall(syscall)).await?;
        read_frame::<RpcFrame>(&mut stream)
            .await?
            .into_syscall_result()
    }

    async fn exchange(&self, call: RpcCall) -> Result<(RpcFrame, UnixStream), RpcClientError> {
        timeout(REQUEST_TIMEOUT, async {
            let mut stream = self.connect(call).await?;
            let frame = read_frame(&mut stream).await?;
            Ok((frame, stream))
        })
        .await
        .map_err(|_| RpcClientError::Timeout)?
    }

    pub async fn window_action(
        &self,
        action: WindowAction,
    ) -> Result<WindowResult, RpcClientError> {
        self.exchange(RpcCall::WindowAction(action))
            .await?
            .0
            .into_window_result()
    }

    pub async fn issue_window_ticket(&self) -> Result<WindowCredential, RpcClientError> {
        let (frame, _) = self.exchange(RpcCall::WindowIssueTicket).await?;
        match frame.into_reply()? {
            RpcReply::WindowTicket(ticket) => Ok(WindowCredential::new(ticket)),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_send(
        &self,
        target: ProcInstance,
        text: String,
    ) -> Result<SendReceipt, RpcClientError> {
        let (frame, _) = self.exchange(RpcCall::WindowSend { target, text }).await?;
        match frame.into_syscall_result()? {
            SyscallReply::Sent(receipt) => Ok(receipt),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_cancel_turn(
        &self,
        target: ProcInstance,
        dispatch: DispatchId,
    ) -> Result<(), RpcClientError> {
        let (frame, _) = self
            .exchange(RpcCall::WindowCancelTurn { target, dispatch })
            .await?;
        match frame.into_syscall_result()? {
            SyscallReply::Ack => Ok(()),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_send_with_attachments(
        &self,
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> Result<SendReceipt, RpcClientError> {
        if attachments.is_empty() {
            return self.window_send(target, text).await;
        }
        let (frame, _) = self
            .exchange(RpcCall::WindowSendAttachments {
                target,
                text,
                attachments,
            })
            .await?;
        match frame.into_syscall_result()? {
            SyscallReply::Sent(receipt) => Ok(receipt),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_configure(
        &self,
        target: ProcInstance,
        work_mode: WorkMode,
        access_mode: AccessMode,
    ) -> Result<(), RpcClientError> {
        let (frame, _) = self
            .exchange(RpcCall::WindowConfigure {
                target,
                work_mode,
                access_mode,
            })
            .await?;
        match frame.into_syscall_result()? {
            SyscallReply::Ack => Ok(()),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> Result<Option<ModelInfo>, RpcClientError> {
        let call = match selection {
            Some(selection) => RpcCall::WindowSelectModel { target, selection },
            None => RpcCall::WindowInspectModel { target },
        };
        match self.exchange(call).await?.0.into_window_result()? {
            WindowResult::Model(model) => Ok(model.map(|model| *model)),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn attach_window(&self) -> Result<(WindowChannel, WindowCredential), RpcClientError> {
        let RpcCredential::Window(ticket) = self.credential else {
            return Err(RpcClientError::Remote(Box::new(RpcError::Unauthorized)));
        };
        let (frame, stream) = self.exchange(RpcCall::WindowAttach { ticket }).await?;
        match frame {
            RpcFrame::WindowAttached { draft_token } => {
                Ok((WindowChannel { stream }, WindowCredential::new(draft_token)))
            }
            other => Err(other
                .into_reply()
                .err()
                .unwrap_or(RpcClientError::InvalidReply)),
        }
    }

    pub async fn send_draft(&self, draft: AnchoredDraft) -> Result<(), RpcClientError> {
        match self
            .exchange(RpcCall::WindowSendDraft { draft })
            .await?
            .0
            .into_window_result()?
        {
            WindowResult::Ack => Ok(()),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn cite_browser(
        &self,
        pane: PaneRef,
        target: ProcInstance,
        citation: crate::browser::BrowserCitation,
    ) -> Result<AnchoredDraft, RpcClientError> {
        match self
            .exchange(RpcCall::WindowBrowserCite {
                pane,
                target,
                citation: Box::new(citation),
            })
            .await?
            .0
            .into_window_result()?
        {
            WindowResult::BrowserDraft(draft) => Ok(*draft),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn open_block(
        &self,
        session: SessionId,
        target: BlockTarget,
        place: BlockPlacement,
    ) -> Result<BlockRef, RpcClientError> {
        match self
            .exchange(RpcCall::WindowOpenBlock {
                session,
                target,
                place,
            })
            .await?
            .0
            .into_window_result()?
        {
            WindowResult::Opened(block) => Ok(block),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn terminal_history(
        &self,
        pane: PaneRef,
        before_line: u64,
        limit: u16,
    ) -> Result<TerminalHistory, RpcClientError> {
        match self
            .exchange(RpcCall::WindowTerminalHistory {
                pane,
                before_line,
                limit,
            })
            .await?
            .0
            .into_window_result()?
        {
            WindowResult::History(history) => Ok(history),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn observe_terminal(
        &self,
        target: TerminalTarget,
    ) -> Result<TerminalFeed, RpcClientError> {
        let owner = match &target {
            TerminalTarget::Pane(pane) => Some(pane.owner),
            TerminalTarget::Proc { .. } => None,
        };
        let (frame, stream) = self.exchange(RpcCall::ObserveTerminal { target }).await?;
        match frame.into_syscall_result()? {
            SyscallReply::Attached(attachment)
                if owner.is_none_or(|owner| {
                    attachment.target == owner && attachment.owner_epoch.is_none()
                }) =>
            {
                Ok(TerminalFeed { stream, attachment })
            }
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    /// Subscribes the authenticated window to terminal hints and notifications.
    /// The subscription neither opens a PTY viewer nor grants control.
    pub async fn observe_terminal_activity(&self) -> Result<TerminalActivityFeed, RpcClientError> {
        let (frame, stream) = self
            .exchange(RpcCall::WindowObserveTerminalActivity)
            .await?;
        match frame.into_syscall_result()? {
            SyscallReply::Ack => Ok(TerminalActivityFeed { stream }),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    /// Observe the current write health and subsequent changes for one Session.
    pub async fn observe_session_health(
        &self,
        session: SessionId,
    ) -> Result<SessionHealthFeed, RpcClientError> {
        let (frame, stream) = self
            .exchange(RpcCall::ObserveSessionHealth { session })
            .await?;
        match frame.into_syscall_result()? {
            SyscallReply::Ack => Ok(SessionHealthFeed { stream, session }),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    /// Request a normal lease acquisition as an authenticated human operator.
    pub async fn recover_session_writer(
        &self,
        session: SessionId,
    ) -> Result<SessionHealthView, RpcClientError> {
        let (frame, _) = self
            .exchange(RpcCall::RecoverSessionWriter { session })
            .await?;
        match frame.into_reply()? {
            RpcReply::SessionHealth(changed) if changed.session == session => Ok(changed.health),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn observe_entries(
        &self,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<EntryFeed, RpcClientError> {
        self.entry_feed(RpcCall::ObserveEntries { target, after })
            .await
    }

    pub async fn observe_window_entries(
        &self,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<EntryFeed, RpcClientError> {
        self.entry_feed(RpcCall::WindowObserveEntries { target, after })
            .await
    }

    async fn entry_feed(&self, call: RpcCall) -> Result<EntryFeed, RpcClientError> {
        let (frame, stream) = self.exchange(call).await?;
        match frame.into_syscall_result()? {
            SyscallReply::Ack => Ok(EntryFeed { stream }),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn control_terminal(
        &self,
        pane: PaneRef,
    ) -> Result<TerminalController, RpcClientError> {
        let expected = (pane.block, pane.owner);
        let (frame, stream) = self
            .exchange(RpcCall::WindowControlTerminal { pane })
            .await?;
        match frame.into_window_result()? {
            WindowResult::TerminalControl(control)
                if (control.block, control.target) == expected =>
            {
                Ok(TerminalController {
                    stream,
                    control,
                    credential: self.credential.clone(),
                })
            }
            _ => Err(RpcClientError::InvalidReply),
        }
    }
}

/// Dropping this connection detaches the viewer. It never owns the process.
pub struct TerminalFeed {
    stream: UnixStream,
    pub attachment: TerminalAttachment,
}

impl TerminalFeed {
    pub async fn next_frame(&mut self) -> Result<Option<TerminalFrame>, RpcClientError> {
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::Terminal(frame) => Some(frame),
            _ => None,
        })
        .await
    }
}

pub struct TerminalActivityFeed {
    stream: UnixStream,
}

impl TerminalActivityFeed {
    pub async fn next_frame(&mut self) -> Result<Option<TerminalActivityFrame>, RpcClientError> {
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::TerminalActivity(frame) => Some(*frame),
            _ => None,
        })
        .await
    }
}

pub struct SessionHealthFeed {
    stream: UnixStream,
    session: SessionId,
}

impl SessionHealthFeed {
    pub async fn next_frame(&mut self) -> Result<Option<SessionHealthChanged>, RpcClientError> {
        let session = self.session;
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::SessionHealthChanged(changed) if changed.session == session => Some(changed),
            _ => None,
        })
        .await
    }
}

pub struct EntryFeed {
    stream: UnixStream,
}

impl EntryFeed {
    pub async fn next_frame(&mut self) -> Result<Option<EntryFrame>, RpcClientError> {
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::Entry(frame) => Some(frame),
            _ => None,
        })
        .await
    }
}

async fn read_feed<T>(
    stream: &mut UnixStream,
    extract: impl FnOnce(RpcFrame) -> Option<T>,
) -> Result<Option<T>, RpcClientError> {
    match read_frame(stream).await {
        Ok(RpcFrame::Reply(reply)) => {
            RpcFrame::Reply(reply).into_reply()?;
            Err(RpcClientError::InvalidReply)
        }
        Ok(frame) => extract(frame).map(Some).ok_or(RpcClientError::InvalidReply),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub struct TerminalController {
    stream: UnixStream,
    control: TerminalControl,
    credential: RpcCredential,
}

impl TerminalController {
    /// Cancelled input exchanges must close the controller with the socket.
    pub async fn send_keys(&mut self, keys: Vec<TerminalKey>) -> Result<(), RpcClientError> {
        timeout(REQUEST_TIMEOUT, async {
            write_frame(
                &mut self.stream,
                &RpcRequest::new(
                    self.credential.clone(),
                    RpcCall::WindowTerminalInput(TerminalInput {
                        control: self.control,
                        keys,
                    }),
                ),
            )
            .await?;
            match read_frame::<RpcFrame>(&mut self.stream)
                .await?
                .into_window_result()?
            {
                WindowResult::Ack => Ok(()),
                _ => Err(RpcClientError::InvalidReply),
            }
        })
        .await
        .map_err(|_| RpcClientError::Timeout)?
    }

    pub async fn closed(&mut self) -> Result<(), RpcClientError> {
        use tokio::io::AsyncReadExt;
        match self.stream.read(&mut [0]).await? {
            0 => Ok(()),
            _ => Err(RpcClientError::InvalidReply),
        }
    }
}

pub struct WindowChannel {
    stream: UnixStream,
}

impl WindowChannel {
    pub async fn next_request(&mut self) -> Result<WindowRequest, RpcClientError> {
        match read_frame(&mut self.stream).await? {
            RpcFrame::WindowRequest(message) => Ok(*message),
            frame => Err(frame
                .into_reply()
                .err()
                .unwrap_or(RpcClientError::InvalidReply)),
        }
    }

    pub async fn respond(&mut self, response: WindowResponse) -> Result<(), RpcClientError> {
        Ok(write_frame(
            &mut self.stream,
            &RpcFrame::WindowResponse(Box::new(response)),
        )
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_credentials_guarantee_zeroizing_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<RpcCredential>();
        assert_zeroize_on_drop::<WindowCredential>();
    }

    #[test]
    fn incompatible_request_layouts_cannot_select_an_operation() {
        let credential = RpcCredential::Host([0; 32]);
        let call = RpcCall::Syscall(Syscall::List { session: None });
        let old = postcard::to_allocvec(&(PROTOCOL, &credential, &call)).unwrap();
        if let Ok(request) = postcard::from_bytes::<RpcRequest>(&old) {
            assert!(!request.is_current());
        }
        let request = RpcRequest::new(credential, call);
        let current = postcard::to_allocvec(&request).unwrap();
        assert!(postcard::from_bytes::<(&str, RpcCredential, RpcCall)>(&current).is_err());
        let decoded: RpcRequest = postcard::from_bytes(&current).unwrap();
        assert!(decoded.is_current());
        let prior = RpcRequest {
            revision: FRAME_REVISION - 1,
            ..decoded
        };
        let prior = postcard::to_allocvec(&prior).unwrap();
        assert!(
            !postcard::from_bytes::<RpcRequest>(&prior)
                .unwrap()
                .is_current()
        );
    }

    #[test]
    fn credentials_redact_diagnostics_and_round_trip_by_role() {
        for (credential, name) in [
            (RpcCredential::Host([3; 32]), "Host"),
            (RpcCredential::Window([4; 32]), "Window"),
            (RpcCredential::Proc(ProcToken::from_bytes([5; 32])), "Proc"),
        ] {
            assert_eq!(format!("{credential:?}"), format!("{name}([REDACTED])"));
            let bytes = postcard::to_allocvec(&credential).unwrap();
            let decoded: RpcCredential = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(postcard::to_allocvec(&decoded).unwrap(), bytes);
        }
    }
}
