use std::{fmt, str::FromStr};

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

impl BlockRef {
    /// The same Proc's transcript keeps its logical Block across views and generations.
    pub fn transcript(session_id: SessionId, proc_id: ProcId) -> Self {
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/block/transcript");
        hash.update(&session_id.0);
        hash.update(&proc_id.0);
        let digest = hash.finalize();
        let id = BlockId(
            *digest
                .as_bytes()
                .first_chunk()
                .expect("fixed Block ID width"),
        );
        Self { session_id, id }
    }

    pub fn for_kind(session_id: SessionId, kind: &BlockKind) -> Self {
        if let BlockKind::Transcript(proc) = kind {
            return Self::transcript(session_id, *proc);
        }
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/block/kind");
        hash.update(&session_id.0);
        hash.update(
            &serde_json::to_vec(kind).expect("BlockKind has an infallible JSON representation"),
        );
        Self::from_hash(session_id, hash.finalize())
    }

    pub fn recorded_diff(session_id: SessionId, proc_id: ProcId, seq: u64, path: &str) -> Self {
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/block/recorded-diff");
        hash.update(&session_id.0);
        hash.update(&proc_id.0);
        hash.update(&seq.to_be_bytes());
        hash.update(path.as_bytes());
        Self::from_hash(session_id, hash.finalize())
    }

    fn from_hash(session_id: SessionId, digest: blake3::Hash) -> Self {
        let id = BlockId(
            *digest
                .as_bytes()
                .first_chunk()
                .expect("fixed Block ID width"),
        );
        Self { session_id, id }
    }
}

impl fmt::Display for BlockRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.session_id, hex::encode(self.id.0))
    }
}

impl FromStr for BlockRef {
    type Err = hex::FromHexError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (session, id) = value
            .split_once('/')
            .ok_or(hex::FromHexError::InvalidStringLength)?;
        let mut bytes = [0; 16];
        hex::decode_to_slice(id, &mut bytes)?;
        Ok(Self {
            session_id: session.parse()?,
            id: BlockId(bytes),
        })
    }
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
