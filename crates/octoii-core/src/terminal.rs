//! Terminal snapshots, input events, and stream coordinates.

use serde::{Deserialize, Serialize};

use crate::{ProcInstance, SessionId};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct TerminalAttachmentId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[repr(u8)]
pub enum TerminalRole {
    Observer = 0,
    Controller = 1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

impl Default for PtySize {
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

impl PtySize {
    pub fn is_valid(self) -> bool {
        (1..=1000).contains(&self.cols)
            && (1..=1000).contains(&self.rows)
            && usize::from(self.cols) * usize::from(self.rows) <= 262_144
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalKey {
    Bytes(Vec<u8>),
    Enter,
    Escape,
    Backspace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum IncompleteReason {
    AltScreen,
    ReplayGap,
    ScreenGap,
    Busy,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScreenSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub alt_screen: bool,
    pub raw_offset: u64,
    pub visible_text: String,
    pub history_tail: Option<String>,
    pub incomplete_reason: Option<IncompleteReason>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtyRead {
    pub screen: ScreenSnapshot,
    pub metadata: TerminalMetadata,
    pub fragments: Vec<TerminalLine>,
    pub scrollback_gap: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalLine {
    pub seq: u64,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PipeRead {
    pub stdout: PipeChunk,
    pub stderr: PipeChunk,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PipeChunk {
    pub offset: u64,
    pub next_offset: u64,
    pub eof: bool,
    pub gap: bool,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PtySnapshotTrigger {
    Blocked,
    Done,
    Error,
    Exit,
    Manual,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtySnapshot {
    pub target: ProcInstance,
    pub trigger: PtySnapshotTrigger,
    pub visible_text: String,
}

impl PtySnapshot {
    pub const MAX_VISIBLE_BYTES: usize = 16 * 1024;

    pub fn valid_text(text: &str) -> bool {
        text.len() <= Self::MAX_VISIBLE_BYTES
            && !text.trim().is_empty()
            && !text.chars().any(|ch| ch.is_control() && ch != '\n')
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtySnapshotPage {
    pub snapshots: Vec<(u64, PtySnapshot)>,
    pub next_after: Option<u64>,
    pub cold_gap: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PtySnapshotReceipt {
    Published,
    Duplicate,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalAttachment {
    pub target: ProcInstance,
    pub session: SessionId,
    pub attachment_id: TerminalAttachmentId,
    pub attachment_gen: u64,
    pub owner_epoch: Option<u64>,
    pub size: PtySize,
    pub stream_offset: u64,
    pub ansi: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalProgramState {
    Working,
    Blocked,
    Idle,
    Done,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalProgramStatus {
    pub state: TerminalProgramState,
    pub summary: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalProgressState {
    Clear,
    Normal,
    Error,
    Indeterminate,
    Paused,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalProgress {
    pub state: TerminalProgressState,
    pub percent: Option<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalShellBoundary {
    PromptStart,
    CommandStart,
    CommandExecuted,
    CommandFinished { exit_code: Option<i32> },
}

/// Untrusted parsed display hints. These do not grant authority or advance the byte stream.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalMetadata {
    pub status: Option<TerminalProgramStatus>,
    pub cwd: Option<String>,
    pub progress: Option<TerminalProgress>,
}

/// An exact Proc instance's display state, independent of any PTY attachment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalActivity {
    pub target: ProcInstance,
    pub session: SessionId,
    pub metadata: TerminalMetadata,
    pub boundary: Option<TerminalShellBoundary>,
}

/// A transient notification from an untrusted program. It carries no actions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalNotice {
    pub target: ProcInstance,
    pub session: SessionId,
    pub title: Option<String>,
    pub body: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalActivityFrame {
    Snapshot(Vec<TerminalActivity>),
    Updated(TerminalActivity),
    Removed(ProcInstance),
    Notification(TerminalNotice),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalFrame {
    Data { stream_offset: u64, bytes: Vec<u8> },
    ResyncRequired,
    Metadata(TerminalMetadata),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_roles_keep_their_stream_tags() {
        for (role, tag) in [(TerminalRole::Observer, 0), (TerminalRole::Controller, 1)] {
            assert_eq!(postcard::to_stdvec(&role).unwrap(), [tag]);
            assert_eq!(postcard::from_bytes::<TerminalRole>(&[tag]).unwrap(), role);
        }
    }
}
