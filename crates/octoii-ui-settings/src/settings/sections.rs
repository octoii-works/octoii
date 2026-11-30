//! Settings sections: Models, Workspaces, Devices, Daemon, and Keybindings.

use std::path::{Path, PathBuf};

use octara::module::ModuleError;
use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    button, combobox,
    headless::{Choice, ComboboxState, SelectionModel},
    text_area, text_field,
};
use octara_picker::{PickFolder, PickedFolder};
use octoii_client::{DeviceId, DeviceRequest, PeerTunnelConfig};
use octoii_core::catalog::{DeviceProfile, HarnessInstanceDescriptor};

use octoii_ui_core::{
    App, LaunchAgentAction,
    design::{
        controls::{compact_setting_row, setting_list, surface_control},
        keyed_by,
        popups::{choice_details, picker_popup},
        surface::{hairline_divider, section_heading},
        tokens::{RADIUS_SM, SPACE_2, SPACE_3},
        workbench::telemetry,
    },
    security::SecurityRequest,
};

use super::{Draft, LeaveGuard};

fn secondary_action(label: &'static str, click: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    surface_control(button(label).sm().secondary().build()).on_press(click)
}

pub(super) fn provider_diagnostics(app: App) -> El {
    col()
        .gap(SPACE_2)
        .py(SPACE_2)
        .child(section_heading("Provider diagnostics"))
        .child(
            text(bind(move |r| {
                if r.with(app.data.daemon, Option::is_some) {
                    "Connected to the resident runtime"
                } else {
                    "Using the local runtime"
                }
            }))
            .text_size(13.0)
            .text_color(ColorToken::TextMuted),
        )
        .child(
            telemetry(bind(move |r| {
                format!("{} bundled models", r.with(app.composer.models, Vec::len))
            }))
            .text_size(12.0)
            .text_color(ColorToken::TextMuted),
        )
}

pub(super) fn model(b: &mut BuildCx<'_>, app: App) -> El {
    let model = b.binding(
        move |r| r.get(app.composer.model),
        move |w, model| w.set(app.composer.model, model),
    );
    col().child(
        surface_control(text_field(model).build())
            .test_id("settings-model-identifier")
            .label("Model identifier")
            .placeholder("provider/model")
            .text_family(FontFamilyToken::Mono),
    )
}

