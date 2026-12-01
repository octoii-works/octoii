//! Settings for models, accounts, workspaces, secrets, and host services.

use std::path::{Path, PathBuf};

use octara::module::ModuleError;
use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    FormDefinition, FormField, FormState, ListboxState, PopupOptions, button, combobox, form_field,
    form_submit,
    headless::{Choice, ComboboxState, SelectionModel},
    kbd, select, switch, text_area, text_field,
};
use octara_picker::{PickFolder, PickedFolder};
use octoii_client::{DeviceId, DeviceRequest, PeerTunnelConfig};
use octoii_core::catalog::{
    DeviceProfile, HarnessInstanceDescriptor, WorkspaceColor, WorkspaceMarker,
};

use octoii_ui_core::{
    App, LaunchAgentAction,
    design::{
        controls::{compact_setting_row, frameless_input, setting_row},
        popups::{choice_details, style_combobox_popover, style_select_popover},
        surface::section_heading,
        tokens::{SPACE_2, SPACE_3, SPACE_4},
        workbench::{telemetry, workspace_color},
    },
    security::SecurityRequest,
};

use super::{Draft, LeaveGuard, registry::Setting};

fn secondary_action(label: &'static str, click: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    button(label)
        .sm()
        .ghost()
        .on_press(click)
        .build()
        .bg(ColorToken::Text.alpha(0.04))
        .hover(|style| style.bg(ColorToken::Text.alpha(0.08)))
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

pub(super) fn model(b: &mut BuildCx<'_>, app: App, setting: &Setting) -> El {
    let model = b.binding(
        move |r| r.get(app.composer.model),
        move |w, model| w.set(app.composer.model, model),
    );
    setting_row(
        setting.name,
        setting.help,
        frameless_input(
            text_field(model)
                .test_id("settings-model-identifier")
                .label(setting.name)
                .placeholder("provider/model")
                .text_family(FontFamilyToken::Mono)
                .build(),
        ),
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
            style_combobox_popover(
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
                .pt(SPACE_2)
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
    style_combobox_popover(
        combobox(ComboboxState::new(b, options, selection))
            .test_id("workspace-picker")
            .label("Workspace")
            .placeholder("Search workspaces…")
            .popup(PopupOptions::default().width(260.0))
            .render(choice_details(choice)),
    )
    .build(b)
    .into_view()
}

pub(super) fn workspace_markers(
    b: &mut BuildCx<'_>,
    app: App,
    guard: LeaveGuard,
    setting: &Setting,
) -> El {
    const EMOJI_ID: &str = "workspace-marker-emoji";
    const EMOJI_LABEL: &str = "Workspace emoji";
    let selected = b.signal(None::<String>);
    let saving = b.signal(false);
    let workspaces = b.derive_list(move |r| {
        r.with(app.data.catalog, |catalog| {
            catalog
                .workspaces
                .iter()
                .map(|(id, workspace)| (id.clone(), Choice::new(&workspace.name)))
                .collect()
        })
    });
    let target = b.memo(move |r| {
        let id = r.get(selected);
        r.with(app.data.catalog, |catalog| {
            let workspace = id
                .as_ref()
                .and_then(|id| catalog.workspaces.get(id))
                .or_else(|| catalog.workspaces.values().next())?;
            Some((workspace.id.clone(), workspace.marker.clone()))
        })
    });
    let initial = b.sample(target);
    let draft = b.signal(initial.as_ref().map_or_else(Default::default, marker_draft));
    b.watch(
        move |r| r.get(target),
        move |w, next, previous| {
            let previous = previous.and_then(Option::as_ref);
            let next = next.as_ref();
            if next.map(|(id, _)| id) != previous.map(|(id, _)| id)
                || previous.is_some_and(|(_, marker)| !w.with(draft, |edit| edit.changed(marker)))
            {
                w.set_if_changed(draft, next.map_or_else(Default::default, marker_draft));
            }
        },
    );
    let changed = b.memo(move |r| {
        r.with2(target, draft, |target, edit| {
            target
                .as_ref()
                .is_some_and(|(_, marker)| edit.changed(marker))
        })
    });
    guard.track(b, Draft::WorkspaceMarkers, move |r| r.get(changed));
    let selected_workspace = b.binding(
        move |r| r.with(target, |target| target.as_ref().map(|(id, _)| id.clone())),
        move |w, id| {
            if !w.get(changed) && !w.get(saving) {
                w.set(selected, id);
            }
        },
    );
    let emoji = b.binding(
        move |r| r.with(draft, |edit| edit.emoji.clone()),
        move |w, emoji| w.update(draft, |edit| edit.emoji = emoji),
    );
    let form = FormState::new(
        b,
        FormDefinition::new().field(FormField::new(EMOJI_ID, EMOJI_LABEL, emoji).validate(
            |emoji| {
                WorkspaceMarker::new(emoji, None)
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            },
        )),
    );
    col()
        .gap(SPACE_2)
        .child(section_heading(setting.name))
        .child(show(
            move |r| r.with(target, Option::is_none),
            |_| text("Register a workspace to customize its marker").text_muted(),
        ))
        .child(show(
            move |r| r.with(target, Option::is_some),
            move |b| {
                let selection = SelectionModel::single(b, selected_workspace);
                let picker = style_select_popover(
                    select(ListboxState::new(b, workspaces, selection))
                        .test_id("workspace-marker-workspace")
                        .label("Workspace"),
                )
                .build(b)
                .disabled(move |r: &mut ReadCx<'_>| r.get(changed) || r.get(saving));
                form.root(col())
                    .gap(SPACE_2)
                    .child(picker)
                    .child(
                        form_field(form)
                            .test_id(EMOJI_ID)
                            .label(EMOJI_LABEL)
                            .control(frameless_input(
                                text_field(emoji)
                                    .placeholder("Optional")
                                    .disabled(saving)
                                    .build(),
                            )),
                    )
                    .child(marker_color_picker(b, draft).disabled_when(saving))
                    .child(
                        row().gap(SPACE_2).child((
                            form_submit(form)
                                .content(text("Save marker"))
                                .test_id("workspace-marker-save")
                                .on_valid(move |w| {
                                    let Some((workspace, _)) = w.get(target) else {
                                        return;
                                    };
                                    save_marker(w, app, workspace, draft, saving);
                                })
                                .build()
                                .disabled(move |r: &mut ReadCx<'_>| {
                                    !r.get(changed) || r.get(saving)
                                }),
                            button("Discard edits")
                                .sm()
                                .test_id("workspace-marker-discard")
                                .on_press(move |w| {
                                    let next = w.read(|r| {
                                        r.with(target, |target| {
                                            target
                                                .as_ref()
                                                .map_or_else(Default::default, marker_draft)
                                        })
                                    });
                                    w.set_if_changed(draft, next);
                                })
                                .build()
                                .disabled(move |r: &mut ReadCx<'_>| {
                                    !r.get(changed) || r.get(saving)
                                }),
                        )),
                    )
            },
        ))
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct MarkerDraft {
    emoji: String,
    color: Option<WorkspaceColor>,
}

impl MarkerDraft {
    fn changed(&self, saved: &WorkspaceMarker) -> bool {
        !WorkspaceMarker::new(&self.emoji, self.color).is_ok_and(|marker| marker == *saved)
    }
}

fn marker_draft((_, marker): &(String, WorkspaceMarker)) -> MarkerDraft {
    MarkerDraft {
        emoji: marker.emoji().unwrap_or_default().to_owned(),
        color: marker.color,
    }
}

fn marker_color(label: &str) -> Option<WorkspaceColor> {
    WorkspaceColor::ALL
        .into_iter()
        .find(|color| color.label() == label)
}

fn marker_color_picker(b: &mut BuildCx<'_>, draft: Signal<MarkerDraft>) -> El {
    const NONE: &str = "No color";
    let choices = b.list_from(
        std::iter::once(NONE)
            .chain(WorkspaceColor::ALL.map(WorkspaceColor::label))
            .map(|label| (label, Choice::new(label))),
    );
    let value = b.binding(
        move |r| {
            r.with(draft, |edit| {
                Some(edit.color.map_or(NONE, WorkspaceColor::label))
            })
        },
        move |w, label: Option<&str>| {
            if let Some(label) = label {
                w.update(draft, |edit| edit.color = marker_color(label));
            }
        },
    );
    let selection = SelectionModel::single(b, value);
    style_select_popover(
        select(ListboxState::new(b, choices, selection))
            .test_id("workspace-marker-color")
            .label("Workspace color")
            .render(|_, label, _| {
                row()
                    .align(AlignItems::Center)
                    .gap(SPACE_2)
                    .children(marker_color(label).map(|color| {
                        el().size(12)
                            .rounded(RadiusToken::Sm)
                            .bg(workspace_color(color))
                            .a11y_hidden()
                    }))
                    .child(text(*label))
            }),
    )
    .build(b)
}

fn save_marker(
    w: &mut WriteCx<'_>,
    app: App,
    workspace: String,
    draft: Signal<MarkerDraft>,
    saving: Signal<bool>,
) {
    if w.get(saving) {
        return;
    }
    let submitted = w.get(draft);
    let marker = WorkspaceMarker::new(&submitted.emoji, submitted.color)
        .expect("form validated the workspace emoji");
    let runtime = app.runtime(w);
    w.set(saving, true);
    w.spawn_in(app.scope, "Save workspace marker", move |task| async move {
        let result = runtime.set_workspace_marker(&workspace, marker).await;
        task.write(move |w| {
            if w.try_get(saving).is_some() {
                w.set(saving, false);
            }
            if let Err(error) = result {
                app.report(w, error);
            }
        });
    });
}

pub(super) fn workspaces(b: &mut BuildCx<'_>, app: App, guard: LeaveGuard) -> El {
    const PATH_ID: &str = "settings-workspace-path";
    const PATH_LABEL: &str = "Workspace directory";
    let path = b.signal(String::new());
    let direct = b.signal(String::new());
    let relays = b.signal(String::new());
    let path_form = FormState::new(
        b,
        FormDefinition::new().field(FormField::new(PATH_ID, PATH_LABEL, path.into()).validate(
            |path: &String| {
                if Path::new(path.trim()).is_absolute() {
                    Ok(())
                } else {
                    Err("Enter an absolute workspace path".into())
                }
            },
        )),
    );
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
            path_form
                .root(col())
                .gap(SPACE_2)
                .child(
                    row()
                        .gap(SPACE_2)
                        .align(AlignItems::End)
                        .child(
                            form_field(path_form)
                                .test_id(PATH_ID)
                                .label(PATH_LABEL)
                                .control(frameless_input(
                                    text_field(path.into()).placeholder("/path/to/project").build(),
                                ))
                                .grow(1.0),
                        )
                        .child(browse_workspace(app, path)),
                )
                .child(
                    row()
                        .gap(SPACE_2)
                        .align(AlignItems::Center)
                        .child(
                            form_submit(path_form)
                                .content(text("Register workspace"))
                                .on_valid(move |w| {
                                    let directory = PathBuf::from(w.get(path).trim());
                                    register_workspace(w, app, directory, path);
                                }),
                        )
                        .child(workspace_picker(b, app)),
                ),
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
                        text_area(direct.into())
                            .rows(1, 3)
                            .label("Direct addresses")
                            .placeholder("Direct socket addresses, one per line"),
                    )
                    .child(
                        text_area(relays.into())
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
    button("Browse…")
        .sm()
        .leading(icon(icons::FOLDER_OPEN.into()).size(14.0).a11y_hidden())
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
        .build()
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
    const REQUEST_ID: &str = "device-enrollment-request";
    const REQUEST_LABEL: &str = "Device enrollment request";
    let request = b.signal(String::new());
    let grant = b.signal(None::<String>);
    let submitting = b.signal(false);
    let form = FormState::new(
        b,
        FormDefinition::new().field(
            FormField::new(REQUEST_ID, REQUEST_LABEL, request.into()).validate(|text: &String| {
                serde_json::from_str::<DeviceRequest>(text)
                    .map(|_| ())
                    .map_err(|_| "Enter a valid device enrollment request".into())
            }),
        ),
    );
    if let Some(guard) = guard {
        guard.track(b, Draft::Enrollment, move |r| {
            r.with(request, |request| !request.trim().is_empty())
        });
    }
    form.root(col())
        .gap(SPACE_2)
        .child(
            form_field(form)
                .test_id(REQUEST_ID)
                .label(REQUEST_LABEL)
                .control(
                    text_area(request.into())
                        .rows(2, 3)
                        .disabled(submitting)
                        .placeholder("Paste a device enrollment request")
                        .build(),
                ),
        )
        .child(
            row()
                .gap(SPACE_2)
                .child(
                    form_submit(form)
                        .content(text("Add device"))
                        .test_id("device-enrollment-add")
                        .on_valid(move |w| {
                            if !w.get(submitting) {
                                add_device(w, app, request, grant, submitting);
                            }
                        })
                        .build()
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

fn add_device(
    w: &mut WriteCx<'_>,
    app: App,
    request: Signal<String>,
    grant: Signal<Option<String>>,
    submitting: Signal<bool>,
) {
    let submitted = w.get(request);
    let device_request = serde_json::from_str::<DeviceRequest>(&submitted)
        .expect("form validated the device request");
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
                Ok(value) if w.try_get(grant).is_some() => match serde_json::to_string(&value) {
                    Ok(value) => {
                        w.set(grant, Some(value));
                        clear_submitted(w, request, &submitted);
                    }
                    Err(error) => app.report(w, error),
                },
                Ok(_) => {}
                Err(error) => app.report(w, error),
            }
        });
    });
}

pub(super) fn launch_at_login(b: &mut BuildCx<'_>, app: App, setting: &Setting) -> El {
    let value = b.binding(
        move |r| r.get(app.status.launch_at_login).unwrap_or_default(),
        move |w, value| app.set_launch_at_login(w, value),
    );
    setting_row(
        setting.name,
        setting.help,
        switch(value)
            .label(setting.name)
            .test_id("desktop-launch-at-login"),
    )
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
        .map(|(label, shortcut)| {
            compact_setting_row(
                label,
                kbd(shortcut)
                    .border(0.0)
                    .bg(ColorToken::Text.alpha(0.04))
                    .rounded(4.0),
            )
        }),
    );
    col()
        .pt(SPACE_4)
        .gap(SPACE_2)
        .child((section_heading("Keyboard shortcuts"), bindings))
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
