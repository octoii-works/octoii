//! Authenticated display-server commands and the native host's framed channel.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use octoii_core::proc_kernel::SessionId;
use octoii_core::proc_kernel::{GateError, ProcId, ProcInstance, ProcRecord, SessionRecord};
use octoii_storage::{Cursor, StoreError};
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;
use tokio::time::timeout;

use crate::ipc::{read_frame, write_frame};
use crate::proc_os::ProcCredential;

pub const PROTOCOL: &str = "octoii/ui/v1";
pub const SOCKET_NAME: &str = "ui.sock";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PaneRef {
    pub artifact_id: String,
    pub session_id: SessionId,
    pub owner: ProcInstance,
    pub source_cursor: Cursor,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ControlledArtifact {
    pub pane: PaneRef,
    pub title: String,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CiteRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AnchoredDraft {
    pub session_id: SessionId,
    pub proc_id: ProcId,
    pub instance_gen: u64,
    pub source_cursor: Cursor,
    pub artifact_id: String,
    pub range: CiteRange,
    pub excerpt: String,
}

impl AnchoredDraft {
    pub fn cite(artifact: &ControlledArtifact, range: CiteRange) -> Option<Self> {
        let excerpt = artifact
            .text
            .get(range.start as usize..range.end as usize)?;
        if excerpt.is_empty() {
            return None;
        }
        let pane = &artifact.pane;
        Some(Self {
            session_id: pane.session_id,
            proc_id: pane.owner.proc_id,
            instance_gen: pane.owner.instance_gen,
            source_cursor: pane.source_cursor.clone(),
            artifact_id: pane.artifact_id.clone(),
            range,
            excerpt: excerpt.into(),
        })
    }

    pub fn owner(&self) -> ProcInstance {
        ProcInstance {
            proc_id: self.proc_id,
            instance_gen: self.instance_gen,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum UiCommand {
    List,
    Status,
    OpenArtifact {
        session: SessionId,
        target: String,
        focus: Option<bool>,
    },
    Focus {
        pane: String,
    },
    ToggleStage,
    StageFollow {
        enabled: bool,
    },
    Shot {
        path: Option<PathBuf>,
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
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkbenchSnapshot {
    pub sessions: Vec<SessionRecord>,
    pub processes: Vec<ProcRecord>,
    pub pending: std::collections::BTreeMap<SessionId, Vec<crate::projection::PendingState>>,
    /// The selected Session for which transcript tails were requested.
    pub transcript_session: Option<SessionId>,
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
pub enum UiReply {
    Panes(Vec<PaneRef>),
    Status(DisplayStatus),
    Shot(Screenshot),
    Ack,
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
    #[error("the artifact is unavailable in the selected session")]
    UnknownArtifact,
    #[error("the selected artifact pane has changed")]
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
    OpenReport {
        protocol: String,
        display_token: [u8; 32],
        session: SessionId,
        target: String,
    },
    SendDraft {
        protocol: String,
        display_token: [u8; 32],
        draft: AnchoredDraft,
    },
}

#[derive(Serialize, Deserialize)]
pub enum UiFrame {
    Reply(Box<Result<UiReply, UiError>>),
    Ticket([u8; 32]),
    DisplayAttached { draft_token: [u8; 32] },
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
        artifact: ControlledArtifact,
        focus: bool,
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
    FollowArtifact(ControlledArtifact),
    Capture {
        pane: PaneRef,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayResponse {
    pub id: u64,
    pub result: Result<DisplayReply, UiError>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DisplayReply {
    Status(DisplayStatus),
    Capture {
        pane: PaneRef,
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

pub async fn open_report(
    directory: &Path,
    credential: &DisplayCredential,
    session: SessionId,
    target: String,
) -> Result<(), UiClientError> {
    let frame = exchange(
        directory,
        UiRequest::OpenReport {
            protocol: PROTOCOL.into(),
            display_token: *credential.bytes(),
            session,
            target,
        },
    )
    .await?;
    match receive_reply(frame)? {
        UiReply::Ack => Ok(()),
        _ => Err(UiClientError::InvalidReply),
    }
}

pub struct DisplayChannel {
    stream: UnixStream,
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