pub(super) fn credentials(b: &mut BuildCx<'_>, app: App) -> El {
    let names = b.derive_list(move |r| {
        r.with(app.data.catalog, |catalog| {
            catalog
                .secret_names
                .iter()
                .map(|name| (name.clone(), name.clone()))
                .collect()
        })
    });
    col()
        .gap(SPACE_2)
        .py(SPACE_2)
        .child(section_heading("Credentials"))
        .child(
            text("High-sensitivity vault")
                .text_size(12.0)
                .text_color(ColorToken::TextMuted),
        )
        .child(each(names, move |_, _, row| {
            text(bind(move |r| r.try_get(row).unwrap_or_default()))
                .text_size(13.0)
                .text_color(ColorToken::TextMuted)
        }))
        .child(
            secondary_action("Add credential…", move |w| {
                if w.with(app.security, Option::is_none) {
                    w.set(app.security, Some(SecurityRequest::SaveCredential));
                }
            })
            .test_id("credential-open-security")
            .align_self(AlignItems::Start),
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

pub(super) fn accounts(b: &mut BuildCx<'_>, app: App) -> El {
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
        .gap(SPACE_3)
        .child(
            combobox(ComboboxState::new(b, hosts, selection))
                .test_id("settings-account-host")
                .label("Account host")
                .placeholder("Search hosts…")
                .popup(picker_popup())
                .trigger(|label| button("Host").sm().secondary().build().label(label))
                .render(choice_details(choice))
                .build(b)
                .align_self(AlignItems::Start),
        )
        .child(show(
            move |r| r.get(host_scope) == app.local_device(r),
            |_| {
                col()
                    .gap(2.0)
                    .test_id("settings-account-system-default")
                    .child(section_heading("System Default"))
                    .child(
                        text("CLI login managed on this host")
                            .text_size(13.0)
                            .text_color(ColorToken::TextMuted),
                    )
            },
        ))
        .child(show(
            move |r| r.len(list) == 0,
            |_| {
                text("No registered Harness accounts")
                    .text_size(13.0)
                    .text_color(ColorToken::TextMuted)
            },
        ))
        .child(each(list, move |_, _, entry| {
            col()
                .gap(2.0)
                .child(hairline_divider())
                .child(
                    text(bind(move |r| {
                        r.try_with(entry, |account| account.name.clone())
                            .unwrap_or_default()
                    }))
                    .text_weight(500),
                )
                .child(
                    telemetry(bind(move |r| {
                        r.try_with(entry, |account| account.identity.driver.as_str())
                            .unwrap_or_default()
                    }))
                    .text_size(12.0)
                    .text_color(ColorToken::TextMuted),
                )
        }))
}

fn workspace_picker(b: &mut BuildCx<'_>, app: App) -> View {
    let choice = b.binding(
        move |r| Some(r.get(app.composer.workspace).unwrap_or_default()),
        move |w, id: Option<String>| w.set(app.composer.workspace, id.filter(|id| !id.is_empty())),
    );
    let options = b.derive_list(move |r| {
        let local = app.local_device(r);
        let mut choices = vec![(String::new(), Choice::new("No workspace"))];
        choices.extend(
            r.get(app.data.catalog)
                .workspaces
                .values()
                .filter_map(|workspace| {
                    let (_, checkout) = workspace.select_checkout(local)?;
                    Some((
                        workspace.id.clone(),
                        Choice::new(&workspace.name).description(&checkout.root_path),
                    ))
                }),
        );
        choices
    });
    let selection = SelectionModel::single(b, choice);
    combobox(ComboboxState::new(b, options, selection))
        .test_id("workspace-picker")
        .label("Workspace")
        .placeholder("Search workspaces…")
        .popup(picker_popup().width(260.0))
        .trigger(|label| button("Workspace").md().secondary().build().label(label))
        .render(choice_details(choice))
        .build(b)
        .into_view()
}

pub(super) fn workspaces(b: &mut BuildCx<'_>, app: App, guard: LeaveGuard) -> El {
    let path = b.signal(String::new());
    let direct = b.signal(String::new());
    let relays = b.signal(String::new());
    guard.track(b, Draft::WorkspacePath, move |r| {
        r.with(path, |path| !path.trim().is_empty())
    });
    guard.track(b, Draft::RemoteWorkspace, move |r| {
        r.with(direct, |direct| !direct.trim().is_empty())
            || r.with(relays, |relays| !relays.trim().is_empty())
    });
    let list = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .workspaces
            .values()
            .map(|workspace| (workspace.id.clone(), workspace.clone()))
            .collect()
    });
    col()
        .gap(SPACE_3)
        .child(section_heading("Workspaces"))
        .child(each(list, move |_, _, entry| {
            text(bind(move |r| {
                let local = app.local_device(r);
                r.try_with(entry, |workspace| {
                    let path = workspace
                        .select_checkout(local)
                        .map_or("No ready checkout", |(_, checkout)| &checkout.root_path);
                    format!("{}  ·  {path}", workspace.name)
                })
                .unwrap_or_default()
            }))
            .text_size(13.0)
            .text_color(ColorToken::TextMuted)
        }))
        .child(
            row()
                .gap(SPACE_2)
                .align(AlignItems::Center)
                .child(
                    surface_control(text_field(path.into()).build())
                        .test_id("settings-workspace-path")
                        .label("Workspace directory")
                        .placeholder("/path/to/project")
                        .min_w(0.0)
                        .grow(1.0),
                )
                .child(browse_workspace(app, path)),
        )
        .child(
            row()
                .gap(SPACE_2)
                .align(AlignItems::Center)
                .child(secondary_action("Register workspace", move |w| {
                    let directory = PathBuf::from(w.get(path).trim());
                    register_workspace(w, app, directory, path);
                }))
                .child(workspace_picker(b, app)),
        )
        .child(show(
            move |r| {
                let Some(id) = r.get(app.composer.workspace) else {
                    return false;
                };
                let local = app.local_device(r);
                r.with(app.data.catalog, |catalog| {
                    catalog
                        .workspaces
                        .get(&id)
                        .and_then(|spec| spec.select_checkout(local))
                        .is_some_and(|(host, _)| host != local)
                })
            },
            move |_| {
                col()
                    .gap(SPACE_2)
                    .child(
                        surface_control(text_area(direct.into()).build())
                            .rows(1, 3)
                            .label("Direct addresses")
                            .placeholder("Direct socket addresses, one per line"),
                    )
                    .child(
                        surface_control(text_area(relays.into()).build())
                            .rows(1, 3)
                            .label("Relay URLs")
                            .placeholder("Relay URLs, one per line"),
                    )
                    .child(
                        secondary_action("Save remote workspace", move |w| {
                            let Some(workspace) = w.get(app.composer.workspace) else {
                                return;
                            };
                            let submitted_direct = w.get(direct);
                            let submitted_relays = w.get(relays);
                            let direct_addrs = match submitted_direct
                                .lines()
                                .map(str::trim)
                                .filter(|line| !line.is_empty())
                                .map(str::parse)
                                .collect::<Result<Vec<_>, _>>()
                            {
                                Ok(addresses) => addresses,
                                Err(_) => {
                                    app.report(w, "Enter valid direct socket addresses");
                                    return;
                                }
                            };
                            let relay_addrs = submitted_relays
                                .lines()
                                .map(str::trim)
                                .filter(|line| !line.is_empty())
                                .map(str::to_owned)
                                .collect();
                            let config = PeerTunnelConfig {
                                direct_addrs,
                                relays: relay_addrs,
                            };
                            let runtime = app.runtime(w);
                            app.run(
                                w,
                                "Configure remote workspace",
                                async move {
                                    runtime.set_remote_workspace(&workspace, config).await
                                },
                                move |w, ()| {
                                    if w.try_get(direct).is_some_and(|value| value == submitted_direct)
                                        && w.try_get(relays).is_some_and(|value| value == submitted_relays)
                                    {
                                        w.set(direct, String::new());
                                        w.set(relays, String::new());
                                    }
                                },
                            );
                        })
                        .align_self(AlignItems::Start),
                    )
            },
        ))
}

