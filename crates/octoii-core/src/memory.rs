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
    #[serde(with = "hlc")]
    pub updated_hlc: HlcTimestamp,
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
