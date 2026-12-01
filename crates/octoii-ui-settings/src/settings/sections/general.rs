//! General, Accounts, Provider Diagnostics, Daemon, and Keybindings sections.

use octara::prelude::*;
use octara_kit::{
    combobox,
    headless::{Choice, ComboboxState, SelectionModel},
};
use octoii_client::DeviceId;
use octoii_core::catalog::HarnessInstanceDescriptor;
use octoii_ui_core::{
    App, LaunchAgentAction,
    design::{
        feedback::keycap,
        inputs::{FormRow, ToggleSwitch},
        stream::mono_meta,
    },
};

use super::{super::registry::Setting, secondary_action, section_title, style_combobox};

pub(crate) fn provider_diagnostics(app: App) -> El {
    col()
        .gap_2()
        .py_2()
        .child(section_title("Provider diagnostics"))
        .child(
            text(bind(move |r| {
                if r.with(app.data.daemon, Option::is_some) {
                    "Connected to the resident runtime"
                } else {
                    "Using the local runtime"
                }
            }))
            .text_sm()
            .text_color(ColorToken::TextMuted),
        )
        .child(
            mono_meta(bind(move |r| {
                format!("{} bundled models", r.with(app.composer.models, Vec::len))
            }))
            .text_xs()
            .text_color(ColorToken::TextMuted),
        )
}

fn project_accounts<'a, K>(
    host_scope: DeviceId,
    descriptors: impl IntoIterator<Item = (K, &'a HarnessInstanceDescriptor)>,
) -> impl Iterator<Item = (K, &'a HarnessInstanceDescriptor)> {
    descriptors
        .into_iter()
        .filter(move |(_, account)| account.identity.host == host_scope)
}

pub(crate) fn accounts(b: &mut BuildCx<'_>, app: App) -> El {
    let selected = b.signal(None::<String>);
    let host_scope = b.memo(move |r| {
        let local = app.local_device(r);
        let selected = r.get(selected);
        r.with(app.data.catalog, |catalog| {
            selected
                .and_then(|id| catalog.devices.get(&id))
                .filter(|device| catalog.paired_devices.contains(&device.id))
                .map_or(local, |device| device.id)
        })
    });
    let hosts = b.derive_list(move |r| {
        let local = app.local_device(r);
        r.with(app.data.catalog, |catalog| {
            let mut hosts = vec![(String::new(), Choice::new("This host"))];
            hosts.extend(
                catalog
                    .devices
                    .iter()
                    .filter(|(_, device)| {
                        device.id != local && catalog.paired_devices.contains(&device.id)
                    })
                    .map(|(id, device)| (id.clone(), Choice::new(&device.name))),
            );
            hosts
        })
    });
    let choice = b.binding(
        move |r| {
            let host = r.get(host_scope);
            let local = app.local_device(r);
            if host == local {
                Some(String::new())
            } else {
                r.get(selected)
            }
        },
        move |w, host| {
            w.set_if_changed(selected, host);
        },
    );
    let selection = SelectionModel::single(b, choice);
    let list = b.derive_list(move |r| {
        let host_scope = r.get(host_scope);
        r.with(app.data.catalog, |catalog| {
            project_accounts(host_scope, &catalog.harness_instances)
                .map(|(key, account)| (key.clone(), account.clone()))
                .collect()
        })
    });
    col()
        .gap_3()
        .child(
            style_combobox(
                combobox(ComboboxState::new(b, hosts, selection))
                    .test_id("settings-account-host")
                    .label("Account host")
                    .placeholder("Search hosts…"),
            )
            .build(b)
            .align_self(AlignItems::Start),
        )
        .child(show(
            move |r| r.get(host_scope) == app.local_device(r),
            |_| {
                col()
                    .gap(2.0)
                    .test_id("settings-account-system-default")
                    .child(section_title("System Default"))
                    .child(
                        text("CLI login managed on this host")
                            .text_sm()
                            .text_color(ColorToken::TextMuted),
                    )
            },
        ))
        .child(show(
            move |r| r.len(list) == 0,
            |_| {
                text("No registered Harness accounts")
                    .text_sm()
                    .text_color(ColorToken::TextMuted)
            },
        ))
        .child(each(list, move |_, _, entry| {
            col()
                .gap(2.0)
                .pt(sp(2.0))
                .child(
                    text(bind(move |r| {
                        r.try_with(entry, |account| account.name.clone())
                            .unwrap_or_default()
                    }))
                    .text_weight(500),
                )
                .child(
                    mono_meta(bind(move |r| {
                        r.try_with(entry, |account| account.identity.driver.as_str())
                            .unwrap_or_default()
                    }))
                    .text_xs()
                    .text_color(ColorToken::TextMuted),
                )
        }))
}

