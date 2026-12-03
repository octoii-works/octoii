//! Workspaces, markers, and paired devices settings section.

use std::path::{Path, PathBuf};

use octara::module::ModuleError;
use octara::prelude::*;
use octara_kit::icons;
use octara_kit::{
    FormDefinition, FormField, FormState, ListboxState, PopupOptions, button, combobox, form_field,
    form_submit,
    headless::{Choice, ComboboxState, SelectionModel},
    select, text_area, text_field,
};
use octara_modules::picker::{PickFolder, PickedFolder};
use octoii_client::{DeviceRequest, PeerTunnelConfig};
use octoii_core::catalog::{DeviceProfile, WorkspaceColor, WorkspaceMarker};
use octoii_ui_core::{App, design::workbench::workspace_color};

use super::{
    super::{Draft, LeaveGuard, registry::Setting},
    choice_details, frameless_field, secondary_action, section_title, style_combobox, style_select,
};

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
    style_combobox(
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

pub(crate) fn workspace_markers(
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
        .gap_2()
        .child(section_title(setting.name))
        .child(show(
            move |r| r.with(target, Option::is_none),
            |_| text("Register a workspace to customize its marker").text_muted(),
        ))
        .child(show(
            move |r| r.with(target, Option::is_some),
            move |b| {
                let selection = SelectionModel::single(b, selected_workspace);
                let picker = style_select(
                    select(ListboxState::new(b, workspaces, selection))
                        .test_id("workspace-marker-workspace")
                        .label("Workspace"),
                )
                .build(b)
                .disabled(move |r: &mut ReadCx<'_>| r.get(changed) || r.get(saving));
                form.root(col())
                    .gap_2()
                    .child(picker)
                    .child(
                        form_field(form)
                            .test_id(EMOJI_ID)
                            .label(EMOJI_LABEL)
                            .control(frameless_field(
                                text_field(emoji)
                                    .placeholder("Optional")
                                    .disabled(saving)
                                    .build(),
                            )),
                    )
                    .child(marker_color_picker(b, draft).disabled_when(saving))
                    .child(
                        row().gap_2().child((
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
    style_select(
        select(ListboxState::new(b, choices, selection))
            .test_id("workspace-marker-color")
            .label("Workspace color")
            .render(|_, label, _| {
                row()
                    .align(AlignItems::Center)
                    .gap_2()
                    .children(marker_color(label).map(|color| {
                        el().size(12)
                            .rounded_sm()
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

pub(crate) fn workspaces(b: &mut BuildCx<'_>, app: App, guard: LeaveGuard) -> El {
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
        .gap_3()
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
            .text_sm()
            .text_color(ColorToken::TextMuted)
        }))
        .child(
            path_form
                .root(col())
                .gap_2()
                .child(
                    row()
                        .gap_2()
                        .align(AlignItems::End)
                        .child(
                            form_field(path_form)
                                .test_id(PATH_ID)
                                .label(PATH_LABEL)
                                .control(frameless_field(
                                    text_field(path.into()).placeholder("/path/to/project").build(),
                                ))
                                .grow(1.0),
                        )
                        .child(browse_workspace(app, path)),
                )
                .child(
                    row()
                        .gap_2()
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
                    .gap_2()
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

pub(crate) fn devices(b: &mut BuildCx<'_>, app: App, guard: LeaveGuard) -> El {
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
        .gap_3()
        .child(section_title("Paired devices"))
        .child(each(devices, move |b, _, entry| {
            let device = b.memo(move |r| r.try_get(entry));
            row()
                .gap_2()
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
                    .text_sm()
                    .text_color(ColorToken::TextMuted),
                )
                .child(show(
                    move |r| {
                        r.get(device)
                            .is_some_and(|device| device.id != app.local_device(r))
                    },
                    move |_| {
                        row()
                            .gap_2()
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
        .gap_2()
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
                .gap_2()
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
