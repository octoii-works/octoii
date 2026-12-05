//! Authenticated display-server commands and the native host's framed channel.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use octoii_core::proc_kernel::SessionId;
use octoii_core::proc_kernel::{
    BlockKind, BlockRef, GateError, ProcId, ProcInstance, ProcRecord, ProcRef, SessionRecord,
};
use octoii_core::proc_kernel::{
    SyscallReply, TerminalAttachment, TerminalFrame, TerminalKey, ViewerId,
};
use octoii_storage::{Cursor, StoreError};
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;
use tokio::time::timeout;

use crate::ipc::{read_frame, write_frame};
use crate::proc_os::ProcCredential;

pub const PROTOCOL: &str = "octoii/ui/v1";
pub const SOCKET_NAME: &str = "ui.sock";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

pub mod scene;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PaneRef {
    pub block: BlockRef,
    pub kind: BlockKind,
    pub owner: ProcInstance,
    pub source_cursor: Cursor,
    pub recorded: Option<RecordedFile>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ControlledBlock {
    pub pane: PaneRef,
    pub title: String,
    /// Static authorized content. A Scene carries a validated `octara.scene/1` packet.
    /// Terminal and Transcript use their own feeds.
    pub text: Option<String>,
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
    Transcript(ProcRef),
    Diff(RecordedFile),
    File(RecordedFile),
    Artifact(String),
    Scene(String),
    Browser(String),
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
    pub range: CiteRange,
    pub excerpt: String,
    pub comment: String,
}

impl AnchoredDraft {
    pub fn cite(block: &ControlledBlock, range: CiteRange) -> Option<Self> {
        if !matches!(
            block.pane.kind,
            BlockKind::Artifact(_) | BlockKind::Diff(_) | BlockKind::File(_)
        ) {
            return None;
        }
        let excerpt = block
            .text
            .as_deref()?
            .get(range.start as usize..range.end as usize)?;
        if excerpt.is_empty() {
            return None;
        }
        Some(Self {
            pane: block.pane.clone(),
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
pub enum UiCommand {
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
    ToggleStage,
    StageFollow {
        enabled: bool,
    },
    Shot {
        path: Option<PathBuf>,
        include_terminal: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    Full,
    Stage,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayStatus {
    pub mode: DisplayMode,
    pub follow: bool,
    pub pane: Option<PaneRef>,
    pub panes: Vec<PaneRef>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkbenchSnapshot {
    pub sessions: Vec<SessionRecord>,
    pub processes: Vec<ProcRecord>,
    pub pending: std::collections::BTreeMap<SessionId, Vec<crate::projection::PendingState>>,
    /// Sessions for which transcript tails were requested.
    pub transcript_sessions: std::collections::BTreeSet<SessionId>,
    pub transcripts:
        std::collections::BTreeMap<ProcInstance, Arc<crate::projection::ProcTranscript>>,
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

#[derive(Serialize, Deserialize)]
pub struct TerminalInput {
    pub control: TerminalControl,
    pub keys: Vec<TerminalKey>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum UiReply {
    Panes(Vec<PaneRef>),
    Status(Box<DisplayStatus>),
    Shot(Screenshot),
    Opened(BlockRef),
    History(TerminalHistory),
    Ack,
    TerminalControl(TerminalControl),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
pub enum UiError {
    #[error("display command authorization failed")]
    Unauthorized,
    #[error("display protocol version is unsupported")]
    UnsupportedProtocol,
    #[error("no authorized desktop is connected to this profile")]
    DisplayUnavailable,
    #[error("this profile already has an active display connection")]
    DisplayOccupied,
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

pub struct DisplayCredential([u8; 32]);

impl DisplayCredential {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for DisplayCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DisplayCredential([REDACTED])")
    }
}

#[derive(Serialize, Deserialize)]
pub enum UiRequest {
    Command {
        protocol: String,
        credential: ProcCredential,
        command: UiCommand,
    },
    IssueDisplayTicket {
        protocol: String,
        credential: ProcCredential,
    },
    AttachDisplay {
        protocol: String,
        ticket: [u8; 32],
    },
    OpenBlock {
        protocol: String,
        display_token: [u8; 32],
        session: SessionId,
        target: BlockTarget,
        place: BlockPlacement,
    },
    ObserveTerminal {
        protocol: String,
        display_token: [u8; 32],
        pane: PaneRef,
    },
    ObserveTranscript {
        protocol: String,
        display_token: [u8; 32],
        target: ProcInstance,
        after: Option<u64>,
    },
    TerminalHistory {
        protocol: String,
        display_token: [u8; 32],
        pane: PaneRef,
        before_line: u64,
        limit: u16,
    },
    SendDraft {
        protocol: String,
        display_token: [u8; 32],
        draft: AnchoredDraft,
    },
    ControlTerminal {
        protocol: String,
        display_token: [u8; 32],
        pane: PaneRef,
    },
}

#[derive(Serialize, Deserialize)]
pub enum UiFrame {
    Reply(Box<Result<UiReply, UiError>>),
    Ticket([u8; 32]),
    DisplayAttached { draft_token: [u8; 32] },
    TerminalStream,
    TranscriptStream,
    DisplayRequest(Box<DisplayRequest>),
    DisplayResponse(Box<DisplayResponse>),
}

impl UiFrame {
    pub fn reply(result: Result<UiReply, UiError>) -> Self {
        Self::Reply(Box::new(result))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayRequest {
    pub id: u64,
    pub command: DisplayCommand,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DisplayCommand {
    Status,
    Open {
        block: ControlledBlock,
        place: BlockPlacement,
        focus: bool,
        scope: Option<SessionId>,
    },
    Focus {
        pane: PaneRef,
    },
    ToggleStage {
        focus: bool,
        scope: Option<SessionId>,
    },
    StageFollow {
        enabled: bool,
        focus: bool,
        scope: Option<SessionId>,
    },
    FollowBlock(ControlledBlock),
    Capture {
        panes: Vec<PaneRef>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayResponse {
    pub id: u64,
    pub result: Result<DisplayReply, UiError>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DisplayReply {
    Status(Box<DisplayStatus>),
    Capture {
        panes: Vec<PaneRef>,
        width: u32,
        height: u32,
        png: Vec<u8>,
    },
    Ack,
}

#[derive(Debug, thiserror::Error)]
pub enum UiClientError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Remote(Box<UiError>),
    #[error("unexpected display-server response")]
    InvalidReply,
    #[error("display-server request timed out")]
    Timeout,
}

pub async fn command(
    directory: &Path,
    credential: ProcCredential,
    command: UiCommand,
) -> Result<UiReply, UiClientError> {
    let reply = exchange(
        directory,
        UiRequest::Command {
            protocol: PROTOCOL.into(),
            credential,
            command,
        },
    )
    .await?;
    receive_reply(reply)
}

pub async fn issue_display_ticket(
    directory: &Path,
    credential: ProcCredential,
) -> Result<DisplayCredential, UiClientError> {
    match exchange(
        directory,
        UiRequest::IssueDisplayTicket {
            protocol: PROTOCOL.into(),
            credential,
        },
    )
    .await?
    {
        UiFrame::Ticket(bytes) => Ok(DisplayCredential::new(bytes)),
        frame => Err(unexpected(frame)),
    }
}

pub async fn send_draft(
    directory: &Path,
    credential: &DisplayCredential,
    draft: AnchoredDraft,
) -> Result<(), UiClientError> {
    let reply = exchange(
        directory,
        UiRequest::SendDraft {
            protocol: PROTOCOL.into(),
            display_token: *credential.bytes(),
            draft,
        },
    )
    .await?;
    match receive_reply(reply)? {
        UiReply::Ack => Ok(()),
        _ => Err(UiClientError::InvalidReply),
    }
}

pub async fn open_block(
    directory: &Path,
    credential: &DisplayCredential,
    session: SessionId,
    target: BlockTarget,
    place: BlockPlacement,
) -> Result<BlockRef, UiClientError> {
    let frame = exchange(
        directory,
        UiRequest::OpenBlock {
            protocol: PROTOCOL.into(),
            display_token: *credential.bytes(),
            session,
            target,
            place,
        },
    )
    .await?;
    match receive_reply(frame)? {
        UiReply::Opened(block) => Ok(block),
        _ => Err(UiClientError::InvalidReply),
    }
}

pub struct DisplayChannel {
    stream: UnixStream,
}

/// Dropping this connection detaches its observer. It never owns the process.
pub struct TerminalFeed {
    stream: UnixStream,
    pub attachment: TerminalAttachment,
}

/// A display's explicit terminal controller. Closing the socket detaches its viewer.
pub struct TerminalController {
    stream: UnixStream,
    control: TerminalControl,
}

impl TerminalController {
    pub async fn open(
        directory: &Path,
        credential: &DisplayCredential,
        pane: PaneRef,
    ) -> Result<Self, UiClientError> {
        let expected = (pane.block, pane.owner);
        let (frame, stream) = exchange_stream(
            directory,
            UiRequest::ControlTerminal {
                protocol: PROTOCOL.into(),
                display_token: *credential.bytes(),
                pane,
            },
        )
        .await?;
        match receive_reply(frame)? {
            UiReply::TerminalControl(control) if (control.block, control.target) == expected => {
                Ok(Self { stream, control })
            }
            _ => Err(UiClientError::InvalidReply),
        }
    }

    /// Cancelled input exchanges must close the controller with the socket.
    pub async fn send_keys(&mut self, keys: Vec<TerminalKey>) -> Result<(), UiClientError> {
        timeout(REQUEST_TIMEOUT, async {
            write_frame(
                &mut self.stream,
                &TerminalInput {
                    control: self.control,
                    keys,
                },
            )
            .await?;
            match receive_reply(read_frame(&mut self.stream).await?)? {
                UiReply::Ack => Ok(()),
                _ => Err(UiClientError::InvalidReply),
            }
        })
        .await
        .map_err(|_| UiClientError::Timeout)?
    }

    /// Wait for loss of control while no input exchange is in progress.
    pub async fn closed(&mut self) -> Result<(), UiClientError> {
        use tokio::io::AsyncReadExt;

        match self.stream.read(&mut [0]).await? {
            0 => Ok(()),
            _ => Err(UiClientError::InvalidReply),
        }
    }
}

impl TerminalFeed {
    pub async fn history(
        directory: &Path,
        credential: &DisplayCredential,
        pane: PaneRef,
        before_line: u64,
        limit: u16,
    ) -> Result<TerminalHistory, UiClientError> {
        let reply = exchange(
            directory,
            UiRequest::TerminalHistory {
                protocol: PROTOCOL.into(),
                display_token: *credential.bytes(),
                pane,
                before_line,
                limit,
            },
        )
        .await?;
        match receive_reply(reply)? {
            UiReply::History(history) => Ok(history),
            _ => Err(UiClientError::InvalidReply),
        }
    }

    pub async fn open(
        directory: &Path,
        credential: &DisplayCredential,
        pane: PaneRef,
    ) -> Result<Self, UiClientError> {
        use crate::proc_os::Frame;

        let expected = pane.owner;
        let (reply, mut stream) = exchange_stream(
            directory,
            UiRequest::ObserveTerminal {
                protocol: PROTOCOL.into(),
                display_token: *credential.bytes(),
                pane,
            },
        )
        .await?;
        if !matches!(reply, UiFrame::TerminalStream) {
            return Err(unexpected(reply));
        }
        let frame: Frame = timeout(REQUEST_TIMEOUT, read_frame(&mut stream))
            .await
            .map_err(|_| UiClientError::Timeout)??;
        let Frame::Reply(reply) = frame else {
            return Err(UiClientError::InvalidReply);
        };
        let Ok(SyscallReply::Attached(attachment)) = *reply else {
            return Err(UiClientError::InvalidReply);
        };
        if attachment.target != expected || attachment.owner_epoch.is_some() {
            return Err(UiClientError::InvalidReply);
        }
        Ok(Self { stream, attachment })
    }

    pub async fn next(&mut self) -> Result<Option<TerminalFrame>, UiClientError> {
        use crate::proc_os::Frame;

        match read_frame(&mut self.stream).await {
            Ok(Frame::Terminal(frame)) => Ok(Some(frame)),
            Ok(_) => Err(UiClientError::InvalidReply),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

pub async fn observe_transcript(
    directory: &Path,
    credential: &DisplayCredential,
    target: ProcInstance,
    after: Option<u64>,
) -> Result<crate::proc_os::TranscriptFrames, UiClientError> {
    use crate::proc_os::{Frame, TranscriptFrames};
    let (reply, mut stream) = exchange_stream(
        directory,
        UiRequest::ObserveTranscript {
            protocol: PROTOCOL.into(),
            display_token: *credential.bytes(),
            target,
            after,
        },
    )
    .await?;
    if !matches!(reply, UiFrame::TranscriptStream) {
        return Err(unexpected(reply));
    }
    let frame: Frame = timeout(REQUEST_TIMEOUT, read_frame(&mut stream))
        .await
        .map_err(|_| UiClientError::Timeout)??;
    match frame {
        Frame::Reply(reply) if matches!(*reply, Ok(SyscallReply::Ack)) => {
            Ok(TranscriptFrames { stream })
        }
        _ => Err(UiClientError::InvalidReply),
    }
}

impl DisplayChannel {
    pub async fn attach(
        directory: &Path,
        ticket: DisplayCredential,
    ) -> Result<(Self, DisplayCredential), UiClientError> {
        let (reply, stream) = exchange_stream(
            directory,
            UiRequest::AttachDisplay {
                protocol: PROTOCOL.into(),
                ticket: *ticket.bytes(),
            },
        )
        .await?;
        match reply {
            UiFrame::DisplayAttached { draft_token } => {
                Ok((Self { stream }, DisplayCredential::new(draft_token)))
            }
            frame => Err(unexpected(frame)),
        }
    }

    pub async fn next_request(&mut self) -> Result<DisplayRequest, UiClientError> {
        match read_frame(&mut self.stream).await? {
            UiFrame::DisplayRequest(message) => Ok(*message),
            frame => Err(unexpected(frame)),
        }
    }

    pub async fn respond(&mut self, response: DisplayResponse) -> Result<(), UiClientError> {
        Ok(write_frame(
            &mut self.stream,
            &UiFrame::DisplayResponse(Box::new(response)),
        )
        .await?)
    }
}

async fn exchange(directory: &Path, request: UiRequest) -> Result<UiFrame, UiClientError> {
    exchange_stream(directory, request)
        .await
        .map(|(frame, _)| frame)
}

async fn exchange_stream(
    directory: &Path,
    request: UiRequest,
) -> Result<(UiFrame, UnixStream), UiClientError> {
    timeout(REQUEST_TIMEOUT, async {
        let mut stream = UnixStream::connect(directory.join(SOCKET_NAME)).await?;
        write_frame(&mut stream, &request).await?;
        let reply = read_frame(&mut stream).await?;
        Ok((reply, stream))
    })
    .await
    .map_err(|_| UiClientError::Timeout)?
}

fn receive_reply(frame: UiFrame) -> Result<UiReply, UiClientError> {
    match frame {
        UiFrame::Reply(reply) => (*reply).map_err(|error| UiClientError::Remote(Box::new(error))),
        _ => Err(UiClientError::InvalidReply),
    }
}

fn unexpected(frame: UiFrame) -> UiClientError {
    match receive_reply(frame) {
        Err(error) => error,
        Ok(_) => UiClientError::InvalidReply,
    }
}
