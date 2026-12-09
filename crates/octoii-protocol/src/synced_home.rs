//! Human-operated access to the Synced Home Catalog projection.

use octoii_core::HostId;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SyncedHomeRequest {
    List {
        prefix: Option<String>,
    },
    Read {
        path: String,
    },
    Write {
        path: String,
        content: String,
        /// None creates a file only if there is no live revision.
        expected_rev: Option<u64>,
    },
    Delete {
        path: String,
        expected_rev: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SyncedHomeReply {
    Entries(Vec<SyncedHomeEntry>),
    File(SyncedHomeFile),
    Written(SyncedHomeEntry),
    Deleted,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncedHomeEntry {
    pub path: String,
    pub rev: u64,
    pub updated_at_ms: u64,
    pub updated_by: HostId,
    pub size_bytes: u32,
    pub is_conflict: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyncedHomeFile {
    pub entry: SyncedHomeEntry,
    pub content: String,
}
