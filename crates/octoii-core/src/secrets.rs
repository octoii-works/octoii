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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRefDescriptor {
    pub id: String,
    pub label: String,
}

pub struct Redacted<T> {
    value: T,
}

impl<T> Redacted<T> {
    pub fn new(value: T) -> Self {
        Self { value }
    }

    pub fn with<R>(&self, destination: impl FnOnce(&T) -> R) -> R {
        destination(&self.value)
    }
}

impl<T> std::fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl<T> Serialize for Redacted<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("[redacted]")
    }
}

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
