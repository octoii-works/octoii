use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use octara::prelude::*;
use octara_kit::{
    ButtonVariant, PickerOptions, Size as ControlSize, button, choice_row, combobox,
    headless::{Choice, Selection},
    slider, switch, text_area, text_field,
};
use octoii_core::{
    agent::{WatchControl, WatchDirective, WatchTrigger},
    catalog::{McpConfig, McpTransport},
};
use octoii_runtime::PeerTunnelConfig;

use crate::{
    App, LaunchAgentAction, Section,
    theme::{
        AppearanceMode, CodexThemeSpec, ThemePreset, export_codex_theme, hex_rgb, parse_codex_theme,
    },
};

pub(crate) fn settings(b: &mut BuildCx<'_>, app: App) -> El {
    let daemon = col()
        .gap(8.0)
        .child(text(bind(move |r| {
            r.get(app.data.daemon).map_or_else(
                || "Local runtime".to_owned(),
                |status| format!("Daemon PID {}", status.pid),
            )
        })))
        .child(
            text(bind(move |r| match r.get(app.launch_agent) {
                Some(true) => "LaunchAgent registered",
                Some(false) => "LaunchAgent available",
                None => "",
            }))
            .text_color(ColorToken::TextMuted),
        )
        .child(
            row()
                .gap(8.0)
                .child(action("Sync now", move |w| app.sync(w)))
                .child(show(
                    move |r| r.get(app.launch_agent).is_some(),
                    move |_| {
                        keyed(
                            move |r| r.get(app.launch_agent).unwrap_or(false),
                            move |_, installed| {
                                if *installed {
                                    action("Uninstall LaunchAgent", move |w| {
                                        app.launch_agent(w, LaunchAgentAction::Uninstall)
                                    })
                                } else {
                                    action("Enable at login", move |w| {
                                        app.launch_agent(w, LaunchAgentAction::Install)
                                    })
                                }
                            },
                        )
                    },
                )),
        );
    page(app, "Settings", "settings")
        .child(group("Appearance", appearance(b, app)))
        .child(group("Models & credentials", credentials(b, app)))
        .child(group("Workspaces", workspaces(b, app)))
        .child(group("Paired devices", devices(b, app)))
        .child(group("Daemon", daemon))
}

