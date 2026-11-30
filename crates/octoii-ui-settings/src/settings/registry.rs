//! The settings shown by the workbench and the terms that locate them.

use std::fmt;

use octara_icons as icons;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Scope {
    App,
    Host,
}

impl Scope {
    pub(super) const ALL: [Self; 2] = [Self::App, Self::Host];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::App => "App",
            Self::Host => "Host",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Section {
    Appearance,
    Keybindings,
    Models,
    Accounts,
    Integrations,
    Workspaces,
    Daemon,
}

impl fmt::Display for Section {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.spec().id)
    }
}

impl Section {
    pub(super) fn spec(self) -> &'static SectionSpec {
        SECTIONS
            .iter()
            .find(|spec| spec.section == self)
            .expect("each settings section has a registry entry")
    }
}

pub(super) struct SectionSpec {
    pub section: Section,
    pub scope: Scope,
    pub label: &'static str,
    pub id: &'static str,
    pub icon: icons::LucideIcon,
    pub settings: &'static [Setting],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Control {
    AppearanceMode,
    Theme,
    Accent,
    Background,
    Foreground,
    Font,
    Density,
    UiFontSize,
    ContentFontSize,
    CodeFontSize,
    ReduceMotion,
    SeparateModes,
    CodeFont,
    OpaqueWindows,
    Contrast,
    FullWidthPages,
    DiffMarkers,
    ResetAppearance,
    Keybindings,
    ProviderDiagnostics,
    DefaultModel,
    Credentials,
    Accounts,
    Skills,
    Mcp,
    Workspaces,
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
    pub advanced: bool,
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
            advanced: false,
        }
    }

    const fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }
}

use Control::*;

