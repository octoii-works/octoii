use octara::prelude::*;
use octoii_core::ProcBudget;

use crate::design::{
    controls::{ActionTone, inline_stepper, toggle_switch},
    tokens::SPACE_6,
};

use super::{
    Context, DaemonState, SettingsAction, SettingsPage, card, choice_menu, edit_text, hint,
    protected_request, request, row, section, status,
};

mod hosts;
mod tools;

pub(super) fn body(b: &mut BuildCx<'_>, page: SettingsPage, cx: &Context) -> El {
    match page {
        SettingsPage::Daemon => daemon(cx),
        SettingsPage::General => general(b, cx),
        SettingsPage::RemoteHosts => hosts::remote(b, cx),
        SettingsPage::Providers => providers(cx),
        SettingsPage::Shortcuts => tools::shortcuts(b, cx),
        SettingsPage::Memory => tools::memory(b, cx),
        SettingsPage::Security => hosts::security(b, cx),
        SettingsPage::Interface | SettingsPage::Themes | SettingsPage::Terminal => unreachable!(),
    }
}

pub(super) fn duration_label(seconds: u64) -> String {
    let hours = seconds / 3600;
    let days = hours / 24;
    let minutes = seconds / 60 % 60;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{minutes}m"),
        3600..86400 => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {}h", hours % 24),
    }
}

#[ui]
fn daemon(cx: &Context) -> El {
    section().child(cx.project(
        |s| {
            (
                s.daemon.clone(),
                s.capabilities.daemon_lifecycle,
                s.capabilities.unlock_daemon,
            )
        },
        |_, (d, lifecycle, unlock), cx| {
            let controls = match d.state {
                DaemonState::Running => hstack().spacing(SPACE_6).child((
                    protected_request(
                        "settings-daemon-restart",
                        "Restart…",
                        ActionTone::Subtle,
                        cx,
                        SettingsAction::RestartDaemon,
                    )
                    .disabled(!*lifecycle),
                    protected_request(
                        "settings-daemon-stop",
                        "Stop…",
                        ActionTone::Danger,
                        cx,
                        SettingsAction::StopDaemon,
                    )
                    .disabled(!*lifecycle),
                )),
                DaemonState::Locked => request(
                    "settings-daemon-unlock",
                    "Unlock…",
                    ActionTone::Primary,
                    cx,
                    SettingsAction::UnlockDaemon,
                )
                .disabled(!*unlock),
                DaemonState::Stopped => request(
                    "settings-daemon-start",
                    "Start",
                    ActionTone::Primary,
                    cx,
                    SettingsAction::StartDaemon,
                )
                .disabled(!*lifecycle),
                DaemonState::Unavailable => request(
                    "settings-daemon-refresh",
                    "Refresh",
                    ActionTone::Subtle,
                    cx,
                    SettingsAction::Refresh,
                ),
            };
            let state = match d.state {
                DaemonState::Running => "Running · Unlocked",
                DaemonState::Locked => "Locked",
                DaemonState::Stopped => "Stopped",
                DaemonState::Unavailable => "Status unavailable",
            };
            section()
                .child(card(
                    "settings-daemon-lifecycle",
                    "Running Status",
                    [
                        row("settings-daemon-state", state, None, controls),
                        row(
                            "settings-daemon-uptime",
                            "Uptime",
                            None,
                            observed(d.uptime_secs.map(duration_label)),
                        ),
                        row(
                            "settings-daemon-active-procs",
                            "Active processes",
                            None,
                            observed(d.active_procs.map(|count| count.to_string())),
                        ),
                    ],
                ))
                .child(card(
                    "settings-daemon-version",
                    "Version & Compatibility",
                    [
                        row(
                            "settings-daemon-version-number",
                            "Daemon version",
                            None,
                            observed(d.version.clone()),
                        ),
                        row(
                            "settings-daemon-protocol",
                            "Protocol",
                            None,
                            observed(d.protocol.clone()),
                        ),
                    ],
                ))
                .child(card(
                    "settings-daemon-mesh",
                    "Mesh & Tailscale",
                    [
                        row(
                            "settings-daemon-listener",
                            "Post-quantum listener",
                            None,
                            observed(d.listener.clone()),
                        ),
                        row(
                            "settings-daemon-lan",
                            "LAN discovery",
                            None,
                            observed(d.lan.clone()),
                        ),
                        row(
                            "settings-daemon-tailscale",
                            "Tailscale",
                            None,
                            observed(d.tailnet.clone()),
                        ),
                    ],
                ))
        },
    ))
}