fn appearance(b: &mut BuildCx<'_>, app: App) -> El {
    let preset = b.binding(
        move |r| {
            let system = r.get(app.system);
            r.with(app.theme, |theme| {
                let active = theme.active(system);
                ThemePreset::ALL
                    .into_iter()
                    .find(|preset| preset.spec(active.variant) == *active)
                    .map(|preset| preset.label().to_owned())
            })
        },
        move |w, preset| {
            if let Some(preset) = preset.and_then(|name| {
                ThemePreset::ALL
                    .into_iter()
                    .find(|preset| preset.label() == name)
            }) {
                apply_preset(w, app, preset);
            }
        },
    );
    let presets = b.list_from(
        ThemePreset::ALL
            .into_iter()
            .map(|preset| (preset.label().to_owned(), Choice::new(preset.label()))),
    );
    let contrast = b.binding(
        move |r| f64::from(active(r, app, |spec| spec.contrast)),
        move |w, value: f64| {
            edit_theme(w, app, |spec| {
                spec.contrast = value.round().clamp(0.0, 100.0) as u8
            })
        },
    );
    let opaque = b.binding(
        move |r| active(r, app, |spec| spec.opaque_windows),
        move |w, opaque| edit_theme(w, app, |spec| spec.opaque_windows = opaque),
    );
    let import = b.signal(String::new());
    let load = move |w: &mut WriteCx<'_>| match parse_codex_theme(w.get(import).trim()) {
        Ok(spec) => {
            w.update(app.theme, |theme| {
                theme.appearance = match spec.variant {
                    crate::theme::ThemeVariant::Light => AppearanceMode::Light,
                    crate::theme::ThemeVariant::Dark => AppearanceMode::Dark,
                };
                theme.apply(spec);
            });
            w.set(import, String::new());
        }
        Err(error) => app.report(w, error),
    };
    col()
        .gap(10.0)
        .child(
            row().gap(4.0).child(View::fragment(
                [
                    ("System", AppearanceMode::System),
                    ("Light", AppearanceMode::Light),
                    ("Dark", AppearanceMode::Dark),
                ]
                .map(|(label, mode)| {
                    action(label, move |w| app.set_appearance(w, mode))
                        .test_id(format!("appearance-{}", label.to_lowercase()))
                        .selected(bind(move |r| {
                            r.with(app.theme, |theme| theme.appearance == mode)
                        }))
                        .into_view()
                }),
            )),
        )
        .child(combobox(
            "theme-preset",
            "Theme preset",
            Selection::Single(preset),
            presets.read_only(),
            PickerOptions::default(),
            |label| {
                button("Theme preset", ControlSize::Md, ButtonVariant::Secondary).label(bind(
                    move |r| {
                        let label = r.get(label);
                        if label.is_empty() {
                            "Theme preset".into()
                        } else {
                            label
                        }
                    },
                ))
            },
            choice_row,
        ))
        .child(theme_field(
            b,
            app,
            "Surface",
            |s| s.surface.clone(),
            |s, value| s.surface = value,
            ThemeField::Color,
        ))
        .child(theme_field(
            b,
            app,
            "Ink",
            |s| s.ink.clone(),
            |s, value| s.ink = value,
            ThemeField::Color,
        ))
        .child(theme_field(
            b,
            app,
            "Accent",
            |s| s.accent.clone(),
            |s, value| s.accent = value,
            ThemeField::Color,
        ))
        .child(text(bind(move |r| {
            format!("Contrast · {}", active(r, app, |spec| spec.contrast))
        })))
        .child(slider(b, "theme-contrast", contrast, 0.0, 100.0, 1.0))
        .child(
            row()
                .gap(8.0)
                .align(AlignItems::Center)
                .child(switch(opaque).label("Opaque windows"))
                .child(text("Opaque windows")),
        )
        .child(theme_field(
            b,
            app,
            "UI font",
            |s| s.fonts.ui.clone().unwrap_or_default(),
            |s, value| s.fonts.ui = font(value),
            ThemeField::Font,
        ))
        .child(theme_field(
            b,
            app,
            "Code font",
            |s| s.fonts.code.clone().unwrap_or_default(),
            |s, value| s.fonts.code = font(value),
            ThemeField::Font,
        ))
        .child(
            text_area(import.into())
                .rows(2, 3)
                .label("Import theme")
                .placeholder("codex-theme-v1:{…}")
                .test_id("theme-import-text"),
        )
        .child(
            row()
                .gap(8.0)
                .child(action("Import theme", load).test_id("theme-import"))
                .child(
                    action("Copy theme", move |w| {
                        let theme = w.read(|r| active(r, app, export_codex_theme));
                        w.request_service(
                            ServiceRequest::WriteClipboardText { text: theme },
                            move |w, outcome| {
                                if let ServiceOutcome::Error(error) = outcome {
                                    app.report(w, error);
                                }
                            },
                        );
                    })
                    .test_id("theme-copy"),
                ),
        )
}

#[derive(Clone, Copy)]
enum ThemeField {
    Color,
    Font,
}

fn theme_field(
    b: &mut BuildCx<'_>,
    app: App,
    label: &'static str,
    get: fn(&CodexThemeSpec) -> String,
    set: fn(&mut CodexThemeSpec, String),
    kind: ThemeField,
) -> El {
    let draft = b.signal(String::new());
    b.watch(
        move |r| active(r, app, get),
        move |w, value, _| w.set(draft, value.clone()),
    );
    let save = move |w: &mut WriteCx<'_>| {
        let value = w.get(draft).trim().to_owned();
        if matches!(kind, ThemeField::Color) && hex_rgb(&value).is_none() {
            app.report(w, "Use a #RRGGBB color");
        } else {
            edit_theme(w, app, |spec| set(spec, value));
        }
    };
    row()
        .gap(10.0)
        .align(AlignItems::Center)
        .child(text(label).w(90.0).shrink(0.0))
        .child(
            text_field(draft.into())
                .label(label)
                .placeholder(if matches!(kind, ThemeField::Color) {
                    "#RRGGBB"
                } else {
                    "System default"
                })
                .on_submit(save)
                .grow(1.0)
                .min_w(0.0),
        )
        .child(action("Apply", save))
}

