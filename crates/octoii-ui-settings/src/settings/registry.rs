//! The settings shown by the workbench and the terms that locate them.

use octara_icons as icons;
use octoii_ui_core::SettingsPage;

pub(super) fn spec(page: SettingsPage) -> &'static SectionSpec {
    SECTIONS
        .iter()
        .find(|spec| spec.section == page)
        .expect("each settings page has a registry entry")
}

pub(super) struct SectionSpec {
    pub section: SettingsPage,
    pub label: &'static str,
    pub id: &'static str,
    pub icon: icons::PhosphorIcon,
    pub settings: &'static [Setting],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Control {
    AppearanceMode,
    InterfaceStyle,
    GlassPanes,
    TranscriptDensity,
    CopyOnSelect,
    Font,
    UiFontSize,
    ContentFontSize,
    CodeFontSize,
    ReduceMotion,
    CodeFont,
    ResetAppearance,
    Keybindings,
    ProviderDiagnostics,
    DefaultModel,
    Credentials,
    Accounts,
    Skills,
    Mcp,
    Workspaces,
    WorkspaceMarkers,
    Devices,
    LaunchAtLogin,
    Daemon,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Setting {
    pub control: Control,
    pub id: &'static str,
    pub name: &'static str,
    aliases: &'static [&'static str],
    pub help: &'static str,
}

impl Setting {
    const fn new(
        control: Control,
        id: &'static str,
        name: &'static str,
        aliases: &'static [&'static str],
        help: &'static str,
    ) -> Self {
        Self {
            control,
            id,
            name,
            aliases,
            help,
        }
    }
}

use Control::*;