fn observed(value: Option<String>) -> El {
    status(value.unwrap_or_else(|| "Unavailable".to_owned()))
}

fn optional_toggle(
    b: &mut BuildCx<'_>,
    cx: &Context,
    id: &str,
    label: &str,
    read: impl Fn(&super::SettingsSnapshot) -> (Option<bool>, bool) + Copy + 'static,
    request: impl Fn(bool) -> SettingsAction + 'static,
) -> El {
    let snapshot = cx.snapshot;
    let send = cx.clone();
    let binding = b.binding(
        move |r| r.with(snapshot, |s| read(s).0.unwrap_or(false)),
        move |w, value| {
            if w.with(
                snapshot,
                |s| matches!(read(s), (Some(old), true) if old != value),
            ) {
                send.send(w, request(value));
            }
        },
    );
    let id = id.to_owned();
    let label = label.to_owned();
    hstack().child(keyed(
        move |r| {
            let (value, editable) = r.with(snapshot, read);
            super::Projected((value.is_some(), editable))
        },
        move |_, super::Projected((available, editable))| {
            if *available {
                toggle_switch(&id, &label, binding).disabled(!*editable)
            } else {
                status("Unavailable")
            }
        },
    ))
}

#[ui]
fn general(b: &mut BuildCx<'_>, cx: &Context) -> El {
    let cli = optional_toggle(
        b,
        cx,
        "settings-client-cli-toggle",
        "Local CLI access",
        |s| (s.general.cli_allowed, s.capabilities.edit_cli_access),
        SettingsAction::SetCliAccess,
    );
    let restore = optional_toggle(
        b,
        cx,
        "settings-restore-session-toggle",
        "Restore last session",
        |s| (s.general.restore_session, s.capabilities.edit_startup),
        SettingsAction::SetRestoreSession,
    );
    let launch_at_login = optional_toggle(
        b,
        cx,
        "settings-launch-at-login-toggle",
        "Launch at login",
        |s| {
            (
                s.general.launch_at_login,
                s.capabilities.edit_launch_at_login,
            )
        },
        SettingsAction::SetLaunchAtLogin,
    );
    let detach = optional_toggle(
        b,
        cx,
        "settings-detach-prompt-toggle",
        "Ask before detaching",
        |s| (s.general.detach_prompt, s.capabilities.edit_detach_prompt),
        SettingsAction::SetDetachPrompt,
    );

    section()
        .child(card(
            "settings-app-updates",
            "App & Updates",
            [vstack().id("settings-app-version").child(cx.project(
                |s| (s.general.app_version.clone(), s.capabilities.check_updates),
                |_, (version, supported), cx| {
                    row(
                        "settings-app-version-info",
                        "App version",
                        version.as_deref(),
                        request(
                            "settings-app-updates-check",
                            "Check for Updates",
                            ActionTone::Subtle,
                            cx,
                            SettingsAction::CheckForUpdates,
                        )
                        .disabled(!*supported),
                    )
                },
            ))],
        ))
        .child(card(
            "settings-client-info",
            "Client Info",
            [
                vstack().id("settings-client-label").child(cx.project(
                    |s| {
                        (
                            s.general.client_label.clone(),
                            s.capabilities.edit_client_label,
                        )
                    },
                    |b, (label, editable), cx| {
                        let control = if let (Some(label), true) = (label, editable) {
                            let cx = cx.clone();
                            edit_text(
                                b,
                                "settings-client-label",
                                "Client label",
                                label,
                                "",
                                |value| {
                                    (!value.is_empty()
                                        && value.len() <= 63
                                        && !value.chars().any(char::is_control))
                                    .then(|| value.to_owned())
                                },
                                move |w, value| cx.send(w, SettingsAction::SetClientLabel(value)),
                            )
                        } else {
                            observed(label.clone())
                        };
                        row(
                            "settings-client-label-info",
                            "Client label",
                            Some("Name of this device."),
                            control,
                        )
                    },
                )),
                row(
                    "settings-client-cli",
                    "Local CLI access",
                    Some("Allow local command-line control."),
                    cli,
                ),
            ],
        ))
        .child(card(
            "settings-startup",
            "Startup & Workspace",
            [
                row(
                    "settings-launch-at-login",
                    "Launch at login",
                    Some("Start Octoii automatically when you sign in."),
                    launch_at_login,
                ),
                row(
                    "settings-restore-session",
                    "Restore last session",
                    Some("Reopen the last session at launch."),
                    restore,
                ),
                vstack().id("settings-workspace-root").child(cx.project(
                    |s| {
                        (
                            s.general.workspace_root.clone(),
                            s.capabilities.choose_workspace_root,
                        )
                    },
                    |_, (root, editable), cx| {
                        row(
                            "settings-workspace-root-folder",
                            "Default workspace root",
                            root.as_deref(),
                            request(
                                "settings-workspace-root-choose",
                                "Choose Folder…",
                                ActionTone::Subtle,
                                cx,
                                SettingsAction::ChooseWorkspaceRoot,
                            )
                            .disabled(!*editable),
                        )
                    },
                )),
                row(
                    "settings-detach-prompt",
                    "Ask before detaching",
                    Some("Keep a running pane in the background when closed."),
                    detach,
                ),
            ],
        ))
}