fn font(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn active<T>(r: &mut ReadCx<'_>, app: App, get: impl FnOnce(&CodexThemeSpec) -> T) -> T {
    let system = r.get(app.system);
    r.with(app.theme, |theme| get(theme.active(system)))
}

fn edit_theme(w: &mut WriteCx<'_>, app: App, edit: impl FnOnce(&mut CodexThemeSpec)) {
    let system = w.get(app.system);
    w.update(app.theme, |theme| {
        let mut spec = theme.active(system).clone();
        edit(&mut spec);
        theme.apply(spec);
    });
}

pub(crate) fn apply_preset(w: &mut WriteCx<'_>, app: App, preset: ThemePreset) {
    edit_theme(w, app, |spec| *spec = preset.spec(spec.variant));
}

fn credentials(b: &mut BuildCx<'_>, app: App) -> El {
    let model = b.binding(
        move |r| r.get(app.model),
        move |w, model| w.set(app.model, model),
    );
    let name = b.signal(String::new());
    let secret = b.signal(String::new());
    let names = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .secret_names
            .iter()
            .map(|name| (name.clone(), name.clone()))
            .collect()
    });
    col()
        .gap(8.0)
        .child(
            text_field(model)
                .label("Model identifier")
                .placeholder("provider/model"),
        )
        .child(each(names, |_, _, row| {
            text(bind(move |r| row.read(r).unwrap_or_default())).text_color(ColorToken::TextMuted)
        }))
        .child(
            text_field(name.into())
                .label("Vault key")
                .placeholder("Secret name"),
        )
        .child(
            text_field(secret.into())
                .label("Secret value")
                .placeholder("Secret value")
                .secure(true),
        )
        .child(action("Save credential", move |w| {
            let name = w.get(name).trim().to_owned();
            let value = w.get(secret);
            if name.is_empty() || value.is_empty() {
                return;
            }
            w.set(secret, String::new());
            let runtime = app.runtime(w);
            app.run(
                w,
                "Save credential",
                async move { runtime.set_secret(&name, value).await },
                |_, ()| {},
            );
        }))
}

pub(crate) fn workspace_picker(b: &mut BuildCx<'_>, app: App) -> View {
    let choice = b.binding(
        move |r| Some(r.get(app.workspace).unwrap_or_default()),
        move |w, id: Option<String>| w.set(app.workspace, id.filter(|id| !id.is_empty())),
    );
    let options = b.derive_list(move |r| {
        let mut choices = vec![(String::new(), Choice::new("No workspace"))];
        choices.extend(
            r.get(app.data.catalog)
                .workspaces
                .values()
                .map(|workspace| {
                    (
                        workspace.id.clone(),
                        Choice::new(&workspace.name).description(&workspace.root_path),
                    )
                }),
        );
        choices
    });
    combobox(
        "workspace-picker",
        "Workspace",
        Selection::Single(choice),
        options,
        PickerOptions::default(),
        |label| button("Workspace", ControlSize::Md, ButtonVariant::Secondary).label(label),
        choice_row,
    )
}

fn workspaces(b: &mut BuildCx<'_>, app: App) -> El {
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
        .gap(8.0)
        .child(each(list, |_, _, entry| {
            text(bind(move |r| {
                entry.with(r, |value| {
                    value
                        .map(|w| format!("{}  ·  {}", w.name, w.root_path))
                        .unwrap_or_default()
                })
            }))
            .text_color(ColorToken::TextMuted)
        }))
        .child(
            text_field(path.into())
                .label("Workspace directory")
                .placeholder("/path/to/project"),
        )
        .child(action("Register workspace", move |w| {
            let path = PathBuf::from(w.get(path).trim());
            if !path.is_absolute() {
                app.report(w, "Enter an absolute workspace path");
                return;
            }
            let runtime = app.runtime(w);
            app.run(
                w,
                "Register workspace",
                async move { runtime.register_workspace(path).await },
                |_, _| {},
            );
        }))
        .child(workspace_picker(b, app))
        .child(show(
            move |r| {
                let Some(id) = r.get(app.workspace) else {
                    return false;
                };
                let local = app.local_device(r);
                r.with(app.data.catalog, |catalog| {
                    catalog
                        .workspaces
                        .get(&id)
                        .is_some_and(|spec| spec.host_device_id != local)
                })
            },
            move |_| {
                col()
                    .gap(8.0)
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
                    .child(action("Save remote workspace", move |w| {
                        let Some(workspace) = w.get(app.workspace) else {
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
                            async move { runtime.set_remote_workspace(&workspace, config).await },
                            |_, ()| {},
                        );
                    }))
            },
        ))
}