pub(super) const SECTIONS: &[SectionSpec] = &[
    SectionSpec {
        section: Section::Appearance,
        scope: Scope::App,
        label: "Appearance",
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
                Theme,
                "setting-theme",
                "Theme",
                &["preset", "theme import", "theme export", "copy theme"],
                "Start with a preset, then adjust its colors and fonts",
            ),
            Setting::new(
                Accent,
                "setting-accent",
                "Accent",
                &["highlight color"],
                "Set the color for highlights and selected controls",
            ),
            Setting::new(
                Background,
                "setting-background",
                "Background",
                &["surface color"],
                "Set the color behind app content",
            ),
            Setting::new(
                Foreground,
                "setting-foreground",
                "Foreground",
                &["ink", "text color"],
                "Choose the main text color",
            ),
            Setting::new(
                Font,
                "setting-font",
                "Font",
                &["UI font", "typeface"],
                "Set the font for menus and controls",
            ),
            Setting::new(
                Density,
                "setting-density",
                "Density",
                &["compact", "comfortable", "spacing"],
                "Adjust the spacing and height of controls",
            )
            .advanced(),
            Setting::new(
                UiFontSize,
                "setting-ui-font-size",
                "UI font size",
                &["interface text size"],
                "Adjust the base size for menus and controls",
            )
            .advanced(),
            Setting::new(
                ContentFontSize,
                "setting-content-font-size",
                "Content font size",
                &["transcript text size"],
                "Adjust the base size for messages and pages",
            )
            .advanced(),
            Setting::new(
                CodeFontSize,
                "setting-code-font-size",
                "Code font size",
                &["monospace size"],
                "Adjust the base size for code across chats and diffs",
            )
            .advanced(),
            Setting::new(
                ReduceMotion,
                "setting-reduce-motion",
                "Reduce motion",
                &["animations"],
                "Reduce animations or match your system",
            )
            .advanced(),
            Setting::new(
                SeparateModes,
                "setting-separate-modes",
                "Separate light and dark modes",
                &["per-mode themes"],
                "Choose a theme, colors, and font for each",
            )
            .advanced(),
            Setting::new(
                CodeFont,
                "setting-code-font",
                "Code font",
                &["monospace"],
                "Set the font for code",
            )
            .advanced(),
            Setting::new(
                OpaqueWindows,
                "setting-opaque-windows",
                "Opaque windows",
                &["transparency", "opacity"],
                "Use an opaque native window background",
            )
            .advanced(),
            Setting::new(
                Contrast,
                "setting-contrast",
                "Contrast",
                &["palette contrast"],
                "Adjust how strongly text and controls stand out from the background",
            )
            .advanced(),
            Setting::new(
                FullWidthPages,
                "setting-full-width",
                "Full width pages",
                &["wide mode", "reading measure"],
                "Use the full page width for conversation content",
            )
            .advanced(),
            Setting::new(
                DiffMarkers,
                "setting-diff-markers",
                "Diff markers",
                &["plus minus"],
                "Show changes using colors or +/− markers",
            )
            .advanced(),
            Setting::new(
                ResetAppearance,
                "setting-reset-appearance",
                "Reset to default",
                &["reset theme"],
                "Restore the default appearance settings",
            ),
        ],
    },
    SectionSpec {
        section: Section::Keybindings,
        scope: Scope::App,
        label: "Keybindings",
        id: "settings-keybindings",
        icon: icons::KEYBOARD,
        settings: &[Setting::new(
            Keybindings,
            "setting-keybindings",
            "Keyboard shortcuts",
            &["hotkeys"],
            "Open the command palette, send a message, or focus the composer",
        )],
    },
    SectionSpec {
        section: Section::Models,
        scope: Scope::Host,
        label: "Models",
        id: "settings-models",
        icon: icons::SPARKLES,
        settings: &[
            Setting::new(
                ProviderDiagnostics,
                "setting-provider-diagnostics",
                "Provider diagnostics",
                &["status", "health"],
                "Inspect the runtime and its bundled model catalogue",
            ),
            Setting::new(
                DefaultModel,
                "setting-default-model",
                "Model identifier",
                &["default model", "provider model"],
                "Choose the provider and model for the composer",
            ),
            Setting::new(
                Credentials,
                "setting-credentials",
                "Credentials",
                &["API key", "secret", "vault"],
                "Manage references to credentials in the high-sensitivity vault",
            ),
        ],
    },
    SectionSpec {
        section: Section::Accounts,
        scope: Scope::Host,
        label: "Accounts",
        id: "settings-accounts",
        icon: icons::USERS,
        settings: &[Setting::new(
            Accounts,
            "setting-accounts",
            "Provider accounts",
            &["System Default", "CLI login", "harness profile"],
            "View local CLI login and the registered Harness accounts for a host",
        )],
    },
    SectionSpec {
        section: Section::Integrations,
        scope: Scope::Host,
        label: "Skills & MCP",
        id: "settings-integrations",
        icon: icons::PUZZLE,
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
        section: Section::Workspaces,
        scope: Scope::Host,
        label: "Workspaces & Devices",
        id: "settings-workspaces",
        icon: icons::FOLDER,
        settings: &[
            Setting::new(
                Workspaces,
                "setting-workspace",
                "Workspaces",
                &["register workspace", "directory", "relay"],
                "Register a project folder or configure remote workspace addresses",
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
        section: Section::Daemon,
        scope: Scope::Host,
        label: "Daemon",
        id: "settings-daemon",
        icon: icons::SERVER,
        settings: &[
            Setting::new(
                LaunchAtLogin,
                "setting-launch-at-login",
                "Launch app at login",
                &["desktop startup"],
                "Open the desktop app when you sign in",
            ),
            Setting::new(
                Daemon,
                "setting-daemon",
                "Background service",
                &["LaunchAgent", "PID", "sync"],
                "Manage the resident daemon and sync",
            ),
        ],
    },
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Hit {
    pub section: Section,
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
    let section = format!("{} {}", section.scope.label(), section.label).to_lowercase();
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
        assert_eq!(search("density")[0].setting.control, Density);
        assert!(search("density")[0].setting.advanced);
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
