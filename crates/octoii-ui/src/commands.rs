//! Centralized command IDs, keyboard shortcuts, and native application menus.

use octara::prelude::*;

pub const QUICK_SWITCH: &str = "octoii.quick-switch";
pub const NEW_TAB: &str = "octoii.new-tab";
pub const TOGGLE_SIDEBAR: &str = "octoii.toggle-sidebar";
pub const SETTINGS: &str = "octoii.settings";
pub const SPLIT_HORIZONTAL: &str = "octoii.split-horizontal";
pub const SPLIT_VERTICAL: &str = "octoii.split-vertical";
pub const TOGGLE_ZOOM: &str = "octoii.toggle-zoom";
pub const CLOSE_PANE: &str = "octoii.close-pane";

pub const OVERVIEW_GROUP_HOST: &str = "overview.group.host";
pub const OVERVIEW_GROUP_WORKSPACE: &str = "overview.group.workspace";
pub const OVERVIEW_STATUS_ALL: &str = "overview.status.all";
pub const OVERVIEW_STATUS_BLOCKED: &str = "overview.status.blocked";
pub const OVERVIEW_STATUS_RUNNING: &str = "overview.status.running";
pub const OVERVIEW_STATUS_CHANGES: &str = "overview.status.changes";
pub const NAVIGATION_BACK: &str = "navigation.back";

/// Palette command entries (`label`, `shortcut_hint`, `command_id`).
pub const PALETTE_COMMANDS: &[(&str, &str, &str)] = &[
    ("Split Pane Right", "⌘D", SPLIT_HORIZONTAL),
    ("Split Pane Down", "⌘⇧D", SPLIT_VERTICAL),
    ("Toggle Pane Zoom", "⌘⇧⏎", TOGGLE_ZOOM),
    ("New Tab", "⌘T", NEW_TAB),
    ("Toggle Sidebar", "⌘\\", TOGGLE_SIDEBAR),
    ("Settings…", "⌘,", SETTINGS),
];

const WORKSPACE_ACTIONS: &[(&str, &str, &str)] = &[
    ("Quick Switcher…", QUICK_SWITCH, "mod+k"),
    ("New Tab", NEW_TAB, "mod+t"),
    ("Toggle Sidebar", TOGGLE_SIDEBAR, "mod+\\"),
    ("Settings…", SETTINGS, "mod+,"),
];

const PANE_ACTIONS: &[(&str, &str, &str)] = &[
    ("Split Right", SPLIT_HORIZONTAL, "mod+d"),
    ("Split Down", SPLIT_VERTICAL, "mod+shift+d"),
    ("Toggle Pane Zoom", TOGGLE_ZOOM, "mod+shift+enter"),
    ("Close Pane", CLOSE_PANE, "mod+w"),
];

pub(crate) fn register_shortcuts_and_menus(build: &mut BuildCx<'_>) {
    let to_items = |actions: &[(&str, &str, &str)]| {
        actions
            .iter()
            .map(|&(label, id, shortcut)| MenuItem::Action {
                id: id.into(),
                label: label.into(),
                enabled: true,
                checked: None,
                shortcut: Some(shortcut.into()),
                icon: None,
                role: Default::default(),
                subtitle: None,
            })
            .collect::<Vec<_>>()
    };
    build.menus(move |_| {
        vec![
            Menu {
                name: "Workspace".into(),
                items: to_items(WORKSPACE_ACTIONS),
            },
            Menu {
                name: "Pane".into(),
                items: to_items(PANE_ACTIONS),
            },
        ]
    });
    for &(_, command, chord) in WORKSPACE_ACTIONS.iter().chain(PANE_ACTIONS.iter()) {
        if let Ok(parsed) = chord.parse() {
            build.on_chord(parsed, move |w| w.request_command(command));
        }
    }
}