fn browse_workspace(app: App, path: Signal<String>) -> El {
    surface_control(
        button("").sm().secondary().build().child(
            row()
                .gap(SPACE_2)
                .align(AlignItems::Center)
                .child(icon(icons::FOLDER_OPEN.into()).size(14.0).a11y_hidden())
                .child(text("Browse…")),
        ),
    )
    .test_id("settings-browse-workspace")
    .label("Browse for a workspace folder")
    .shrink(0.0)
    .on_press(move |w| {
        w.call_module(
            PickFolder {
                title: Some("Choose workspace folder".into()),
                ..PickFolder::default()
            },
            move |w, result| match result {
                Ok(PickedFolder::Path(directory)) => {
                    w.set(path, directory.path().to_string_lossy().into_owned());
                    register_workspace(w, app, directory, path);
                }
                Ok(PickedFolder::Files { .. }) => {
                    app.report(w, "A workspace requires a local directory path");
                }
                Err(ModuleError::Cancelled) => {}
                Err(error) => app.report(w, format!("Cannot choose a workspace: {error}")),
            },
        );
    })
}

fn clear_submitted(w: &mut WriteCx<'_>, field: Signal<String>, submitted: &str) {
    if w.try_get(field).is_some_and(|value| value == submitted) {
        w.set(field, String::new());
    }
}

