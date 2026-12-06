//! Portable contracts for long-term, scoped Memory.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{GateError, ProcInstance, WorkspaceId};

pub const BODY_LIMIT: usize = 2 * 1024;
pub const TITLE_LIMIT: usize = 160;
pub const QUERY_LIMIT: usize = 256;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct RepoFingerprint(pub [u8; 32]);

impl fmt::Display for RepoFingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&hex::encode(self.0))
    }
}

impl FromStr for RepoFingerprint {
    type Err = hex::FromHexError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut digest = [0; 32];
        hex::decode_to_slice(value, &mut digest)?;
        Ok(Self(digest))
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Global,
    Repo(RepoFingerprint),
    Workspace(WorkspaceId),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemoryContext {
    pub workspace: Option<WorkspaceId>,
    pub scope: Option<MemoryScope>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteAuthor {
    Human,
    Proc(ProcInstance),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemoryNote {
    pub id: String,
    pub scope: MemoryScope,
    pub pinned: bool,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub updated_by: NoteAuthor,
    pub updated_at_ms: u64,
    pub last_hit_at_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemorySummary {
    pub id: String,
    pub scope: MemoryScope,
    pub pinned: bool,
    pub title: String,
    pub tags: Vec<String>,
    pub updated_by: NoteAuthor,
    pub updated_at_ms: u64,
    pub last_hit_at_ms: u64,
    pub archived_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemoryDraft {
    pub id: String,
    pub scope: MemoryScope,
    pub pinned: bool,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
}

impl MemoryDraft {
    pub fn validate(&self) -> Result<(), GateError> {
        validate_id(&self.id)?;
        if self.title.trim().is_empty()
            || self.title.len() > TITLE_LIMIT
            || self.title.chars().any(char::is_control)
        {
            return Err(invalid(
                "memory title must be one nonempty line of at most 160 bytes",
            ));
        }
        if self.body.trim().is_empty()
            || self.body.len() > BODY_LIMIT
            || self
                .body
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            return Err(invalid(
                "memory body must be nonempty Markdown of at most 2 KiB",
            ));
        }
        if self.tags.len() > 12
            || self.tags.iter().any(|tag| {
                tag.trim().is_empty() || tag.len() > 32 || tag.chars().any(char::is_control)
            })
        {
            return Err(invalid(
                "memory accepts up to 12 single-line tags of at most 32 bytes",
            ));
        }
        if [&self.id, &self.title, &self.body]
            .into_iter()
            .chain(&self.tags)
            .any(|value| contains_credential(value))
        {
            return Err(invalid(
                "memory contains a possible credential. Store credentials in Volume::Secrets",
            ));
        }
        Ok(())
    }
}

pub fn validate_id(id: &str) -> Result<(), GateError> {
    if !(1..=64).contains(&id.len())
        || !id.as_bytes()[0].is_ascii_lowercase() && !id.as_bytes()[0].is_ascii_digit()
        || !id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
        })
    {
        return Err(invalid(
            "memory id must be 1–64 lowercase letters, digits, dots, underscores or hyphens and start with a letter or digit",
        ));
    }
    Ok(())
}

fn invalid(message: &str) -> GateError {
    GateError::InvalidRequest(message.into())
}

fn contains_credential(value: &str) -> bool {
    let folded = value.to_ascii_lowercase();
    if folded
        .lines()
        .any(|line| line.contains("-----begin ") && line.contains("private key-----"))
    {
        return true;
    }
    let secret_prefixes = ["sk-", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];
    if secret_prefixes.iter().any(|prefix| {
        folded.match_indices(prefix).any(|(start, _)| {
            let before = folded.as_bytes().get(start.wrapping_sub(1));
            let suffix = &folded.as_bytes()[start + prefix.len()..];
            !before.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                && suffix
                    .iter()
                    .take_while(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(byte))
                    .take(4)
                    .count()
                    == 4
        })
    }) {
        return true;
    }
    let mut tokens = folded
        .split(|c: char| !c.is_ascii_alphanumeric() && !"._-+/".contains(c))
        .filter(|token| !token.is_empty());
    let mut bearer = false;
    tokens.any(|token| {
        let matches = bearer && token.len() >= 8;
        bearer = token == "bearer";
        matches
    })
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRequest {
    List {
        #[serde(default)]
        context: MemoryContext,
        #[serde(default)]
        include_archived: bool,
    },
    Search {
        #[serde(default)]
        context: MemoryContext,
        query: String,
        #[serde(default)]
        include_archived: bool,
    },
    Get {
        #[serde(default)]
        context: MemoryContext,
        id: String,
    },
    Set {
        note: MemoryDraft,
    },
    Remove {
        scope: MemoryScope,
        id: String,
    },
    Archive {
        scope: MemoryScope,
        id: String,
        archived: bool,
    },
    Scopes {
        workspace: Option<WorkspaceId>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryReply {
    Notes(Vec<MemorySummary>),
    Note {
        note: MemoryNote,
        archived_at_ms: Option<u64>,
    },
    Ack,
    Scopes(Vec<MemoryScope>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_is_bounded_and_scanned_without_echoing_a_match() {
        let baseline = MemoryDraft {
            id: "rule.test".into(),
            scope: MemoryScope::Global,
            pinned: false,
            title: "Review local conventions".into(),
            body: "Read the Markdown once.\nThen check the output.".into(),
            tags: vec!["review".into()],
        };
        assert!(baseline.validate().is_ok());
        for value in [
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "key = `sk-fixture-test`",
            "ghp_mockFixture",
            "key=sk-embedded",
            "Authorization: Bearer fixture-token",
        ] {
            let mut draft = baseline.clone();
            draft.body = value.into();
            let error = draft.validate().unwrap_err().to_string();
            assert!(error.contains("Volume::Secrets"));
            assert!(!error.contains(value));
        }
        let mut draft = baseline;
        draft.tags = vec!["ghp_test".into()];
        assert!(draft.validate().is_err());
        draft.tags.clear();
        draft.body = "界".repeat(BODY_LIMIT / 3 + 1);
        assert!(draft.validate().is_err());
        assert!(validate_id("../private").is_err());
    }
}
