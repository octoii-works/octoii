use super::SettingsPage;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Setting {
    pub page: SettingsPage,
    pub target: &'static str,
    pub title: &'static str,
    pub details: &'static str,
}

macro_rules! settings {
    ($($page:ident => [$(($target:literal, $title:literal, $detail:literal)),* $(,)?]),* $(,)?) => {
        pub(super) const INDEX: &[Setting] = &[$($(Setting {
            page: SettingsPage::$page, target: $target, title: $title, details: $detail,
        }),*) ,*];
    };
}

settings! {
    Daemon => [
        ("settings-daemon-lifecycle", "Running status", "Uptime, active processes, lock, unlock, start, restart, stop"),
        ("settings-daemon-version", "Version & Compatibility", "Daemon build and compatible octoii/v1 protocol"),
        ("settings-daemon-mesh", "Mesh & Tailscale", "Post-quantum listener, X25519MLKEM768, LAN, mDNS, Tailscale"),
    ],
    General => [
        ("settings-app-version", "App version", "App & Updates, check for updates"),
        ("settings-client-label", "Client label", "Name of this device"),
        ("settings-client-cli", "Local CLI access", "Allow command-line and remote control"),
        ("settings-launch-at-login", "Launch at login", "Startup & Workspace, start automatically when you sign in"),
        ("settings-restore-session", "Restore last session", "Startup & Workspace, reopen at launch"),
        ("settings-workspace-root", "Default workspace root", "Folder for new workspaces"),
        ("settings-detach-prompt", "Ask before detaching", "Close active panes in the background"),
    ],
    RemoteHosts => [
        ("settings-host-list", "Remote Hosts", "Peer list, online and offline Hosts, latency, LAN, Tailscale, Relay, upgrade, revoke, add, SSH, invite"),
        ("settings-device-pair", "Use on iOS & iPadOS", "Use Octoii on other devices, pairing, mobile, QR, SAS, phone, tablet"),
        ("settings-device-install", "Set up a new Host", "Copy verified install command"),
        ("settings-relay-policy", "Allow relays", "Use a relay when a direct connection is unavailable"),
        ("settings-ssh-agent", "SSH agent", "Agent source for SSH bootstrap"),
    ],
    Providers => [
        ("settings-drivers", "Direct & ACP Drivers", "Driver and provider login status, locally detected agents"),
        ("settings-provider-keys", "Built-in API Keys", "Configure credentials and check connectivity"),
        ("settings-default-model", "Default model", "Providers, model catalogue, Defaults & Budget"),
        ("settings-proc-depth", "Delegation depth", "Process budget, max depth, subagents"),
        ("settings-proc-concurrency", "Concurrent children", "Process budget, maximum concurrency"),
        ("settings-proc-total", "Total descendants", "Process budget, lifetime child spawns"),
        ("settings-proc-timeout", "Idle timeout", "Process budget, stop idle children after a number of seconds"),
    ],
    Interface => [
        ("settings-color-scheme", "Color scheme", "Appearance, Auto, Light, Dark, system mode"),
        ("settings-interface-style", "Interface style", "Appearance, Classic, Glass, material"),
        ("settings-theme-tint", "Tint with theme", "Tint interface surfaces with the selected theme"),
        ("settings-pane-material", "Pane material", "Glass panes or opaque content"),
        ("settings-toolbar-layout", "Toolbar layout", "Move the navigation toolbar Above, Left, Right, Below"),
        ("settings-pane-style", "Pane style", "Panes & Typography, Comfortable or Compact"),
        ("settings-hover-headers", "Show tool pane headers on hover", "Terminal, Browser and Changes header behavior"),
        ("settings-ui-font-size", "Interface font size", "UI text scale, typography"),
    ],
    Themes => [
        ("settings-light-themes", "Light Mode", "Light theme preview, daylight swatches and colour scheme"),
        ("settings-dark-themes", "Dark Mode", "Dark theme preview, night swatches and colour scheme"),
        ("settings-extended-palette", "Use extended theme palette", "Apply the theme’s extra colors"),
        ("settings-import-theme", "Import Theme", "Load a color palette from a theme file"),
    ],
    Terminal => [
        ("settings-terminal-font", "Font family", "Monospace terminal typography"),
        ("settings-terminal-size", "Terminal font size", "Font size, terminal typography"),
        ("settings-terminal-height", "Line height", "Terminal row spacing in percent"),
        ("settings-cursor-shape", "Cursor shape", "Block, Bar, Underline, terminal behavior"),
        ("settings-scrollback", "Scrollback lines", "Terminal output history limit"),
        ("settings-terminal-activity", "Report terminal activity", "OSC 9, 133 and 777"),
    ],
    Shortcuts => [
        ("settings-keybindings", "Keybindings", "Actions, record keyboard shortcuts, conflicts and source"),
        ("settings-scripts", "Scripts", "Check and reload init.ts, last-known-good, config diagnostics"),
        ("settings-agent-profiles", "Agent Profiles", "Personal and repository roles from agents/*.md"),
    ],
    Memory => [
        ("settings-memory", "Memory", "Global, repository and workspace notes, pinned budget, search, view and clean expired notes"),
        ("settings-schedules", "Schedules", "Enable, disable, run now, script and dynamic schedules, recent results"),
    ],
    Security => [
        ("settings-approval-auth", "Approval Auth", "Click, Command-Return, Touch ID or biometrics"),
        ("settings-host-ceilings", "Host Ceilings", "Peer workspace grants, Plan, Ask, Auto, Full"),
        ("settings-hard-invariants", "Hard Invariants", "Human approval, scripts, peers, keyboard, screenshot policy"),
    ],
}

pub(super) fn matches(text: &str, query: &str) -> bool {
    let text = text.to_lowercase();
    words(&query.to_lowercase()).all(|word| text.contains(word))
}

pub(super) fn find(query: &str) -> impl Iterator<Item = Setting> {
    let query = query.to_lowercase();
    let terms: Vec<_> = words(&query).collect();
    let mut matches = INDEX
        .iter()
        .filter_map(|entry| {
            let title = entry.title.to_lowercase();
            let context =
                format!("{title} {} {}", entry.details, entry.page.title()).to_lowercase();
            if terms.is_empty() {
                return None;
            }
            let mut rank = 0;
            for word in &terms {
                rank += if title.contains(word) {
                    3
                } else if context.contains(word) {
                    1
                } else if word.len() >= 3 && words(&context).any(|token| subsequence(word, token)) {
                    0
                } else {
                    return None;
                };
            }
            Some((rank, *entry))
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|(rank, _)| std::cmp::Reverse(*rank));
    matches.into_iter().map(|(_, entry)| entry)
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

fn subsequence(query: &str, text: &str) -> bool {
    let mut chars = text.chars();
    query
        .chars()
        .all(|ch| chars.any(|candidate| candidate == ch))
}