#[ui]
fn providers(cx: &Context) -> El {
    section()
        .child(cx.project(
            |s| (s.providers.clone(), s.capabilities.write_provider_keys),
            |_, (providers, can_write), cx| {
                let mut driver_rows = Vec::new();
                let mut credential_rows = Vec::new();
                if let Some(providers) = providers {
                    for provider in providers {
                        let id = format!("settings-provider-{}", provider.id);
                        let check = provider.can_check.then(|| {
                            request(
                                &format!("{id}-check"),
                                "Check",
                                ActionTone::Ghost,
                                cx,
                                SettingsAction::CheckProvider(provider.id.clone()),
                            )
                            .label(format!("Check {}", provider.label))
                        });
                        if let Some(configured) = provider.credential_configured {
                            let controls = hstack().spacing(SPACE_6).child((
                                check,
                                protected_request(
                                    &format!("{id}-write"),
                                    if configured {
                                        "Replace Key…"
                                    } else {
                                        "Set Key…"
                                    },
                                    ActionTone::Subtle,
                                    cx,
                                    SettingsAction::WriteProviderKey(provider.id.clone()),
                                )
                                .label(format!("Write {} API key", provider.label))
                                .disabled(!*can_write),
                            ));
                            credential_rows.push(row(
                                &id,
                                &provider.label,
                                Some(if configured {
                                    "Key configured · ••••"
                                } else {
                                    "No key configured"
                                }),
                                controls,
                            ));
                        } else {
                            driver_rows.push(row(
                                &id,
                                &provider.label,
                                Some(&provider.detail),
                                hstack().child(check),
                            ));
                        }
                    }
                }
                if driver_rows.is_empty() {
                    driver_rows.push(hint(if providers.is_some() {
                        "No direct or ACP drivers detected."
                    } else {
                        "Driver status unavailable."
                    }));
                }
                if credential_rows.is_empty() {
                    credential_rows.push(hint(if providers.is_some() {
                        "No built-in provider keys available."
                    } else {
                        "Key status unavailable."
                    }));
                }
                section()
                    .child(card(
                        "settings-drivers",
                        "Direct & ACP Drivers",
                        driver_rows,
                    ))
                    .child(card(
                        "settings-provider-keys",
                        "Built-in API Keys",
                        credential_rows,
                    ))
            },
        ))
        .child(cx.project(
            |s| {
                (
                    s.preferences.clone(),
                    s.models.clone(),
                    s.capabilities.edit_preferences,
                )
            },
            |b, (prefs, models, editable), cx| {
                let Some(prefs) = prefs else {
                    return card(
                        "settings-defaults",
                        "Defaults & Budget",
                        [
                            row(
                                "settings-default-model",
                                "Default model",
                                None,
                                status("Unavailable"),
                            ),
                            row(
                                "settings-proc-depth",
                                "Delegation depth",
                                None,
                                status("Unavailable"),
                            ),
                            row(
                                "settings-proc-concurrency",
                                "Concurrent children",
                                None,
                                status("Unavailable"),
                            ),
                            row(
                                "settings-proc-total",
                                "Total descendants",
                                None,
                                status("Unavailable"),
                            ),
                            row(
                                "settings-proc-timeout",
                                "Idle timeout",
                                None,
                                status("Unavailable"),
                            ),
                        ],
                    );
                };
                let mut choices = vec![(None, "Automatic".to_owned())];
                choices.extend(
                    models
                        .iter()
                        .map(|m| (Some(m.reference.clone()), m.label.clone())),
                );
                let active = choices
                    .iter()
                    .find(|(id, _)| *id == prefs.default_model)
                    .map(|(_, name)| name.clone())
                    .or_else(|| prefs.default_model.clone())
                    .unwrap_or_else(|| "Automatic".into());
                let send = cx.clone();
                let model = choice_menu(
                    b,
                    "settings-default-model-menu",
                    "Default model",
                    &active,
                    choices,
                    move |w, selection| send.send(w, SettingsAction::SetDefaultModel(selection)),
                )
                .disabled(!*editable);
                let budget = prefs.default_proc_budget.clone();
                let snapshot = cx.snapshot;
                let send = cx.clone();
                let depth = b.binding(
                    move |r| {
                        r.with(snapshot, |s| {
                            s.preferences
                                .as_ref()
                                .map_or(0, |p| p.default_proc_budget.max_depth)
                        })
                    },
                    move |w, depth| update_budget(w, &send, |budget| budget.max_depth = depth),
                );
                let concurrency = budget_number(
                    b,
                    cx,
                    ("settings-proc-concurrency", "Concurrent children"),
                    &budget.max_concurrent_children.to_string(),
                    *editable,
                    |s| s.parse::<u16>().ok(),
                    |budget, children| budget.max_concurrent_children = children,
                );
                let total = budget_number(
                    b,
                    cx,
                    ("settings-proc-total", "Total descendants"),
                    &budget.max_total_spawns.to_string(),
                    *editable,
                    |s| s.parse::<u32>().ok(),
                    |budget, total| budget.max_total_spawns = total,
                );
                let ttl = budget
                    .idle_ttl_secs
                    .map(|seconds| seconds.to_string())
                    .unwrap_or_default();
                let timeout = budget_number(
                    b,
                    cx,
                    ("settings-proc-timeout", "Idle timeout in seconds"),
                    &ttl,
                    *editable,
                    |s| {
                        if s.is_empty() {
                            Some(None)
                        } else {
                            s.parse::<u64>()
                                .ok()
                                .filter(|seconds| *seconds > 0)
                                .map(Some)
                        }
                    },
                    |budget, timeout| budget.idle_ttl_secs = timeout,
                );
                card(
                    "settings-defaults",
                    "Defaults & Budget",
                    [
                        row("settings-default-model", "Default model", None, model),
                        row(
                            "settings-proc-depth",
                            "Delegation depth",
                            Some("Maximum depth below the current process."),
                            inline_stepper(
                                "settings-proc-depth-stepper",
                                "Delegation depth",
                                depth,
                                0..=ProcBudget::DEPTH_LIMIT,
                            )
                            .disabled(!*editable),
                        ),
                        row(
                            "settings-proc-concurrency",
                            "Concurrent children",
                            None,
                            concurrency,
                        ),
                        row("settings-proc-total", "Total descendants", None, total),
                        row(
                            "settings-proc-timeout",
                            "Idle timeout",
                            Some("Seconds before stopping an idle child. Leave empty to disable."),
                            timeout,
                        ),
                    ],
                )
            },
        ))
}

fn update_budget(w: &mut WriteCx<'_>, cx: &Context, edit: impl FnOnce(&mut ProcBudget)) {
    let current = w.with(cx.snapshot, |s| {
        if s.capabilities.edit_preferences {
            s.preferences
                .as_ref()
                .map(|p| p.default_proc_budget.clone())
        } else {
            None
        }
    });
    if let Some(current) = current {
        let mut budget = current.clone();
        edit(&mut budget);
        if budget != current {
            cx.send(w, SettingsAction::SetDefaultProcBudget(budget));
        }
    }
}

fn budget_number<T: 'static>(
    b: &mut BuildCx<'_>,
    cx: &Context,
    (id, label): (&str, &str),
    value: &str,
    editable: bool,
    parse: impl Fn(&str) -> Option<T> + Clone + 'static,
    change: impl Fn(&mut ProcBudget, T) + 'static,
) -> El {
    if !editable {
        return status(if value.is_empty() {
            "Off".to_owned()
        } else {
            value.to_owned()
        });
    }
    let cx = cx.clone();
    edit_text(b, id, label, value, "", parse, move |w, value| {
        update_budget(w, &cx, |budget| change(budget, value));
    })
}
