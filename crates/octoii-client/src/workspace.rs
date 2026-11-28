//! Workspace view data and operations shared with the execution host.

use std::path::PathBuf;

use octoii_core::{llm::InputContent, view::ViewEvidence};
use serde::{Deserialize, Serialize};

pub const ARTIFACT_LIMIT: usize = 8 * 1024 * 1024;
pub const ATTACHMENT_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DiffScope {
    LastTurn,
    Uncommitted,
    Branch,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkspaceDiff {
    pub root: Option<String>,
    pub worktree: bool,
    pub branch: Option<String>,
    pub files: Vec<DiffFile>,
    pub old: Option<String>,
    pub new: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct DiffFile {
    pub path: String,
    pub added: u64,
    pub removed: u64,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DiffLine {
    pub old: Option<u64>,
    pub new: Option<u64>,
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
    Header,
}

#[derive(Serialize, Deserialize)]
pub enum WorkspaceAction {
    Diff(DiffScope),
    Revisions {
        old: Option<String>,
        new: Option<String>,
    },
    Files,
    Read(String),
    Revert(String),
    Commit(String),
    Branches,
    SwitchBranch(String),
}

#[derive(Serialize, Deserialize)]
pub enum WorkspaceReply {
    Ack,
    Diff(WorkspaceDiff),
    Files(Vec<String>),
    Bytes(Vec<u8>),
    Branches(Vec<String>),
}

#[derive(Deserialize, Serialize)]
pub enum AttachmentData {
    Path(PathBuf),
    File {
        name: String,
        media_type: String,
        bytes: Vec<u8>,
    },
    Snapshot {
        media_type: String,
        bytes: Vec<u8>,
    },
}

#[derive(Deserialize, Serialize)]
pub enum AttachmentReply {
    Content(InputContent),
    Evidence(ViewEvidence),
}