fn devices(b: &mut BuildCx<'_>, app: App) -> El {
    let devices = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .devices
            .iter()
            .map(|(id, device)| (id.clone(), device.clone()))
            .collect()
    });
    let request = b.signal(String::new());
    let grant = b.signal(None::<String>);
    col()
        .gap(8.0)
        .child(each(devices, move |b, _, entry| {
            let device = b.memo(move |r| entry.read(r));
            row_view(
                app,
                bind(move |r| {
                    r.get(device)
                        .map(|device| format!("{}  ·  {}", device.name, device.os))
                        .unwrap_or_default()
                }),
            )
            .child(show(
                move |r| {
                    r.get(device)
                        .is_some_and(|device| device.id != app.local_device(r))
                },
                move |_| {
                    row()
                        .gap(4.0)
                        .child(action("Sync", move |w| {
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
                        .child(action("Revoke", move |w| {
                            let Some(device) = w.get(device) else {
                                return;
                            };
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
                        }))
                },
            ))
        }))
        .child(
            text_area(request.into())
                .rows(2, 3)
                .label("Device enrollment request")
                .placeholder("Paste a device enrollment request"),
        )
        .child(action("Add device", move |w| {
            let request = match serde_json::from_str(&w.get(request)) {
                Ok(request) => request,
                Err(_) => {
                    app.report(w, "Enter a valid device enrollment request");
                    return;
                }
            };
            let runtime = app.runtime(w);
            app.run(
                w,
                "Add device",
                async move { runtime.add_device(request).await },
                move |w, value| w.set(grant, serde_json::to_string(&value).ok()),
            );
        }))
        .child(show(
            move |r| r.get(grant).is_some(),
            move |_| {
                action("Copy device grant", move |w| {
                    if let Some(text) = w.get(grant) {
                        w.request_service(ServiceRequest::WriteClipboardText { text }, |_, _| {});
                    }
                })
            },
        ))
}

pub(crate) fn automations(b: &mut BuildCx<'_>, app: App) -> El {
    let minutes = b.signal(String::new());
    let reason = b.signal(String::new());
    let watches = b.derive_list(move |r| {
        r.keys(app.data.threads)
            .into_iter()
            .flat_map(|id| {
                app.data.thread(r, &id).into_iter().flat_map(move |thread| {
                    thread
                        .active_watches
                        .values()
                        .map(|watch| {
                            let trigger = match watch.trigger {
                                WatchTrigger::Timer { .. } => "Timer",
                                WatchTrigger::External { .. } => "Watch",
                            };
                            (
                                format!("{id}/{}", watch.id),
                                (
                                    id.clone(),
                                    watch.id.clone(),
                                    format!("{} · {trigger}", watch.reason),
                                ),
                            )
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect()
    });
    page(app, "Automations", "automations")
        .child(show(
            move |r| r.len(watches) == 0,
            move |_| text("No watches or alarms are active").text_color(ColorToken::TextMuted),
        ))
        .child(each(watches, move |b, _, entry| {
            let watch = b.memo(move |r| entry.read(r));
            row_view(
                app,
                bind(move |r| {
                    r.get(watch)
                        .map(|(_, _, reason)| reason)
                        .unwrap_or_default()
                }),
            )
            .child(action("Open thread", move |w| {
                if let Some((id, _, _)) = w.get(watch) {
                    app.select(w, &id);
                }
            }))
            .child(action("Run now", move |w| {
                if let Some((thread, id, _)) = w.get(watch) {
                    let runtime = app.runtime(w);
                    app.run(
                        w,
                        "Trigger watch",
                        async move {
                            runtime
                                .control_watch(&thread, WatchControl::Trigger(id))
                                .await
                        },
                        |_, _| {},
                    );
                }
            }))
            .child(action("Cancel", move |w| {
                if let Some((thread, id, _)) = w.get(watch) {
                    let runtime = app.runtime(w);
                    app.run(
                        w,
                        "Cancel watch",
                        async move {
                            runtime
                                .control_watch(
                                    &thread,
                                    WatchControl::Update(WatchDirective::Cancel(id)),
                                )
                                .await
                        },
                        |_, _| {},
                    );
                }
            }))
        }))
        .child(show(
            move |r| r.get(app.current).is_some(),
            move |_| {
                group(
                    "Schedule a timer for this thread",
                    col()
                        .gap(8.0)
                        .child(
                            text_field(minutes.into())
                                .label("Delay in minutes")
                                .placeholder("Minutes"),
                        )
                        .child(
                            text_field(reason.into())
                                .label("Timer instructions")
                                .placeholder("What should the thread do?"),
                        )
                        .child(action("Schedule timer", move |w| {
                            let Some(thread) = w.get(app.current) else {
                                return;
                            };
                            let Some(seconds) = w
                                .get(minutes)
                                .trim()
                                .parse::<u64>()
                                .ok()
                                .and_then(|value| value.checked_mul(60))
                                .filter(|value| *value > 0)
                            else {
                                app.report(w, "Enter a positive delay in minutes");
                                return;
                            };
                            let reason = w.get(reason);
                            let runtime = app.runtime(w);
                            app.run(
                                w,
                                "Schedule timer",
                                async move {
                                    runtime
                                        .schedule_watch(
                                            &thread,
                                            Duration::from_secs(seconds),
                                            reason,
                                        )
                                        .await
                                },
                                |_, _| {},
                            );
                        })),
                )
            },
        ))
}

pub(crate) fn integrations(b: &mut BuildCx<'_>, app: App) -> El {
    let list = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .mcp_servers
            .iter()
            .map(|(name, endpoint)| (name.clone(), (name.clone(), endpoint.clone())))
            .collect()
    });
    let name = b.signal(String::new());
    let endpoint = b.signal(String::new());
    let args = b.signal(String::new());
    let bearer = b.signal(String::new());
    let tools = b.signal(BTreeMap::<String, Vec<String>>::new());
    page(app, "Skills & MCP", "integrations")
        .child(group("Skills", skills(b, app)))
        .child(group(
            "MCP servers",
            col()
                .gap(8.0)
                .child(each(list, move |_, id, row| {
                    let id = id.clone();
                    let server = id.clone();
                    let list_id = id.clone();
                    col()
                        .gap(6.0)
                        .child(
                            row_view(
                                app,
                                bind(move |r| {
                                    row.with(r, |value| {
                                        value
                                            .map(|(name, endpoint)| {
                                                format!("{name}  ·  {endpoint}")
                                            })
                                            .unwrap_or_default()
                                    })
                                }),
                            )
                            .child(action("List tools", move |w| {
                                let runtime = app.runtime(w);
                                let server = server.clone();
                                let id = server.clone();
                                app.run(
                                    w,
                                    "List MCP tools",
                                    async move { runtime.mcp_tool_names(&server).await },
                                    move |w, names| {
                                        w.update(tools, |tools| {
                                            tools.insert(id, names);
                                        });
                                    },
                                );
                            }))
                            .child(action("Remove", move |w| {
                                let id = id.clone();
                                let runtime = app.runtime(w);
                                app.run(
                                    w,
                                    "Remove MCP server",
                                    async move { runtime.remove_mcp(&id).await },
                                    |_, ()| {},
                                );
                            })),
                        )
                        .child(
                            text(bind(move |r| {
                                r.with(tools, |tools| {
                                    tools
                                        .get(&list_id)
                                        .map(|names| {
                                            if names.is_empty() {
                                                "No tools published".into()
                                            } else {
                                                names.join(" · ")
                                            }
                                        })
                                        .unwrap_or_default()
                                })
                            }))
                            .text_color(ColorToken::TextMuted),
                        )
                }))
                .child(
                    text_field(name.into())
                        .label("Server name")
                        .placeholder("Server name"),
                )
                .child(
                    text_field(endpoint.into())
                        .label("Program or endpoint")
                        .placeholder("/path/to/program or https://endpoint"),
                )
                .child(
                    text_area(args.into())
                        .rows(2, 3)
                        .label("Stdio arguments")
                        .placeholder("Stdio arguments, one per line"),
                )
                .child(
                    text_field(bearer.into())
                        .label("Bearer secret name")
                        .placeholder("Vault key for optional HTTP credential"),
                )
                .child(action("Add MCP server", move |w| {
                    let name = w.get(name).trim().to_owned();
                    let endpoint = w.get(endpoint).trim().to_owned();
                    let transport =
                        if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
                            let bearer = w.get(bearer).trim().to_owned();
                            McpTransport::Http {
                                endpoint,
                                bearer_secret: (!bearer.is_empty()).then_some(bearer),
                            }
                        } else {
                            McpTransport::Stdio {
                                program: endpoint,
                                args: w.get(args).lines().map(str::to_owned).collect(),
                                env: BTreeMap::new(),
                            }
                        };
                    let runtime = app.runtime(w);
                    app.run(
                        w,
                        "Add MCP server",
                        async move { runtime.set_mcp(&name, &McpConfig { transport }).await },
                        |_, ()| {},
                    );
                })),
        ))
}

fn skills(b: &mut BuildCx<'_>, app: App) -> El {
    let saved = b.signal(Vec::<octoii_core::memory::MemoryEntry>::new());
    let title = b.signal(String::new());
    let instructions = b.signal(String::new());
    b.spawn("Load skills", move |task| async move {
        let Some(runtime) = task.write(|w| app.runtime(w)) else {
            return;
        };
        if let Ok(skills) = runtime.skills().await {
            task.write(|w| w.set(saved, skills));
        }
    });
    let list = b.derive_list(move |r| {
        r.with(saved, |entries| {
            entries
                .iter()
                .map(|entry| (entry.id.clone(), entry.title.clone()))
                .collect()
        })
    });
    col()
        .gap(8.0)
        .child(each(list, move |_, _, entry| {
            text(bind(move |r| entry.read(r).unwrap_or_default()))
        }))
        .child(
            text_field(title.into())
                .label("Skill name")
                .placeholder("Skill name"),
        )
        .child(
            text_area(instructions.into())
                .rows(2, 5)
                .label("Skill instructions")
                .placeholder("Reusable instructions"),
        )
        .child(action("Save skill", move |w| {
            let name = w.get(title);
            let body = w.get(instructions);
            let runtime = app.runtime(w);
            app.run(
                w,
                "Save skill",
                async move {
                    runtime.save_skill(name, body).await?;
                    runtime.skills().await
                },
                move |w, skills| {
                    w.set(saved, skills);
                    w.set(title, String::new());
                    w.set(instructions, String::new());
                },
            );
        }))
}

fn page(app: App, title: &'static str, id: &'static str) -> El {
    col()
        .test_id(id)
        .grow(1.0)
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .gap(24.0)
        .p(20.0)
        .child(
            row()
                .align(AlignItems::Center)
                .gap(12.0)
                .child(action("Back", move |w| app.navigate(w, Section::Thread)))
                .child(text(title).text_size(19.0).text_weight(600)),
        )
}

fn group(title: &'static str, body: El) -> El {
    col()
        .gap(10.0)
        .max_w(640.0)
        .min_w(0.0)
        .child(text(title).text_size(15.0).text_weight(600))
        .child(body)
}

fn row_view(app: App, text_value: impl IntoText) -> El {
    row().gap(8.0).align(AlignItems::Center).min_w(0.0).child(
        text(text_value)
            .grow(1.0)
            .min_w(0.0)
            .style_with(move |r, p| p.text_color(app.color(r, ColorToken::TextMuted))),
    )
}

fn action(label: &'static str, click: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    button(label, ControlSize::Sm, ButtonVariant::Secondary).on_press(click)
}