pub(crate) fn launch_at_login(b: &mut BuildCx<'_>, app: App, setting: &Setting) -> El {
    let value = b.binding(
        move |r| r.get(app.status.launch_at_login).unwrap_or_default(),
        move |w, value| app.set_launch_at_login(w, value),
    );
    FormRow::new(
        setting.name,
        ToggleSwitch::new(value, setting.name).test_id("desktop-launch-at-login"),
    )
    .description(setting.help)
    .build()
}

pub(crate) fn daemon(app: App) -> El {
    col()
        .gap_3()
        .child(section_title("Background service"))
        .child(
            mono_meta(bind(move |r| {
                r.get(app.data.daemon).map_or_else(
                    || "Local runtime".to_owned(),
                    |status| format!("Daemon PID {}", status.pid),
                )
            }))
            .text_sm(),
        )
        .child(show(
            move |r| r.get(app.status.launch_agent).is_some(),
            move |_| {
                text(bind(move |r| {
                    if r.get(app.status.launch_agent).unwrap_or(false) {
                        "LaunchAgent registered"
                    } else {
                        "LaunchAgent available"
                    }
                }))
                .text_sm()
                .text_color(ColorToken::TextMuted)
            },
        ))
        .child(
            row()
                .wrap(FlexWrap::Wrap)
                .gap_2()
                .child(secondary_action("Sync now", move |w| app.sync(w)))
                .child(show(
                    move |r| r.get(app.status.launch_agent).is_some(),
                    move |_| {
                        keyed(
                            move |r| r.get(app.status.launch_agent).unwrap_or(false),
                            move |_, installed| {
                                if *installed {
                                    secondary_action("Uninstall LaunchAgent", move |w| {
                                        app.launch_agent(w, LaunchAgentAction::Uninstall)
                                    })
                                } else {
                                    secondary_action("Start daemon at login", move |w| {
                                        app.launch_agent(w, LaunchAgentAction::Install)
                                    })
                                }
                            },
                        )
                    },
                )),
        )
}

pub(crate) fn keybindings() -> El {
    let bindings = col().min_w(0.0).gap(6.0).children(
        [
            ("Command palette", "Cmd+K"),
            ("New thread", "Cmd+N"),
            ("Settings", "Cmd+,"),
            ("Toggle sidebar", "Cmd+B"),
            ("Toggle right panel", "Cmd+\\"),
            ("Focus composer", "Cmd+L"),
            ("Toggle waiting / active filter", "Cmd+."),
            ("Zoom pane", "Shift+Cmd+Return"),
            ("Content zoom", "Cmd+= / Cmd- / Cmd0"),
            ("Send message", "Return"),
            ("Close window", "Cmd+W"),
            ("Dismiss dialog", "Esc"),
        ]
        .map(|(label, shortcut)| FormRow::new(label, keycap(shortcut)).build()),
    );
    col()
        .pt(sp(4.0))
        .gap_2()
        .child((section_title("Keyboard shortcuts"), bindings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::driver::{HarnessDriverKind, HarnessInstanceRef};

    #[test]
    fn account_projection_stays_with_the_selected_host_when_catalog_updates() {
        let local = DeviceId([1; 32]);
        let remote = DeviceId([2; 32]);
        let descriptor = |host, name: &str| HarnessInstanceDescriptor {
            identity: HarnessInstanceRef {
                driver: HarnessDriverKind::Codex,
                host,
                instance_id: "work".into(),
            },
            name: name.into(),
            notes: String::new(),
            capabilities: Default::default(),
        };
        let before = [
            descriptor(local, "Local account"),
            descriptor(remote, "Remote account"),
        ];
        let after = [descriptor(local, "New local name"), before[1].clone()];
        let names = |accounts: &[HarnessInstanceDescriptor]| {
            project_accounts(remote, accounts.iter().enumerate())
                .map(|(_, account)| account.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&before), ["Remote account"]);
        assert_eq!(names(&after), ["Remote account"]);
        assert_eq!(
            project_accounts(DeviceId([3; 32]), after.iter().enumerate()).count(),
            0
        );
    }
}
