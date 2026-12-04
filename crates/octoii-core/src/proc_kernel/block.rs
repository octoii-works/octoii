use serde::{Deserialize, Serialize};

use super::{ProcId, SessionId};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct BlockId(pub [u8; 16]);

/// Identifies content independently of the pane, stage or peek showing it.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct BlockRef {
    pub session_id: SessionId,
    pub id: BlockId,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Terminal(ProcId),
    Transcript(ProcId),
    Diff(DiffRef),
    File(FileRef),
    Artifact(crate::schema::ArtifactId),
    Scene(String),
    Browser(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileRef {
    pub path: String,
    pub revision: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffRef {
    pub path: String,
    pub base_revision: Option<String>,
    pub head_revision: Option<String>,
}
