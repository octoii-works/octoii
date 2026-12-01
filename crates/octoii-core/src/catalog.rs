use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use octoii_ai::vocabulary::ReasoningEffort;
use serde::{Deserialize, Deserializer, Serialize, de};
use siphon_db::{MergePolicies, MergePolicy};
use siphon_store::{DeviceId, HlcTimestamp, ScopeId};

use crate::{
    advisory::ADVISORIES,
    driver::HarnessInstanceRef,
    schema::{ThreadId, ThreadLineage, ViewId, WorkspaceId, device_id, hlc, named_key, scope_id},
};

pub const GRANTS: &[u8] = b"grant/";

pub fn grant_key(project_id: &str) -> Bytes {
    named_key("grant/", project_id)
}

pub const THREADS: &[u8] = b"t/";
pub const WORKSPACES: &[u8] = b"w/";
pub const DEVICES: &[u8] = b"d/";
pub const HARNESS_INSTANCES: &[u8] = b"harness/";
pub const PROVIDERS: &[u8] = b"cfg/providers/";
pub const MCP: &[u8] = b"cfg/mcp/";
pub const PREFS: &[u8] = b"cfg/prefs";
pub const DEFAULT_MODEL: &str = "openai/gpt-6.1-sol";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Idle,
    Running,
    WaitingApproval,
    Dormant,
    Failed,
}

pub const SUMMARY_EXCERPT_MAX_CHARS: usize = 1_000;