fn register_workspace(
    w: &mut WriteCx<'_>,
    app: App,
    directory: impl AsRef<Path> + 'static,
    path: Signal<String>,
) {
    if !directory.as_ref().is_absolute() {
        app.report(w, "Enter an absolute workspace path");
        return;
    }
    let runtime = app.runtime(w);
    let submitted = w.get(path);
    app.run(
        w,
        "Register workspace",
        // Keep a picked folder's security scope alive through registration on iOS.
        async move {
            runtime
                .register_workspace(directory.as_ref().to_owned())
                .await
        },
        move |w, _| clear_submitted(w, path, &submitted),
    );
}

pub(super) fn devices(b: &mut BuildCx<'_>, app: App, guard: LeaveGuard) -> El {
    let devices = b.derive_list(move |r| {
        r.with(app.data.catalog, |catalog| {
            catalog
                .devices
                .iter()
                .filter(|(_, device)| catalog.paired_devices.contains(&device.id))
                .map(|(id, device)| (id.clone(), device.clone()))
                .collect()
        })
    });
    col()
        .gap(SPACE_3)
        .child(section_heading("Paired devices"))
        .child(each(devices, move |b, _, entry| {
            let device = b.memo(move |r| r.try_get(entry));
            row()
                .gap(SPACE_2)
                .align(AlignItems::Center)
                .min_w(0.0)
                .child(
                    text(bind(move |r| {
                        r.get(device)
                            .map(|device| format!("{}  ·  {}", device.name, device.os))
                            .unwrap_or_default()
                    }))
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(13.0)
                    .text_color(ColorToken::TextMuted),
                )
                .child(show(
                    move |r| {
                        r.get(device)
                            .is_some_and(|device| device.id != app.local_device(r))
                    },
                    move |_| {
                        row()
                            .gap(SPACE_2)
                            .child(secondary_action("Sync", move |w| {
                                if let Some(device) = w.get(device) {
                                    let runtime = app.runtime(w);
                                    app.run(
                                        w,
                                        "Sync peer",
                                        async move {
                                            runtime
                                                .sync_peer(device.id, PeerTunnelConfig::default())
                                                .await
                                        },
                                        |_, ()| {},
                                    );
                                }
                            }))
                            .child(secondary_action("Revoke", move |w| {
                                if let Some(device) = w.get(device) {
                                    revoke_device(w, app, device);
                                }
                            }))
                    },
                ))
        }))
        .child(enrollment_form(b, app, Some(guard)))
}

pub fn revoke_device(w: &mut WriteCx<'_>, app: App, device: DeviceProfile) {
    w.ask(
        Ask::Prompt {
            level: PromptLevel::Warning,
            message: format!("Revoke {}?", device.name),
            detail: None,
            answers: vec!["Revoke".into(), "Cancel".into()],
        },
        move |w, answer| {
            if matches!(answer, Answer::Prompt(Some(0))) {
                let runtime = app.runtime(w);
                app.run(
                    w,
                    "Revoke device",
                    async move { runtime.revoke_device(device.id).await },
                    |_, ()| {},
                );
            }
        },
    );
}

pub fn device_enrollment(b: &mut BuildCx<'_>, app: App) -> El {
    enrollment_form(b, app, None)
}

