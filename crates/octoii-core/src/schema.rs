use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use siphon_db::{MergePolicies, MergePolicy};
use siphon_store::{DeviceId, HlcTimestamp};

use crate::driver::DriverBinding;

pub use siphon_durable::EVENT_PREFIX as EVENTS;

pub type ThreadId = String;
pub type WorkspaceId = String;
pub type ViewId = String;
pub type ArtifactId = String;
pub type WatchId = String;

pub const META: &[u8] = b"meta";
pub const STATE: &[u8] = b"state";
pub const VIEW_INDEX: &[u8] = b"views/index";
pub const ARTIFACT_INDEX: &[u8] = b"artifacts/index";
pub const INBOX: &[u8] = b"inbox/";
pub const PROVIDER_HANDLE_CHAIN: &[u8] = b"provider_handles";
pub const HANDOFF: &[u8] = b"handoff";
pub const HANDOFF_PARENT: &[u8] = b"handoff/parent";
pub const THREAD_OUTPUT: &[u8] = b"thread-output";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    Root,
    Working,
    Explorer,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThreadLineage {
    #[default]
    Root,
    Subagent {
        parent: ThreadId,
        parent_turn: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
    },
    Fork {
        source: ThreadId,
        source_seq: u64,
    },
    GroupMember {
        group_id: String,
        coordinator: ThreadId,
        role: String,
    },
}

impl ThreadLineage {
    pub fn is_subagent(&self) -> bool {
        matches!(self, Self::Subagent { .. })
    }

    pub fn is_fork(&self) -> bool {
        matches!(self, Self::Fork { .. })
    }

    pub fn parent_thread(&self) -> Option<&str> {
        match self {
            Self::Root => None,
            Self::Subagent { parent, .. } => Some(parent.as_str()),
            Self::Fork { source, .. } => Some(source.as_str()),
            Self::GroupMember { coordinator, .. } => Some(coordinator.as_str()),
        }
    }

    pub fn subagent_parent(&self) -> Option<&str> {
        match self {
            Self::Subagent { parent, .. } => Some(parent.as_str()),
            _ => None,
        }
    }

    pub fn fork_source(&self) -> Option<&str> {
        match self {
            Self::Fork { source, .. } => Some(source.as_str()),
            _ => None,
        }
    }

    pub fn role(&self) -> Option<&str> {
        match self {
            Self::Subagent { role, .. } => role.as_deref(),
            Self::GroupMember { role, .. } => Some(role.as_str()),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadMeta {
    pub thread_id: ThreadId,
    pub title: String,
    pub model: String,
    pub driver_binding: DriverBinding,
    pub mode: crate::permissions::Mode,
    pub workspace_id: Option<WorkspaceId>,
    #[serde(default)]
    pub lineage: ThreadLineage,
    pub audience: Audience,
    pub system_prompt_hash: [u8; 32],
    #[serde(with = "hlc")]
    pub created_hlc: HlcTimestamp,
}

pub fn encode(value: &impl Serialize) -> serde_json::Result<Bytes> {
    serde_json::to_vec(value).map(Bytes::from)
}

pub fn decode<T: DeserializeOwned>(value: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice(value)
}

pub fn thread_policies() -> MergePolicies {
    let mut policies = MergePolicies::new(MergePolicy::FencedOnly);
    for key in [META, INBOX] {
        policies.set_prefix(Bytes::from_static(key), MergePolicy::LwwHlc);
    }
    policies
}

pub fn event_key(seq: u64) -> Bytes {
    Bytes::from([EVENTS, &seq.to_be_bytes()].concat())
}

pub fn inbox_key(at: HlcTimestamp, device: DeviceId) -> Bytes {
    let key = [
        INBOX,
        &at.physical_ms.to_be_bytes(),
        &at.logical.to_be_bytes(),
        &at.node_id.to_be_bytes(),
        b"_",
        hex::encode(device.0).as_bytes(),
    ]
    .concat();
    Bytes::from(key)
}

pub fn view_key(id: &str) -> Bytes {
    named_key("v/", id)
}

pub fn artifact_key(id: &str) -> Bytes {
    named_key("a/", id)
}

pub fn working_memory_key(id: &str) -> Bytes {
    named_key("m/", id)
}

pub(crate) fn named_key(prefix: &str, id: &str) -> Bytes {
    Bytes::from(format!("{prefix}{id}"))
}

macro_rules! serde_wire_id {
    ($name:ident, $type:ident, $size:literal) => {
        pub mod $name {
            use serde::{Deserialize, Deserializer, Serializer};
            use siphon_store::$type;

            pub fn serialize<S: Serializer>(
                value: &$type,
                serializer: S,
            ) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&hex::encode(value.0))
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(
                deserializer: D,
            ) -> Result<$type, D::Error> {
                let text = String::deserialize(deserializer)?;
                let mut id = [0; $size];
                hex::decode_to_slice(&text, &mut id).map_err(serde::de::Error::custom)?;
                Ok($type(id))
            }
        }
    };
}

serde_wire_id!(device_id, DeviceId, 32);
serde_wire_id!(scope_id, ScopeId, 16);

pub mod optional_scope_id {
    use serde::{Deserialize, Deserializer, Serializer};
    use siphon_store::ScopeId;

    pub fn serialize<S: Serializer>(
        value: &Option<ScopeId>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(id) => serializer.serialize_some(&hex::encode(id.0)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<ScopeId>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| {
                let mut id = [0; 16];
                hex::decode_to_slice(&text, &mut id).map_err(serde::de::Error::custom)?;
                Ok(ScopeId(id))
            })
            .transpose()
    }
}

pub mod hlc {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use siphon_store::HlcTimestamp;

    #[derive(Serialize, Deserialize)]
    struct Timestamp {
        physical_ms: u64,
        logical: u32,
        node_id: u32,
    }

    pub fn serialize<S: Serializer>(
        value: &HlcTimestamp,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Timestamp {
            physical_ms: value.physical_ms,
            logical: value.logical,
            node_id: value.node_id,
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<HlcTimestamp, D::Error> {
        let Timestamp {
            physical_ms,
            logical,
            node_id,
        } = Timestamp::deserialize(deserializer)?;
        Ok(HlcTimestamp {
            physical_ms,
            logical,
            node_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_sort_by_sequence_and_clock() {
        assert!(event_key(255) < event_key(256));
        let earlier = HlcTimestamp {
            physical_ms: 255,
            logical: 2,
            node_id: 1,
        };
        let later = HlcTimestamp {
            physical_ms: 256,
            logical: 0,
            node_id: 1,
        };
        assert!(inbox_key(earlier, DeviceId([255; 32])) < inbox_key(later, DeviceId([0; 32])));
        assert_ne!(
            inbox_key(earlier, DeviceId([0; 32])),
            inbox_key(earlier, DeviceId([1; 32]))
        );
    }

    #[test]
    fn only_public_input_and_metadata_auto_merge() {
        let policies = thread_policies();
        for key in [META, b"meta/title", INBOX] {
            assert!(matches!(policies.policy(key), MergePolicy::LwwHlc));
        }
        for key in [
            STATE,
            VIEW_INDEX,
            ARTIFACT_INDEX,
            PROVIDER_HANDLE_CHAIN,
            HANDOFF,
            crate::advisory::ADVISORIES,
            EVENTS,
            b"script/",
            b"v/",
            b"a/",
            b"m/",
            b"\0siphon/",
        ] {
            assert!(matches!(policies.policy(key), MergePolicy::FencedOnly));
        }
    }
}
