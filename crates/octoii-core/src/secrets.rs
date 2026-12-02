//! Records stored in the account's Secrets scope.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use siphon_db::{MergePolicies, MergePolicy};
use siphon_store::{DeviceId, HlcTimestamp, ScopeId};

use crate::{
    catalog::personal_scope_id,
    schema::{hlc, named_key},
};

pub const SECRET_NAMES: &[u8] = b"secret-name/";

pub fn secret_name_key(name: &str) -> Bytes {
    named_key("secret-name/", name)
}

pub const SECRETS: &[u8] = b"secret/";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRefDescriptor {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Default, Eq, PartialEq)]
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

/// Plaintext encoding for the private local vault command and encrypted vault row only.
pub mod vault_value {
    use super::Redacted;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(
        value: &Redacted<String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.with(|raw| serializer.serialize_str(raw))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Redacted<String>, D::Error> {
        String::deserialize(deserializer).map(Redacted::new)
    }
}

impl From<String> for Redacted<String> {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}
impl From<&str> for Redacted<String> {
    fn from(value: &str) -> Self {
        Self::new(value.into())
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
    #[serde(with = "vault_value")]
    pub value: Redacted<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<[u8; 32]>,
    #[serde(with = "hlc")]
    pub updated_hlc: HlcTimestamp,
}

pub fn secrets_scope_id(authority: DeviceId) -> ScopeId {
    personal_scope_id("Octoii v2 secrets scope", authority)
}

pub fn secrets_policies() -> MergePolicies {
    MergePolicies::new(MergePolicy::LwwHlc)
}

/// Thread-scoped identity of a collected value. Reused UI request IDs have distinct digests.
pub fn collection_id(thread: ScopeId, request_digest: [u8; 32], signer: DeviceId) -> [u8; 32] {
    let mut hash = blake3::Hasher::new_derive_key("Octoii collected credential v1");
    hash.update(&thread.0);
    hash.update(&request_digest);
    hash.update(&signer.0);
    *hash.finalize().as_bytes()
}

pub fn secret_key(key_id: &str) -> Bytes {
    named_key("secret/", key_id)
}