fn enrollment_form(b: &mut BuildCx<'_>, app: App, guard: Option<LeaveGuard>) -> El {
    let request = b.signal(String::new());
    let grant = b.signal(None::<String>);
    let submitting = b.signal(false);
    if let Some(guard) = guard {
        guard.track(b, Draft::Enrollment, move |r| {
            r.with(request, |request| !request.trim().is_empty())
        });
    }
    col()
        .gap(SPACE_2)
        .child(
            surface_control(text_area(request.into()).build())
                .test_id("device-enrollment-request")
                .rows(2, 3)
                .disabled_when(submitting)
                .label("Device enrollment request")
                .placeholder("Paste a device enrollment request"),
        )
        .child(
            row()
                .gap(SPACE_2)
                .child(
                    secondary_action("Add device", move |w| {
                        if w.get(submitting) {
                            return;
                        }
                        let submitted = w.get(request);
                        let device_request = match serde_json::from_str::<DeviceRequest>(&submitted)
                        {
                            Ok(request) => request,
                            Err(_) => {
                                app.report(w, "Enter a valid device enrollment request");
                                return;
                            }
                        };
                        w.set(submitting, true);
                        w.set(grant, None);
                        let runtime = app.runtime(w);
                        w.spawn_in(app.scope, "Add device", move |task| async move {
                            let result = runtime.add_device(device_request).await;
                            task.write(move |w| {
                                if w.try_get(submitting).is_some() {
                                    w.set(submitting, false);
                                }
                                match result {
                                    Ok(value) if w.try_get(grant).is_some() => {
                                        match serde_json::to_string(&value) {
                                            Ok(value) => {
                                                w.set(grant, Some(value));
                                                clear_submitted(w, request, &submitted);
                                            }
                                            Err(error) => app.report(w, error),
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(error) => app.report(w, error),
                                }
                            });
                        });
                    })
                    .test_id("device-enrollment-add")
                    .disabled_when(submitting),
                )
                .child(show(
                    move |r| r.get(grant).is_some(),
                    move |_| {
                        secondary_action("Copy device grant", move |w| {
                            if let Some(text) = w.get(grant) {
                                w.request_service(
                                    ServiceRequest::WriteClipboard {
                                        items: vec![ClipboardItem::Text(text)],
                                    },
                                    move |w, result| {
                                        if result != ServiceOutcome::ClipboardWritten {
                                            app.report(w, "Could not copy the device grant");
                                        }
                                    },
                                );
                            }
                        })
                        .test_id("device-enrollment-copy-grant")
                    },
                )),
        )
}

pub(super) fn launch_at_login(app: App) -> El {
    col().child(keyed_by(
        "launch-at-login",
        move |r| r.get(app.status.launch_at_login),
        move |_, launch_at_login| {
            launch_at_login.map_or_else(el, |enabled| {
                secondary_action(
                    if enabled {
                        "Disable app launch at login"
                    } else {
                        "Launch app at login"
                    },
                    move |w| app.set_launch_at_login(w, !enabled),
                )
                .test_id("desktop-launch-at-login")
                .align_self(AlignItems::Start)
            })
        },
    ))
}

pub(super) fn daemon(app: App) -> El {
    col()
        .gap(SPACE_3)
        .child(section_heading("Background service"))
        .child(
            telemetry(bind(move |r| {
                r.get(app.data.daemon).map_or_else(
                    || "Local runtime".to_owned(),
                    |status| format!("Daemon PID {}", status.pid),
                )
            }))
            .text_size(14.0),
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
                .text_size(13.0)
                .text_color(ColorToken::TextMuted)
            },
        ))
        .child(
            row()
                .wrap(FlexWrap::Wrap)
                .gap(SPACE_2)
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

pub(super) fn keybindings() -> El {
    setting_list(
        [
            ("Command palette", "⌘K"),
            ("New thread", "⌘N"),
            ("Settings", "⌘,"),
            ("Toggle sidebar", "⌘B"),
            ("Toggle right panel", "⌘\\"),
            ("Focus composer", "⌘L"),
            ("Send message", "Return"),
            ("Stop turn", "⌘."),
            ("Close window", "⌘W"),
            ("Dismiss dialog", "Esc"),
        ]
        .map(|(label, shortcut)| {
            compact_setting_row(
                label,
                telemetry(shortcut)
                    .px(SPACE_2)
                    .py(2.0)
                    .rounded(RADIUS_SM)
                    .border(1.0)
                    .border_color(ColorToken::Border)
                    .text_size(12.0)
                    .text_color(ColorToken::TextMuted),
            )
        }),
    )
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
