use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use octoii_ai::vocabulary::ReasoningEffort;
use serde::{Deserialize, Serialize};
use siphon_db::{MergePolicies, MergePolicy};
use siphon_store::{DeviceId, HlcTimestamp, ScopeId};

use crate::schema::{
    ThreadId, ViewId, WorkspaceId, device_id, hlc, named_key, optional_scope_id, scope_id,
};

pub const GRANTS: &[u8] = b"grant/";

pub fn grant_key(project_id: &str) -> Bytes {
    named_key("grant/", project_id)
}

pub const THREADS: &[u8] = b"t/";
pub const WORKSPACES: &[u8] = b"w/";
pub const DEVICES: &[u8] = b"d/";
pub const PROVIDERS: &[u8] = b"cfg/providers/";
pub const MCP: &[u8] = b"cfg/mcp/";
pub const PREFS: &[u8] = b"cfg/prefs";
pub const SECRETS: &[u8] = b"secret/";
pub const DEFAULT_MODEL: &str = "openai/gpt-6.1-sol";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Idle,
    Running,
    WaitingApproval,
    Dormant,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub id: ThreadId,
    #[serde(with = "scope_id")]
    pub scope_id: ScopeId,
    pub title: String,
    pub pinned: bool,
    pub archived: bool,
    pub status: ThreadStatus,
    pub workspace_id: Option<WorkspaceId>,
    #[serde(default)]
    pub parent_thread_id: Option<ThreadId>,
    #[serde(default)]
    pub active_watch_count: usize,
    #[serde(default)]
    pub completed_turn: Option<u64>,
    pub active_view_id: Option<ViewId>,
    #[serde(with = "hlc")]
    pub updated_hlc: HlcTimestamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSpec {
    pub id: WorkspaceId,
    pub name: String,
    pub root_path: String,
    #[serde(with = "device_id")]
    pub host_device_id: DeviceId,
    #[serde(with = "optional_scope_id")]
    pub sync_scope_id: Option<ScopeId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceCapability {
    Sandbox,
    Browser,
    AlwaysOn,
    Mobile,
    LinuxSandbox,
    Gpu,
    CloudEdge,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeviceProfile {
    #[serde(with = "device_id")]
    pub id: DeviceId,
    pub name: String,
    pub os: String,
    pub capabilities: BTreeSet<DeviceCapability>,
    #[serde(default)]
    pub relays: Vec<String>,
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    #[serde(with = "hlc")]
    pub last_seen_hlc: HlcTimestamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub endpoint: String,
    pub secret: String,
    pub protocol: ProviderProtocol,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    Responses,
    #[serde(rename = "chat_completions")]
    OpenAiCompatible,
    Ollama,
    Anthropic,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct McpConfig {
    pub transport: McpTransport,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransport {
    Stdio {
        program: String,
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        endpoint: String,
        bearer_secret: Option<String>,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Preferences {
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_reasoning: Option<ReasoningEffort>,
    pub browser_cdp_endpoint: Option<String>,
}

impl Preferences {
    pub fn model(&self) -> &str {
        self.default_model.as_deref().unwrap_or(DEFAULT_MODEL)
    }

    pub fn reasoning_for(&self, model: &str) -> Option<ReasoningEffort> {
        self.default_reasoning.filter(|_| self.model() == model)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct SecretRecord {
    pub value: String,
    #[serde(with = "hlc")]
    pub updated_hlc: HlcTimestamp,
}

pub fn catalog_scope_id(authority: DeviceId) -> ScopeId {
    personal_scope_id("Octoii v2 catalog scope", authority)
}

pub(crate) fn personal_scope_id(domain: &str, authority: DeviceId) -> ScopeId {
    let derived = blake3::derive_key(domain, &authority.0);
    ScopeId(*derived.first_chunk().expect("BLAKE3 output is 32 bytes"))
}

pub fn catalog_policies() -> MergePolicies {
    MergePolicies::new(MergePolicy::LwwHlc)
}

pub fn thread_key(id: &str) -> Bytes {
    named_key("t/", id)
}

pub fn workspace_key(id: &str) -> Bytes {
    named_key("w/", id)
}

pub fn device_key(id: DeviceId) -> Bytes {
    named_key("d/", &hex::encode(id.0))
}

pub fn provider_key(name: &str) -> Bytes {
    named_key("cfg/providers/", name)
}

pub fn mcp_key(name: &str) -> Bytes {
    named_key("cfg/mcp/", name)
}

pub fn valid_mcp_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub fn secret_key(name: &str) -> Bytes {
    named_key("secret/", name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{decode, encode};

    #[test]
    fn device_records_and_keys_use_canonical_hex() {
        let profile = DeviceProfile {
            id: DeviceId([0x7b; 32]),
            name: "Mac".into(),
            os: "macos".into(),
            capabilities: BTreeSet::from([DeviceCapability::Sandbox]),
            relays: vec!["https://relay.example.invalid".into()],
            direct_addrs: vec!["127.0.0.1:4201".into()],
            last_seen_hlc: HlcTimestamp::default(),
        };
        assert_eq!(&device_key(profile.id)[2..], b"7b".repeat(32));
        assert_eq!(
            decode::<DeviceProfile>(&encode(&profile).unwrap()).unwrap(),
            profile
        );
    }

    #[test]
    fn mcp_server_names_fit_one_tool_namespace_segment() {
        assert!(valid_mcp_server_name("My_server-42"));
        assert!(valid_mcp_server_name(&"m".repeat(128)));
        for name in ["", "server.name", "a/b", "a b", "工具"] {
            assert!(!valid_mcp_server_name(name));
        }
        assert!(!valid_mcp_server_name(&"m".repeat(129)));
    }

    #[test]
    fn mcp_stdio_environment_defaults_to_empty() {
        let config = decode::<McpConfig>(
            br#"{"transport":{"type":"stdio","program":"/mcp","args":["--stdio"]}}"#,
        )
        .unwrap();
        assert_eq!(
            config.transport,
            McpTransport::Stdio {
                program: "/mcp".into(),
                args: vec!["--stdio".into()],
                env: BTreeMap::new(),
            },
        );
    }
}
