use bytes::Bytes;
use serde::{Deserialize, Serialize};
use siphon_db::{MergePolicies, MergePolicy};
use siphon_store::{DeviceId, HlcTimestamp, ScopeId};

use crate::catalog::personal_scope_id;
use crate::schema::{hlc, named_key};

pub const MEMORY_ENTRIES: &[u8] = b"mem/";
pub const SKILL_SCOPE_TAG: &str = "skill";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: String,
    pub scope_tag: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(with = "hlc")]
    pub updated_hlc: HlcTimestamp,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum MemoryPartition {
    #[default]
    Global,
    Project(String),
    Thread(ScopeId),
}

impl MemoryPartition {
    pub fn prefix(&self) -> Bytes {
        match self {
            Self::Global => Bytes::from_static(MEMORY_ENTRIES),
            Self::Project(id) => named_key("scratchpad/project/", &format!("{id}/")),
            Self::Thread(id) => named_key("scratchpad/thread/", &format!("{}/", hex::encode(id.0))),
        }
    }

    pub fn key(&self, id: &str) -> Bytes {
        let mut key = self.prefix().to_vec();
        key.extend_from_slice(id.as_bytes());
        key.into()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TextEdit {
    Replace {
        old: String,
        new: String,
    },
    Append {
        text: String,
    },
    Patch {
        start: usize,
        end: usize,
        text: String,
    },
}

impl TextEdit {
    pub fn apply(self, body: &mut String) -> Result<(), &'static str> {
        match self {
            Self::Replace { old, new } => replace_unique(body, &old, &new),
            Self::Append { text } => {
                body.push_str(&text);
                Ok(())
            }
            Self::Patch { start, end, text } => {
                if body.get(start..end).is_none() {
                    return Err("patch requires an ordered range at valid UTF-8 byte boundaries");
                }
                body.replace_range(start..end, &text);
                Ok(())
            }
        }
    }
}

fn replace_unique(body: &mut String, old: &str, new: &str) -> Result<(), &'static str> {
    let first = old
        .chars()
        .next()
        .ok_or("replace requires nonempty old text")?;
    let start = body.find(old).ok_or("old text did not match")?;
    if body[start + first.len_utf8()..].contains(old) {
        return Err("old text matched more than once");
    }
    body.replace_range(start..start + old.len(), new);
    Ok(())
}

pub fn memory_key(id: &str) -> Bytes {
    named_key("mem/", id)
}

pub fn memory_scope_id(authority: DeviceId) -> ScopeId {
    personal_scope_id("Octoii v2 memory scope", authority)
}

pub fn memory_policies() -> MergePolicies {
    MergePolicies::new(MergePolicy::LwwHlc)
}
