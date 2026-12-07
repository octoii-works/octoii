use std::fmt;

use octoii_client::rpc::ModelChoice;
use octoii_core::{
    AccessMode, HostId, HostProfile, Preferences, ProcBudget, WorkspaceId,
    memory::{MemoryNote, MemoryScope, MemorySummary},
    schedule::{ScheduleId, ScheduleView},
};

use crate::{design::appearance::ClientAppearancePrefs, model::BindingSource};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SettingsPage {
    #[default]
    Daemon,
    General,
    RemoteHosts,
    Providers,
    Interface,
    Themes,
    Terminal,
    Shortcuts,
    Memory,
    Security,
}

impl SettingsPage {
    pub const ALL: [Self; 10] = [
        Self::Daemon,
        Self::General,
        Self::RemoteHosts,
        Self::Providers,
        Self::Interface,
        Self::Themes,
        Self::Terminal,
        Self::Shortcuts,
        Self::Memory,
        Self::Security,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::General => "general",
            Self::RemoteHosts => "remote-hosts",
            Self::Providers => "providers",
            Self::Interface => "interface",
            Self::Themes => "themes",
            Self::Terminal => "terminal",
            Self::Shortcuts => "shortcuts",
            Self::Memory => "memory",
            Self::Security => "security",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Daemon => "Octoii Daemon",
            Self::General => "General",
            Self::RemoteHosts => "Remote Hosts",
            Self::Providers => "Providers & Models",
            Self::Interface => "Interface",
            Self::Themes => "Themes",
            Self::Terminal => "Terminal",
            Self::Shortcuts => "Shortcuts & Scripts",
            Self::Memory => "Memory & Schedules",
            Self::Security => "Security & Approvals",
        }
    }
}

impl fmt::Display for SettingsPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SettingsAction {
    Refresh,
    StartDaemon,
    UnlockDaemon,
    RestartDaemon,
    StopDaemon,
    CheckForUpdates,
    SetClientLabel(String),
    SetCliAccess(bool),
    SetRestoreSession(bool),
    SetLaunchAtLogin(bool),
    ChooseWorkspaceRoot,
    SetDetachPrompt(bool),
    AddRemoteHost,
    StartMobilePairing,
    CopyHostInstall,
    UpgradeHost(HostId),
    RevokeHost(HostId),
    SetAllowRelay(bool),
    SetSshAgent(SshAgentSource),
    SetHostCeiling(HostId, WorkspaceId, AccessMode),
    SetDefaultModel(Option<String>),
    SetDefaultProcBudget(ProcBudget),
    SetBiometrics(bool),
    /// The host opens its protected credential editor for the provider ID.
    WriteProviderKey(String),
    CheckProvider(String),
    Appearance(Box<ClientAppearancePrefs>),
    ImportTheme,
    CheckAndReloadScripts,
    SetShortcut {
        action: String,
        chord: String,
    },
    OpenMemory(MemoryScope, String),
    CleanMemory,
    SetScheduleEnabled(ScheduleId, bool),
    RunSchedule(ScheduleId),
}

/// Host-projected capability flags for the active connection and platform.
/// A missing read and a known false, empty, or disabled setting are distinct.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SettingsCapabilities {
    pub check_updates: bool,
    pub edit_client_label: bool,
    pub edit_cli_access: bool,
    pub edit_startup: bool,
    pub edit_launch_at_login: bool,
    pub choose_workspace_root: bool,
    pub edit_detach_prompt: bool,
    pub daemon_lifecycle: bool,
    pub unlock_daemon: bool,
    pub add_remote_host: bool,
    pub mobile_pairing: bool,
    pub copy_host_install: bool,
    pub relay_policy: bool,
    pub ssh_agent: bool,
    pub edit_preferences: bool,
    pub write_provider_keys: bool,
    pub reload_scripts: bool,
    pub edit_shortcuts: bool,
    pub clean_memory: bool,
    pub edit_schedules: bool,
    pub import_theme: bool,
}

#[derive(Clone, Default, PartialEq)]
pub struct SettingsSnapshot {
    pub appearance: ClientAppearancePrefs,
    pub daemon: DaemonSettings,
    pub general: GeneralSettings,
    pub capabilities: SettingsCapabilities,
    pub hosts: Option<Vec<HostSettings>>,
    pub allow_relay: Option<bool>,
    pub ssh_agent: Option<SshAgentSource>,
    pub providers: Option<Vec<ProviderSettings>>,
    pub models: Vec<ModelChoice>,
    pub preferences: Option<Preferences>,
    pub shortcuts: Vec<ShortcutSettings>,
    pub scripts: Option<ScriptSettings>,
    pub profiles: Option<Vec<String>>,
    pub memory: Option<Vec<MemorySummary>>,
    pub memory_note: Option<MemoryNote>,
    pub schedules: Option<Vec<ScheduleView>>,
    pub system_scheme: Option<octara::prelude::ColorScheme>,
    pub notice: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DaemonState {
    #[default]
    Unavailable,
    Running,
    Locked,
    Stopped,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DaemonSettings {
    pub state: DaemonState,
    pub version: Option<String>,
    pub uptime_secs: Option<u64>,
    pub active_procs: Option<usize>,
    pub protocol: Option<String>,
    pub listener: Option<String>,
    pub lan: Option<String>,
    pub tailnet: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GeneralSettings {
    pub app_version: Option<String>,
    pub client_label: Option<String>,
    pub cli_allowed: Option<bool>,
    pub restore_session: Option<bool>,
    pub launch_at_login: Option<bool>,
    pub workspace_root: Option<String>,
    pub detach_prompt: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostSettings {
    pub profile: HostProfile,
    pub ceilings: Vec<HostCeiling>,
    pub connectivity: Option<String>,
    pub can_upgrade: bool,
    pub can_revoke: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostCeiling {
    pub workspace: WorkspaceId,
    pub label: String,
    pub ceiling: AccessMode,
    pub editable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SshAgentSource {
    System,
    Disabled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderSettings {
    pub id: String,
    pub label: String,
    pub detail: String,
    pub credential_configured: Option<bool>,
    pub can_check: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShortcutSettings {
    pub action: String,
    pub title: String,
    pub chord: Option<String>,
    pub source: BindingSource,
    pub conflict: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptSettings {
    pub status: String,
    pub diagnostics: Vec<String>,
}
