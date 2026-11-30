use octara::prelude::*;
use octoii_core::agent::AgentPhase;
use octoii_ui_views::panel::PanelState;

use crate::{App, Section};

pub(super) fn register_commands(b: &mut BuildCx<'_>, app: App, panel: PanelState, root: El) -> El {
    b.menus(move |r| {
        if r.with(app.security, Option::is_some) {
            return vec![Menu {
                name: "File".into(),
                items: vec![menu("Close Window", "octoii.close", "mod+w")],
            }];
        }
        let thread = (r.get(app.layout.section) == Section::Thread)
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
                    menu("Focus Composer", "octoii.focus", "mod+l"),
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
            app.navigate(w, Section::Settings)
        })
        .on_command("octoii.settings.accounts", move |w| {
            w.set(
                app.layout.settings_destination,
                Some(octoii_ui_core::SettingsDestination::Accounts),
            );
            app.navigate(w, Section::Settings);
        })
        .on_command("octoii.settings.workspaces", move |w| {
            w.set(
                app.layout.settings_destination,
                Some(octoii_ui_core::SettingsDestination::Workspaces),
            );
            app.navigate(w, Section::Settings);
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
        .on_command("workbench.focus-conversation", |w| {
            w.focus("thread-panel-toggle")
        })
        .on_command("octoii.focus", move |w| w.focus("composer"))
        .on_command("octoii.next-approval", move |w| app.next_approval(w))
        .on_command("octoii.changes", move |w| {
            if w.get(app.layout.section) == Section::Thread {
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
                app.navigate(w, Section::Thread);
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
