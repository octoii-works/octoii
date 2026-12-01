use octara::prelude::*;
use octoii_core::agent::AgentPhase;
use octoii_ui_core::{SettingsPage, design::navigation::HistoryDirection};
use octoii_ui_views::panel::{PanelState, browser_is_active};

use crate::{App, WorkspaceRoute};

pub(super) fn register_commands(b: &mut BuildCx<'_>, app: App, panel: PanelState, root: El) -> El {
    b.menus(move |r| {
        if r.with(app.security, Option::is_some) {
            return vec![Menu {
                name: "File".into(),
                items: vec![menu("Close Window", "octoii.close", "mod+w")],
            }];
        }
        let thread = r
            .get(app.layout.section)
            .has_thread()
            .then(|| r.get(app.layout.current))
            .flatten();
        let running = thread.as_deref().is_some_and(|id| {
            app.data.thread(r, id).is_some_and(|thread| {
                matches!(
                    thread.phase,
                    AgentPhase::RunningLlm | AgentPhase::RunningTools
                )
            })
        });
        vec![
            Menu {
                name: "File".into(),
                items: vec![
                    menu("New Thread", "octoii.new", "mod+n"),
                    menu("Settings…", "octoii.settings", "mod+,"),
                    menu("Close Window", "octoii.close", "mod+w"),
                ],
            },
            Menu {
                name: "View".into(),
                items: vec![
                    menu("Command Palette", "octoii.commands", "mod+k"),
                    menu("Toggle Sidebar", "octoii.sidebar", "mod+b"),
                    menu("Toggle Right Panel", "octoii.panel", "mod+\\"),
                ],
            },
            Menu {
                name: "Thread".into(),
                items: vec![
                    MenuItem::Action {
                        id: "octoii.changes".into(),
                        label: "Changes".into(),
                        enabled: thread.is_some(),
                        checked: None,
                        shortcut: None,
                    },
                    menu(
                        if browser_is_active(r, app, panel) {
                            "Focus Address"
                        } else {
                            "Focus Composer"
                        },
                        "octoii.focus",
                        "mod+l",
                    ),
                    menu("Next Approval", "octoii.next-approval", "mod+shift+a"),
                    MenuItem::Action {
                        id: "octoii.stop".into(),
                        label: "Stop Work".into(),
                        enabled: running,
                        checked: None,
                        shortcut: Some("mod+.".into()),
                    },
                ],
            },
        ]
    });
    for (shortcut, command) in [
        ("mod+n", "octoii.new"),
        ("mod+,", "octoii.settings"),
        ("mod+k", "octoii.commands"),
        ("mod+b", "octoii.sidebar"),
        ("mod+\\", "octoii.panel"),
        ("mod+l", "octoii.focus"),
        ("mod+shift+a", "octoii.next-approval"),
        ("mod+.", "octoii.stop"),
        ("mod+w", "octoii.close"),
    ] {
        b.on_chord(shortcut.parse().expect("valid app shortcut"), move |w| {
            if command == "octoii.close" || w.with(app.security, Option::is_none) {
                w.request_command(command);
            }
        });
    }
    root.on_command("octoii.new", move |w| app.begin_new(w))
        .on_command("octoii.settings", move |w| {
            app.open_settings(w, SettingsPage::General)
        })
        .on_command("octoii.settings.accounts", move |w| {
            app.open_settings(w, SettingsPage::Accounts);
        })
        .on_command("octoii.settings.workspaces", move |w| {
            app.open_settings(w, SettingsPage::Workspaces);
        })
        .on_command("octoii.commands", move |w| {
            w.update(app.layout.commands_open, |open| *open = !*open)
        })
        .on_command("octoii.sidebar", move |w| {
            w.update(app.layout.sidebar_open, |open| *open = !*open)
        })
        .on_command("octoii.panel", move |w| {
            let open = !w.get(app.layout.panel_open);
            w.set(app.layout.panel_open, open);
            if !open {
                w.request_command_after_commit("workbench.focus-conversation");
            }
        })
        .on_command("workbench.focus-conversation", move |w| {
            if w.get(app.layout.section) == WorkspaceRoute::ThreadDetails {
                w.focus("workbench-route-focus");
            } else {
                w.focus("thread-panel-toggle");
            }
        })
        .on_command("workbench.focus-route", move |w| {
            let panel_full = w.get(app.layout.panel_open)
                && (w.get(app.layout.compact) || w.get(app.layout.panel_filled));
            if panel_full {
                w.focus("workbench-panel-route-focus");
            } else {
                w.focus("workbench-route-focus");
            }
        })
        .on_command("octoii.focus", move |w| {
            if w.get(app.layout.commands_open) || w.get(app.layout.settings_open) {
                return;
            }
            if w.read(|r| browser_is_active(r, app, panel)) {
                w.request_command("browser.address");
            } else {
                w.focus("composer");
            }
        })
        .on_command("octoii.next-approval", move |w| app.next_approval(w))
        .on_command("octoii.changes", move |w| {
            if w.get(app.layout.section).has_thread() {
                crate::panel::open_changes(w, &app, panel, None);
            }
        })
        .on_command("octoii.stop", move |w| {
            if let Some(thread) = w.get(app.layout.current) {
                app.stop(w, &thread);
            }
        })
        .on_command("navigation.back", move |w| {
            if w.get(app.layout.panel_open) {
                w.set(app.layout.panel_open, false);
                w.request_command_after_commit("workbench.focus-conversation");
            } else if w.get(app.layout.sidebar_open) && w.get(app.layout.compact) {
                w.set(app.layout.sidebar_open, false);
            } else {
                app.travel(w, HistoryDirection::Back);
            }
        })
}

fn menu(label: &str, command: &str, shortcut: &str) -> MenuItem {
    MenuItem::Action {
        id: command.into(),
        label: label.into(),
        enabled: true,
        checked: None,
        shortcut: Some(shortcut.into()),
    }
}
