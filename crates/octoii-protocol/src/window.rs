//! Portable display actions and their typed results.

use std::{path::PathBuf, sync::Arc};

use octoii_core::{
    BlockKind, BlockRef, DispatchId, GateError, ProcId, ProcInstance, ProcRecord, ProcRef,
    SessionId, SessionRecord, TerminalKey, ViewerId, ViewerRole,
};
use serde::{Deserialize, Serialize};
use zeroize::ZeroizeOnDrop;

use crate::{
    settings::ModelInfo,
    storage::{StorageError, VolumeCursor},
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PaneRef {
    pub block: BlockRef,
    pub kind: BlockKind,
    pub owner: ProcInstance,
    pub source_cursor: VolumeCursor,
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
    pub session_cursors: std::collections::BTreeMap<SessionId, VolumeCursor>,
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
    Store(#[from] StorageError),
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

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalTarget {
    Proc { target: ProcRef, role: ViewerRole },
    Pane(PaneRef),
}