pub(super) const SECTIONS: &[SectionSpec] = &[
    SectionSpec {
        section: SettingsPage::General,
        label: "General",
        id: "settings-general",
        icon: icons::SLIDERS_HORIZONTAL,
        settings: &[
            Setting::new(
                AppearanceMode,
                "setting-appearance-mode",
                "Appearance mode",
                &["light mode", "dark mode", "system theme"],
                "Follow your system or choose Light or Dark",
            ),
            Setting::new(
                InterfaceStyle,
                "setting-interface-style",
                "Interface style",
                &["vibrancy", "translucent", "glass", "classic", "opaque"],
                "Choose native macOS Glass vibrancy or opaque Classic chrome",
            ),
            Setting::new(
                GlassPanes,
                "setting-glass-panes",
                "Glass panes",
                &["vibrancy", "translucent", "panes", "glass"],
                "Let window vibrancy breathe through tiled panes in Glass mode",
            ),
            Setting::new(
                TranscriptDensity,
                "setting-transcript-density",
                "Transcript density",
                &["comfortable", "compact", "spacing", "density"],
                "Choose Comfortable or Compact reading density",
            ),
            Setting::new(
                CopyOnSelect,
                "setting-copy-on-select",
                "Copy on select",
                &["selection", "clipboard", "auto copy"],
                "Automatically copy selected transcript text",
            ),
            Setting::new(
                Font,
                "setting-font",
                "Font",
                &["UI font", "typeface"],
                "Set the font for menus and controls",
            ),
            Setting::new(
                UiFontSize,
                "setting-ui-font-size",
                "UI font size",
                &["interface text size"],
                "Adjust the base size for menus and controls",
            ),
            Setting::new(
                ContentFontSize,
                "setting-content-font-size",
                "Content font size",
                &["transcript text size"],
                "Adjust the base size for messages and pages",
            ),
            Setting::new(
                CodeFont,
                "setting-code-font",
                "Code font",
                &["monospace"],
                "Set the font for code",
            ),
            Setting::new(
                CodeFontSize,
                "setting-code-font-size",
                "Code font size",
                &["monospace size"],
                "Adjust the base size for code across chats and diffs",
            ),
            Setting::new(
                ReduceMotion,
                "setting-reduce-motion",
                "Reduce motion",
                &["animations"],
                "Reduce animations or match your system",
            ),
            Setting::new(
                ResetAppearance,
                "setting-reset-appearance",
                "Reset appearance",
                &["reset theme", "reset to default"],
                "Restore the default appearance settings",
            ),
            Setting::new(
                LaunchAtLogin,
                "setting-launch-at-login",
                "Launch app at login",
                &["desktop startup"],
                "Open the desktop app when you sign in",
            ),
            Setting::new(
                Keybindings,
                "setting-keybindings",
                "Keyboard shortcuts",
                &["hotkeys"],
                "Open the command palette, send a message, or focus the composer",
            ),
        ],
    },
    SectionSpec {
        section: SettingsPage::Models,
        label: "Models & Harnesses",
        id: "settings-models",
        icon: icons::SPARKLE,
        settings: &[Setting::new(
            DefaultModel,
            "setting-default-model",
            "Model identifier",
            &["default model", "provider model", "harness model"],
            "Choose the provider and model for the composer",
        )],
    },
    SectionSpec {
        section: SettingsPage::Accounts,
        label: "Accounts",
        id: "settings-accounts",
        icon: icons::USERS,
        settings: &[
            Setting::new(
                Accounts,
                "setting-accounts",
                "Provider accounts",
                &["System Default", "CLI login", "harness profile"],
                "View local CLI login and the registered Harness accounts for a host",
            ),
            Setting::new(
                ProviderDiagnostics,
                "setting-provider-diagnostics",
                "Provider diagnostics",
                &["status", "health", "connection diagnostics"],
                "Inspect the runtime and its bundled model catalogue",
            ),
            Setting::new(
                Daemon,
                "setting-daemon",
                "Background service",
                &["LaunchAgent", "PID", "sync", "daemon"],
                "Manage the resident daemon and sync",
            ),
        ],
    },
    SectionSpec {
        section: SettingsPage::Workspaces,
        label: "Workspaces",
        id: "settings-workspaces",
        icon: icons::FOLDER,
        settings: &[
            Setting::new(
                Workspaces,
                "setting-workspace",
                "Workspace directories",
                &["register workspace", "directory", "relay"],
                "Register a project folder or configure remote workspace addresses",
            ),
            Setting::new(
                WorkspaceMarkers,
                "setting-workspace-markers",
                "Workspace markers",
                &["workspace emoji", "workspace color", "terminal color"],
                "Choose an emoji and muted color for a workspace",
            ),
            Setting::new(
                Devices,
                "setting-devices",
                "Paired devices",
                &["device enrollment", "grant", "peer", "revoke"],
                "Pair, sync, or revoke devices",
            ),
        ],
    },
    SectionSpec {
        section: SettingsPage::Extensions,
        label: "Extensions",
        id: "settings-extensions",
        icon: icons::PUZZLE_PIECE,
        settings: &[
            Setting::new(
                Skills,
                "setting-skills",
                "Skills",
                &["memory", "reusable instructions"],
                "Manage saved instructions",
            ),
            Setting::new(
                Mcp,
                "setting-mcp",
                "MCP servers",
                &["model context protocol", "stdio", "http"],
                "Configure MCP connections and check their tools",
            ),
        ],
    },
    SectionSpec {
        section: SettingsPage::Secrets,
        label: "Secrets",
        id: "settings-secrets",
        icon: icons::KEY,
        settings: &[Setting::new(
            Credentials,
            "setting-credentials",
            "Credentials",
            &["API key", "secret", "vault"],
            "Manage references to credentials in the high-sensitivity vault",
        )],
    },
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Hit {
    pub section: SettingsPage,
    pub setting: &'static Setting,
}

fn rank(query: &str, section: &SectionSpec, setting: &Setting) -> Option<(u8, usize)> {
    let name = setting.name.to_lowercase();
    if name == query {
        return Some((0, 0));
    }
    let aliases: Vec<_> = setting
        .aliases
        .iter()
        .map(|alias| alias.to_lowercase())
        .collect();
    if aliases.iter().any(|alias| alias == query) {
        return Some((1, 0));
    }
    let section = section.label.to_lowercase();
    let help = setting.help.to_lowercase();
    query
        .split_whitespace()
        .try_fold((0, 0), |(weakest, total), word| {
            let quality = if name.contains(word) {
                2
            } else if aliases.iter().any(|alias| alias.contains(word)) {
                3
            } else if section.contains(word) {
                4
            } else if help.contains(word) {
                5
            } else {
                return None;
            };
            Some((weakest.max(quality), total + usize::from(quality)))
        })
}

pub(super) fn search(input: &str) -> Vec<Hit> {
    let query = input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for section in SECTIONS {
        for setting in section.settings {
            if let Some(rank) = rank(&query, section, setting) {
                matches.push((
                    rank,
                    Hit {
                        section: section.section,
                        setting,
                    },
                ));
            }
        }
    }
    matches.sort_by_key(|(rank, _)| *rank);
    matches.into_iter().map(|(_, hit)| hit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn exact_name_beats_alias_and_section_matches() {
        assert_eq!(search("  Code FONt ")[0].setting.control, CodeFont);
        assert_eq!(search("MCP servers")[0].setting.control, Mcp);
        assert_eq!(search("model")[0].setting.control, DefaultModel);
    }

    #[test]
    fn search_supports_multiple_terms_and_empty_filters() {
        assert_eq!(search("messages font")[0].setting.control, ContentFontSize);
        assert_eq!(search("CLI login")[0].setting.control, Accounts);
        assert!(search(" \t ").is_empty());
        assert!(search("missing local result").is_empty());
    }

    #[test]
    fn settings_have_distinct_focus_targets() {
        let mut ids = BTreeSet::new();
        for section in SECTIONS {
            assert!(ids.insert(section.id));
            for setting in section.settings {
                assert!(ids.insert(setting.id));
            }
        }
    }
}
