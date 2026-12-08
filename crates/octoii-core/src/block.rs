use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{canonical::CanonicalEncoder, ids::id_type};

use super::{ProcId, SessionId};

id_type!(BlockId, 16);

/// Identifies content independently of the pane, stage or peek showing it.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct BlockRef {
    pub session_id: SessionId,
    pub id: BlockId,
}

impl BlockRef {
    /// A Proc keeps its logical Agent Block across views and generations.
    pub fn agent(session_id: SessionId, proc_id: ProcId) -> Self {
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/block/agent");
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
        let mut fields = CanonicalEncoder::default();
        fields.fixed(&session_id.0);
        match kind {
            BlockKind::Terminal(proc) => {
                fields.discriminant(0);
                fields.fixed(&proc.0);
            }
            BlockKind::Agent(proc) => return Self::agent(session_id, *proc),
            BlockKind::Diff(diff) => {
                fields.discriminant(2);
                fields.text(&diff.path);
                fields.optional_text(diff.base_revision.as_deref());
                fields.optional_text(diff.head_revision.as_deref());
            }
            BlockKind::File(file) => {
                fields.discriminant(3);
                fields.text(&file.path);
                fields.optional_text(file.revision.as_deref());
            }
            BlockKind::Artifact(id) => {
                fields.discriminant(4);
                fields.text(id);
            }
            BlockKind::Scene(id) => {
                fields.discriminant(5);
                fields.text(id);
            }
            BlockKind::Browser(handle) => {
                fields.discriminant(6);
                fields.fixed(&handle.session.0);
                fields.fixed(&handle.id);
            }
        }
        let mut hash = blake3::Hasher::new_derive_key("octoii/v2/block/kind");
        hash.update(fields.as_bytes());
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
    Agent(ProcId),
    Diff(DiffRef),
    File(FileRef),
    Artifact(String),
    Scene(String),
    Browser(crate::browser::BrowserHandle),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_block_hash_has_a_stable_binary_input() {
        let session = SessionId([0x11; 16]);
        let kind = BlockKind::Diff(DiffRef {
            path: "a.rs".into(),
            base_revision: Some("abc".into()),
            head_revision: None,
        });

        let mut expected = session.0.to_vec();
        expected.extend_from_slice(b"\x02\x00\x00\x00\x00\x00\x00\x00\x04a.rs");
        expected.extend_from_slice(b"\x01\x00\x00\x00\x00\x00\x00\x00\x03abc\x00");
        let digest = blake3::derive_key("octoii/v2/block/kind", &expected);
        assert_eq!(BlockRef::for_kind(session, &kind).id.0, digest[..16]);

        let reordered = br#"{"diff":{"head_revision":null,"base_revision":"abc","path":"a.rs"}}"#;
        let reordered = serde_json::from_slice(&reordered[..]).unwrap();
        assert_eq!(
            BlockRef::for_kind(session, &reordered),
            BlockRef::for_kind(session, &kind)
        );

        let proc = ProcId([0x22; 16]);
        assert_eq!(
            BlockRef::for_kind(session, &BlockKind::Agent(proc)),
            BlockRef::agent(session, proc)
        );
    }
}
