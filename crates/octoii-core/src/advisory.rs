//! Durable user-visible outcomes shared by authorized readers.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use siphon_store::{DeviceId, HlcTimestamp, ScopeId};

use crate::{
    driver::{HandoffReason, HarnessInstanceRef},
    schema::{ThreadId, WorkspaceId, device_id, hlc, named_key, scope_id},
};

pub const ADVISORIES: &[u8] = b"advisory/";

pub fn advisory_key(id: &str) -> Option<Bytes> {
    (id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()))
    .then(|| named_key("advisory/", id))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Advisory {
    pub kind: AdvisoryKind,
    pub status: AdvisoryStatus,
    #[serde(with = "hlc")]
    pub created_hlc: HlcTimestamp,
}

impl Advisory {
    pub fn keep(&mut self) -> bool {
        if self.status != AdvisoryStatus::Open {
            return false;
        }
        self.status = AdvisoryStatus::Kept;
        true
    }
    pub fn open(kind: AdvisoryKind, created_hlc: HlcTimestamp) -> Self {
        Self {
            kind,
            status: AdvisoryStatus::Open,
            created_hlc,
        }
    }

    /// Retries for the same occurrence share the same key and user decision.
    pub fn key(&self) -> serde_json::Result<Bytes> {
        let digest = blake3::hash(&serde_json::to_vec(&self.kind)?);
        Ok(named_key("advisory/", digest.to_hex().as_str()))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdvisoryStatus {
    Open,
    Kept,
    Cleaned,
    Resolved,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AdvisoryKind {
    MigratedSourceRetained {
        workspace_id: WorkspaceId,
        migration_id: String,
        #[serde(with = "device_id")]
        host: DeviceId,
        root_path: String,
    },
    NeedsHandoff {
        #[serde(with = "scope_id")]
        thread: ScopeId,
        reason: HandoffReason,
        #[serde(with = "hlc")]
        binding_revision: HlcTimestamp,
    },
    RateLimitRecovered {
        instance: HarnessInstanceRef,
        #[serde(with = "hlc")]
        recovered_hlc: HlcTimestamp,
    },
    StaleWorktree {
        workspace_id: WorkspaceId,
        thread_id: ThreadId,
        #[serde(with = "device_id")]
        host: DeviceId,
        path: String,
    },
    OfflineMessageConflict {
        #[serde(with = "scope_id")]
        thread: ScopeId,
        message_id: String,
        base_cursor: u64,
        head_cursor: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{decode, encode};

    #[test]
    fn user_decision_preserves_the_durable_advisory_identity() {
        let mut advisory = Advisory::open(
            AdvisoryKind::MigratedSourceRetained {
                workspace_id: "project".into(),
                migration_id: "move-1".into(),
                host: DeviceId([1; 32]),
                root_path: "/source".into(),
            },
            HlcTimestamp::default(),
        );
        let key = advisory.key().unwrap();
        assert!(key.starts_with(ADVISORIES));
        assert!(advisory.keep());
        assert!(!advisory.keep());
        let updated = decode::<Advisory>(&encode(&advisory).unwrap()).unwrap();
        assert_eq!(updated, advisory);
        assert_eq!(updated.key().unwrap(), key);
    }
}
