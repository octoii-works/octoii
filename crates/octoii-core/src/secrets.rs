//! Records stored in the account's Secrets scope.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use siphon_db::{MergePolicies, MergePolicy};
use siphon_store::{DeviceId, HlcTimestamp, ScopeId};

use crate::{
    catalog::personal_scope_id,
    schema::{hlc, named_key},
};

pub const SECRETS: &[u8] = b"secret/";

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct SecretRecord {
    pub value: String,
    #[serde(with = "hlc")]
    pub updated_hlc: HlcTimestamp,
}

pub fn secrets_scope_id(authority: DeviceId) -> ScopeId {
    personal_scope_id("Octoii v2 secrets scope", authority)
}

pub fn secrets_policies() -> MergePolicies {
    MergePolicies::new(MergePolicy::LwwHlc)
}

pub fn secret_key(key_id: &str) -> Bytes {
    named_key("secret/", key_id)
}
