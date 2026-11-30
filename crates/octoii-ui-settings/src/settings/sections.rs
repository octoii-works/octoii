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
use octoii_client::{DeviceRequest, PeerTunnelConfig};
use octoii_core::catalog::DeviceProfile;

use octoii_ui_core::{
    App, LaunchAgentAction,
    design::{
        controls::{compact_setting_row, setting_list, surface_control},
        keyed_by,
        popups::{choice_details, picker_popup},
        surface::section_heading,
        tokens::{RADIUS_SM, SPACE_2, SPACE_3},
    },
    security::SecurityRequest,
};

fn secondary_action(label: &'static str, click: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    surface_control(button(label).sm().secondary().build()).on_press(click)
}

pub(super) fn models(b: &mut BuildCx<'_>, app: App) -> El {
    let model = b.binding(
        move |r| r.get(app.composer.model),
        move |w, model| w.set(app.composer.model, model),
    );
    let names = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .secret_names
            .iter()
            .map(|name| (name.clone(), name.clone()))
            .collect()
    });
    col()
        .gap(SPACE_3)
        .child(section_heading("Models & credentials"))
        .child(
            surface_control(text_field(model).build())
                .label("Model identifier")
                .placeholder("provider/model"),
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

pub(super) fn workspaces(b: &mut BuildCx<'_>, app: App) -> El {
    let path = b.signal(String::new());
    let direct = b.signal(String::new());
    let relays = b.signal(String::new());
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
                    register_workspace(w, app, directory);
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
                            let direct = w.get(direct);
                            let direct_addrs = match direct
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
                            let relays = w
                                .get(relays)
                                .lines()
                                .map(str::trim)
                                .filter(|line| !line.is_empty())
                                .map(str::to_owned)
                                .collect();
                            let config = PeerTunnelConfig {
                                direct_addrs,
                                relays,
                            };
                            let runtime = app.runtime(w);
                            app.run(
                                w,
                                "Configure remote workspace",
                                async move {
                                    runtime.set_remote_workspace(&workspace, config).await
                                },
                                |_, ()| {},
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
                    register_workspace(w, app, directory);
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

fn register_workspace(w: &mut WriteCx<'_>, app: App, directory: impl AsRef<Path> + 'static) {
    if !directory.as_ref().is_absolute() {
        app.report(w, "Enter an absolute workspace path");
        return;
    }
    let runtime = app.runtime(w);
    app.run(
        w,
        "Register workspace",
        // Keep a picked folder's security scope alive through registration on iOS.
        async move {
            runtime
                .register_workspace(directory.as_ref().to_owned())
                .await
        },
        |_, _| {},
    );
}

pub(super) fn devices(b: &mut BuildCx<'_>, app: App) -> El {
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
        .child(device_enrollment(b, app))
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
    let request = b.signal(String::new());
    let grant = b.signal(None::<String>);
    let submitting = b.signal(false);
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
                        let request = match serde_json::from_str::<DeviceRequest>(&w.get(request)) {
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
                            let result = runtime.add_device(request).await;
                            task.write(move |w| {
                                if w.try_get(submitting).is_some() {
                                    w.set(submitting, false);
                                }
                                match result {
                                    Ok(value) if w.try_get(grant).is_some() => {
                                        match serde_json::to_string(&value) {
                                            Ok(value) => w.set(grant, Some(value)),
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

pub(super) fn daemon(app: App) -> El {
    col()
        .gap(SPACE_3)
        .child(keyed_by(
            "launch-at-login",
            move |r| r.get(app.status.launch_at_login),
            move |_, launch_at_login| {
                launch_at_login.map_or_else(el, |enabled| {
                    col()
                        .gap(SPACE_2)
                        .child(section_heading("Desktop app"))
                        .child(
                            secondary_action(
                                if enabled {
                                    "Disable app launch at login"
                                } else {
                                    "Launch app at login"
                                },
                                move |w| app.set_launch_at_login(w, !enabled),
                            )
                            .test_id("desktop-launch-at-login"),
                        )
                })
            },
        ))
        .child(section_heading("Background service"))
        .child(
            text(bind(move |r| {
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
                text(shortcut)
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
