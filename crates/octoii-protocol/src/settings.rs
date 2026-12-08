//! Authenticated Settings data and operator requests.

use serde::{Deserialize, Serialize};
use zeroize::ZeroizeOnDrop;

use crate::peer::{PeerChange, PeerReply};

use octoii_core::{
    AccessMode, HostId, HostProfile, Preferences, ProcBudget, WorkspaceId, memory::MemorySummary,
    schedule::Schedule,
};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum SettingsRequest {
    Status,
    Memory,
    SetPreference(PreferenceChange),
    StoreProviderKey {
        provider: String,
        key: ProviderKey,
    },
    CheckProvider {
        provider: String,
    },
    ReviewPeer(PeerChange),
    DecidePeer {
        id: [u8; 32],
        digest: [u8; 32],
        approved: bool,
    },
    ArchiveExpiredMemory,
    SetClientLabel(String),
    EditSchedule {
        expected: Box<Schedule>,
        edit: ScheduleEdit,
    },
}

impl std::fmt::Debug for SettingsRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status => f.write_str("Status"),
            Self::Memory => f.write_str("Memory"),
            Self::SetPreference(change) => f.debug_tuple("SetPreference").field(change).finish(),
            Self::StoreProviderKey { .. } => f.write_str("StoreProviderKey([redacted])"),
            Self::CheckProvider { provider } => {
                f.debug_tuple("CheckProvider").field(provider).finish()
            }
            Self::ReviewPeer(_) => f.write_str("ReviewPeer([redacted])"),
            Self::DecidePeer { .. } => f.write_str("DecidePeer([redacted])"),
            Self::ArchiveExpiredMemory => f.write_str("ArchiveExpiredMemory"),
            Self::SetClientLabel(label) => f.debug_tuple("SetClientLabel").field(label).finish(),
            Self::EditSchedule { expected, edit } => f
                .debug_tuple("EditSchedule")
                .field(&expected.id)
                .field(edit)
                .finish(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScheduleEdit {
    SetEnabled(bool),
    Run,
}

impl SettingsRequest {
    pub fn is_projection(&self) -> bool {
        matches!(self, Self::Status | Self::Memory)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PreferenceChange {
    DefaultModel(Option<String>),
    DefaultProcBudget(ProcBudget),
    RequireBiometrics(bool),
}

impl PreferenceChange {
    pub fn apply(self, preferences: &mut Preferences) {
        match self {
            Self::DefaultModel(model) => preferences.default_model = model,
            Self::DefaultProcBudget(budget) => preferences.default_proc_budget = budget,
            Self::RequireBiometrics(required) => preferences.security.require_biometrics = required,
        }
    }
}

/// The wire carries the actual key to the authenticated resident on a local socket.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(transparent)]
pub struct ProviderKey(pub String);

impl AsRef<[u8]> for ProviderKey {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl std::fmt::Debug for ProviderKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum SettingsReply {
    Status(SettingsStatus),
    Memory(Vec<MemorySummary>),
    Preferences(Preferences),
    ProviderReachable,
    Review(OperatorReview),
    Peer {
        reply: PeerReply,
        expires_at_ms: Option<u64>,
    },
    ArchivedMemory(u32),
    Ack,
}

impl std::fmt::Debug for SettingsReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(value) => f.debug_tuple("Status").field(value).finish(),
            Self::Memory(value) => f.debug_tuple("Memory").field(value).finish(),
            Self::Preferences(value) => f.debug_tuple("Preferences").field(value).finish(),
            Self::ProviderReachable => f.write_str("ProviderReachable"),
            Self::Review(_) => f.write_str("Review([redacted])"),
            Self::Peer { .. } => f.write_str("Peer([redacted])"),
            Self::ArchivedMemory(count) => f.debug_tuple("ArchivedMemory").field(count).finish(),
            Self::Ack => f.write_str("Ack"),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct OperatorReview {
    pub id: [u8; 32],
    pub digest: [u8; 32],
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SettingsStatus {
    pub version: String,
    pub uptime_secs: u64,
    pub active_procs: u32,
    pub can_write: bool,
    pub client_label: Option<String>,
    pub can_edit_client_label: bool,
    pub mesh: Option<MeshSettings>,
    pub peers: Option<Vec<PeerSettings>>,
    pub providers: Vec<ProviderSettings>,
    pub models: Vec<ModelProfile>,
    pub script_generation: Option<ScriptGeneration>,
    pub profiles: Option<Vec<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MeshSettings {
    pub lan_discovery: bool,
    pub tailnet_bound: bool,
    pub allow_relay: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerSettings {
    pub profile: HostProfile,
    pub ceilings: Vec<(WorkspaceId, String, AccessMode)>,
    pub upgrade_available: bool,
    pub path: Option<PeerPath>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PeerRoute {
    Direct,
    Ice,
    Relay,
    Custom,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerPath {
    pub route: PeerRoute,
    pub rtt_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderSettings {
    pub id: String,
    pub label: String,
    pub detail: String,
    pub key_configured: Option<bool>,
    pub can_check: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub reference: String,
    pub label: String,
    pub efforts: Vec<ReasoningEffort>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScriptGeneration {
    pub digest: [u8; 32],
    pub approved_at_ms: u64,
    pub applied: bool,
}

/// Short-lived desktop review binds one daemon and the exact reviewed text.
pub fn review_digest(host: HostId, id: &[u8; 32], text: &str) -> [u8; 32] {
    let mut hash = blake3::Hasher::new_derive_key("octoii/v1/native-settings-review");
    hash.update(&host.0);
    hash.update(id);
    hash.update(text.as_bytes());
    *hash.finalize().as_bytes()
}

/// The reasoning levels shared by settings and window operations.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelSelection {
    pub reference: String,
    pub effort: Option<ReasoningEffort>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub selected: ModelSelection,
    pub choices: Vec<ModelProfile>,
    pub context_percent: Option<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_keys_guarantee_zeroizing_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<ProviderKey>();
    }
}