pub fn bounded_excerpt(text: &str, max_chars: usize) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return None;
    }
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        Some(format!("{prefix}…"))
    } else {
        Some(prefix)
    }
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
    pub lineage: ThreadLineage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_label: Option<String>,
    #[serde(default)]
    pub active_watch_count: usize,
    #[serde(default)]
    pub completed_turn: Option<u64>,
    pub active_view_id: Option<ViewId>,
    #[serde(with = "hlc")]
    pub updated_hlc: HlcTimestamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSpec {
    pub id: WorkspaceId,
    pub name: String,
    #[serde(default, skip_serializing_if = "WorkspaceMarker::is_empty")]
    pub marker: WorkspaceMarker,
    #[serde(with = "checkout_map")]
    pub host_bindings: BTreeMap<DeviceId, HostCheckout>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracked_folders: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scripts: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceColor {
    Rose,
    Amber,
    Olive,
    Sage,
    Teal,
    Blue,
    Violet,
    Slate,
}

impl WorkspaceColor {
    pub const ALL: [Self; 8] = [
        Self::Rose,
        Self::Amber,
        Self::Olive,
        Self::Sage,
        Self::Teal,
        Self::Blue,
        Self::Violet,
        Self::Slate,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Rose => "Rose",
            Self::Amber => "Amber",
            Self::Olive => "Olive",
            Self::Sage => "Sage",
            Self::Teal => "Teal",
            Self::Blue => "Blue",
            Self::Violet => "Violet",
            Self::Slate => "Slate",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("Enter a single emoji or leave it blank")]
pub struct InvalidWorkspaceEmoji;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMarker {
    #[serde(default, deserialize_with = "deserialize_emoji")]
    emoji: Option<String>,
    #[serde(default)]
    pub color: Option<WorkspaceColor>,
}

impl WorkspaceMarker {
    pub fn new(emoji: &str, color: Option<WorkspaceColor>) -> Result<Self, InvalidWorkspaceEmoji> {
        let emoji = emoji.trim();
        let emoji = if emoji.is_empty() {
            None
        } else {
            Some(
                emojis::get(emoji)
                    .ok_or(InvalidWorkspaceEmoji)?
                    .as_str()
                    .to_owned(),
            )
        };
        Ok(Self { emoji, color })
    }

    pub fn emoji(&self) -> Option<&str> {
        self.emoji.as_deref()
    }

    pub fn is_empty(&self) -> bool {
        self.emoji.is_none() && self.color.is_none()
    }
}

fn deserialize_emoji<'de, D: Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(input)?;
    WorkspaceMarker::new(value.as_deref().unwrap_or_default(), None)
        .map(|marker| marker.emoji)
        .map_err(de::Error::custom)
}

impl WorkspaceSpec {
    pub fn checkout(&self, host: DeviceId) -> Option<&HostCheckout> {
        self.host_bindings
            .get(&host)
            .filter(|checkout| checkout.state == CheckoutState::Ready)
    }

    /// Use the local checkout if present. Remote execution requires a single
    /// eligible target until the caller selects a specific host.
    pub fn select_checkout(&self, local: DeviceId) -> Option<(DeviceId, &HostCheckout)> {
        if let Some(checkout) = self.checkout(local) {
            return Some((local, checkout));
        }
        let mut ready = self
            .host_bindings
            .iter()
            .filter(|(_, checkout)| checkout.state == CheckoutState::Ready);
        let (&host, checkout) = ready.next()?;
        ready.next().is_none().then_some((host, checkout))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostCheckout {
    pub root_path: String,
    pub git_common_id: Option<String>,
    pub state: CheckoutState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutState {
    Ready,
    Unavailable,
}

mod checkout_map {
    use serde::{Deserializer, Serializer};

    use super::*;

    #[derive(Clone, Copy, Ord, PartialOrd, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(transparent)]
    struct Key(#[serde(with = "device_id")] DeviceId);

    pub(super) fn serialize<S: Serializer>(
        bindings: &BTreeMap<DeviceId, HostCheckout>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            bindings
                .iter()
                .map(|(&host, checkout)| (Key(host), checkout)),
        )
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<DeviceId, HostCheckout>, D::Error> {
        Ok(BTreeMap::<Key, HostCheckout>::deserialize(deserializer)?
            .into_iter()
            .map(|(Key(host), checkout)| (host, checkout))
            .collect())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessInstanceDescriptor {
    pub identity: HarnessInstanceRef,
    pub name: String,
    pub notes: String,
    pub capabilities: BTreeSet<HarnessCapability>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessCapability {
    Resume,
    Steer,
    Fork,
    InSessionModelSwitch,
    ApprovalRequests,
    Questions,
    StepLists,
    Exploration,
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

pub fn catalog_scope_id(authority: DeviceId) -> ScopeId {
    personal_scope_id("Octoii v2 catalog scope", authority)
}

pub(crate) fn personal_scope_id(domain: &str, authority: DeviceId) -> ScopeId {
    let derived = blake3::derive_key(domain, &authority.0);
    ScopeId(*derived.first_chunk().expect("BLAKE3 output is 32 bytes"))
}

pub fn catalog_policies() -> MergePolicies {
    let mut policies = MergePolicies::new(MergePolicy::LwwHlc);
    for prefix in [WORKSPACES, ADVISORIES] {
        policies.set_prefix(Bytes::from_static(prefix), MergePolicy::FencedOnly);
    }
    policies
}

pub fn thread_key(id: &str) -> Bytes {
    named_key("t/", id)
}

pub fn workspace_key(id: &str) -> Bytes {
    named_key("w/", id)
}

pub fn harness_instance_key(instance: &HarnessInstanceRef) -> Bytes {
    named_key(
        "harness/",
        &format!(
            "{}/{}/{}",
            hex::encode(instance.host.0),
            instance.driver.as_str(),
            hex::encode(instance.instance_id.as_bytes())
        ),
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::HarnessDriverKind;
    use crate::schema::{decode, encode};

    #[test]
    fn workspace_bindings_round_trip_and_reject_ambiguous_remote_routing() {
        let local = DeviceId([1; 32]);
        let peer = DeviceId([2; 32]);
        let primary = HostCheckout {
            root_path: "/work/project".into(),
            git_common_id: Some("git-id".into()),
            state: CheckoutState::Ready,
        };
        let secondary = HostCheckout {
            root_path: "/projects/test".into(),
            ..primary.clone()
        };
        let mut project = WorkspaceSpec {
            id: "project".into(),
            name: "Project".into(),
            marker: WorkspaceMarker::default(),
            host_bindings: BTreeMap::from([(local, primary), (peer, secondary)]),
            tracked_folders: Vec::new(),
            default_profile: None,
            scripts: BTreeMap::new(),
        };
        let encoded = encode(&project).unwrap();
        let value: serde_json::Value = decode(&encoded).unwrap();
        assert!(value.get("marker").is_none());
        assert_eq!(
            value["host_bindings"][hex::encode(local.0)]["state"],
            "ready"
        );
        assert_eq!(decode::<WorkspaceSpec>(&encoded).unwrap(), project);
        assert_eq!(project.select_checkout(local).unwrap().0, local);
        assert_eq!(project.select_checkout(DeviceId([3; 32])), None);
        project.host_bindings.get_mut(&local).unwrap().state = CheckoutState::Unavailable;
        assert_eq!(project.select_checkout(local).unwrap().0, peer);
    }

    #[test]
    fn workspace_markers_validate_and_normalize_emoji_in_memory_and_on_wire() {
        let marker = WorkspaceMarker::new("  🏳️‍🌈 ", Some(WorkspaceColor::Teal)).unwrap();
        assert_eq!(marker.emoji(), Some("🏳️‍🌈"));
        assert_eq!(
            decode::<WorkspaceMarker>(&encode(&marker).unwrap()).unwrap(),
            marker
        );
        assert!(WorkspaceMarker::new("", None).unwrap().is_empty());
        for invalid in ["x", "🚀🌎", "\nfoo", "✨\u{202e}"] {
            assert_eq!(
                WorkspaceMarker::new(invalid, None),
                Err(InvalidWorkspaceEmoji)
            );
            assert!(
                serde_json::from_value::<WorkspaceMarker>(serde_json::json!({
                    "emoji": invalid
                }))
                .is_err()
            );
        }
        assert!(
            serde_json::from_value::<WorkspaceMarker>(serde_json::json!({
                "color": "#FF0000"
            }))
            .is_err()
        );
    }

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
    fn harness_catalog_items_are_host_scoped_and_reject_private_profile_fields() {
        let descriptor = HarnessInstanceDescriptor {
            identity: HarnessInstanceRef {
                driver: HarnessDriverKind::Claude,
                host: DeviceId([1; 32]),
                instance_id: "work".into(),
            },
            name: "Claude work".into(),
            notes: "Use for review.".into(),
            capabilities: BTreeSet::from([HarnessCapability::Resume]),
        };
        let key = harness_instance_key(&descriptor.identity);
        assert!(key.starts_with(HARNESS_INSTANCES));
        assert_ne!(
            key,
            harness_instance_key(&HarnessInstanceRef {
                host: DeviceId([2; 32]),
                ..descriptor.identity.clone()
            })
        );
        let mut wire = serde_json::to_value(&descriptor).unwrap();
        assert_eq!(
            serde_json::from_value::<HarnessInstanceDescriptor>(wire.clone()).unwrap(),
            descriptor
        );
        wire["profile_dir"] = serde_json::json!("/private/work");
        assert!(serde_json::from_value::<HarnessInstanceDescriptor>(wire).is_err());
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
