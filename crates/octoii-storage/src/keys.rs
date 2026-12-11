//! Canonical keys and prefixes for Octoii volumes.

use bytes::Bytes;

use crate::{ArchivePolicy, MergeRule};

const PROC_ID_LEN: usize = 16;
const SEGMENT_MAX_BYTES: u32 = 64 * 1024 * 1024;

pub const AUTHORITY_KEY: &[u8] = b"authority";
pub const META_KEY: &[u8] = b"meta";
pub const PROC_PREFIX: &[u8] = b"procs/";
pub const LOG_PREFIX: &[u8] = b"log/";
pub const ARTIFACT_PREFIX: &[u8] = b"artifacts/";
pub const SCRATCH_PREFIX: &[u8] = b"scratch/";
pub const CATALOG_SESSION_INDEX: &[u8] = b"agent-os/v1/sessions";
pub const HOST_CATALOG_PREFIX: &[u8] = b"mesh/v1/hosts/";
pub const USER_FILE_PREFIX: &[u8] = b"files/v1/";
pub const PREFERENCES_KEY: &[u8] = b"octoii/preferences/v1";
pub const PROVIDER_KEY_PREFIX: &[u8] = b"octoii/provider-key/v1/";

pub fn user_file_path(path: &str) -> bool {
    path.len() <= 1024
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains(['\0', '\\']))
}

pub fn user_file_key(path: &str) -> Option<Bytes> {
    user_file_path(path).then(|| [USER_FILE_PREFIX, path.as_bytes()].concat().into())
}

/// The synchronized keys permitted in a Session. Detached Inbox keys belong to `InboxStore`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreKey<'a> {
    Authority,
    Meta,
    Proc([u8; PROC_ID_LEN]),
    Log {
        proc: [u8; PROC_ID_LEN],
        seq: u64,
    },
    Artifact(&'a [u8]),
    Scratch(&'a [u8]),
}

impl<'a> StoreKey<'a> {
    pub fn encode(self) -> Bytes {
        match self {
            Self::Authority => Bytes::from_static(AUTHORITY_KEY),
            Self::Meta => Bytes::from_static(META_KEY),
            Self::Proc(proc) => prefixed(PROC_PREFIX, &proc),
            Self::Log { proc, seq } => proc_key(LOG_PREFIX, proc, &seq.to_be_bytes()),
            Self::Artifact(id) => prefixed(ARTIFACT_PREFIX, id),
            Self::Scratch(key) => prefixed(SCRATCH_PREFIX, key),
        }
    }

    pub fn decode(encoded: &'a [u8]) -> Option<Self> {
        if encoded == AUTHORITY_KEY {
            return Some(Self::Authority);
        }
        if encoded == META_KEY {
            return Some(Self::Meta);
        }
        let (family, suffix) = split_family(encoded)?;
        if suffix.is_empty() {
            return None;
        }
        match family {
            PROC_PREFIX => Some(Self::Proc(suffix.try_into().ok()?)),
            LOG_PREFIX => {
                let (proc, sequence) = split_proc(suffix)?;
                let seq = u64::from_be_bytes(sequence.try_into().ok()?);
                Some(Self::Log { proc, seq })
            }
            ARTIFACT_PREFIX => Some(Self::Artifact(suffix)),
            SCRATCH_PREFIX => Some(Self::Scratch(suffix)),
            _ => None,
        }
    }

    pub fn log_prefix(proc: [u8; PROC_ID_LEN]) -> Bytes {
        proc_key(LOG_PREFIX, proc, b"")
    }

    pub fn log_archive_policy() -> ArchivePolicy {
        ArchivePolicy {
            prefix: Bytes::from_static(LOG_PREFIX),
            stream_prefix_len: PROC_ID_LEN,
            hot_tail_keys: 512,
            segment_keys: 1024,
            segment_max_bytes: SEGMENT_MAX_BYTES,
        }
    }

    pub fn merge_rule(self) -> MergeRule {
        match self {
            Self::Meta => MergeRule::LastWriteWins,
            _ => MergeRule::Fenced,
        }
    }
}

fn prefixed(prefix: &[u8], suffix: &[u8]) -> Bytes {
    let mut key = Vec::with_capacity(prefix.len() + suffix.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(suffix);
    key.into()
}

fn proc_key(prefix: &[u8], proc: [u8; PROC_ID_LEN], suffix: &[u8]) -> Bytes {
    let mut key = Vec::with_capacity(prefix.len() + PROC_ID_LEN + 1 + suffix.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(&proc);
    key.push(b'/');
    key.extend_from_slice(suffix);
    key.into()
}

fn split_family(encoded: &[u8]) -> Option<(&[u8], &[u8])> {
    let separator = encoded.iter().position(|&byte| byte == b'/')?;
    Some(encoded.split_at(separator + 1))
}

fn split_proc(suffix: &[u8]) -> Option<([u8; PROC_ID_LEN], &[u8])> {
    let (proc, tail) = suffix.split_first_chunk::<PROC_ID_LEN>()?;
    let tail = tail.strip_prefix(b"/")?;
    Some((*proc, tail))
}
