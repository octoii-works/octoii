use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, popover};
use octoii_client::reactive::{PeerPath, PeerRoute};
use octoii_core::catalog::DeviceProfile;
use octoii_ui_settings::settings::{device_enrollment, revoke_device};

use crate::{
    App,
    design::{
        keyed_by,
        menus::style_overlay_panel,
        primitives::{ActionButton, GhostTrigger, IconAction},
        stream::mono_meta,
    },
};

use super::{SidebarState, list::projection::Activity};

pub(super) fn footer(
    b: &mut BuildCx<'_>,
    app: App,
    state: SidebarState,
    activity: ReadSignal<Activity>,
) -> El {
    col()
        .test_id("sidebar-footer")
        .w(rel(1.0))
        .shrink(0.0)
        .child(undo(app))
        .child(
            row()
                .test_id("sidebar-footer-controls")
                .w(rel(1.0))
                .h(34.0)
                .shrink(0.0)
                .align(AlignItems::Center)
                .gap(2.0)
                .child(
                    IconAction::ghost(icons::GEAR_SIX, "Settings")
                        .size(24.0)
                        .icon_size(14.0)
                        .test_id("sidebar-settings")
                        .on_press(|w| w.request_command("octoii.settings")),
                )
                .child(peers(b, app, state))
                .child(
                    row()
                        .shrink(0.0)
                        .align(AlignItems::Center)
                        .gap(2.0)
                        .child(keyed_by(
                            "sidebar-group-toggle-icon",
                            move |r| r.get(state.grouped),
                            move |_, grouped| {
                                let (glyph, label) = if *grouped {
                                    (icons::FOLDER_SIMPLE, "Switch to flat thread list")
                                } else {
                                    (icons::LIST_DASHES, "Group threads by workspace")
                                };
                                IconAction::ghost(glyph, label)
                                    .size(24.0)
                                    .icon_size(13.5)
                                    .test_id("sidebar-group-toggle")
                                    .on_press(move |w| {
                                        w.update(state.grouped, |value| *value = !*value);
                                    })
                                    .build()
                            },
                        ))
                        .child(
                            IconAction::ghost(icons::FUNNEL_SIMPLE, "Activity mode")
                                .size(24.0)
                                .icon_size(13.5)
                                .test_id("sidebar-active-filter")
                                .on_press(move |w| {
                                    w.update(state.active, |active| *active = !*active);
                                })
                                .build()
                                .selected(state.active)
                                .style_with(move |r, style| {
                                    let waiting = r.get(activity).waiting;
                                    if r.get(state.active) {
                                        style
                                            .bg(ColorToken::SurfaceSelected)
                                            .text_color(ColorToken::Text)
                                    } else if waiting > 0 {
                                        style.text_color(ColorToken::Warning)
                                    } else {
                                        style
                                    }
                                }),
                        )
                        .child(
                            IconAction::ghost(icons::SQUARES_FOUR, "Command palette & overview")
                                .size(24.0)
                                .icon_size(13.5)
                                .test_id("sidebar-commands")
                                .on_press(|w| w.request_command("octoii.commands")),
                        ),
                ),
        )
}

fn undo(app: App) -> View {
    show(
        move |r| r.with(app.activity.undo, Option::is_some),
        move |_| {
            row()
                .test_id("sidebar-undo")
                .role(Role::Status)
                .align(AlignItems::Center)
                .gap_2()
                .px(4.0)
                .pb(4.0)
                .child(
                    mono_meta(move |r: &mut ReadCx<'_>| {
                        r.with(app.activity.undo, |undo| {
                            undo.as_ref().map_or("", |undo| undo.label())
                        })
                    })
                    .grow(1.0),
                )
                .child(
                    GhostTrigger::new("Undo")
                        .test_id("sidebar-undo-action")
                        .on_press(move |w| app.undo(w)),
                )
        },
    )
}

fn is_mobile_os(os: &str) -> bool {
    matches!(
        os.to_ascii_lowercase().as_str(),
        "ios" | "ipados" | "android"
    )
}

fn peers(b: &mut BuildCx<'_>, app: App, sidebar: SidebarState) -> El {
    let open = b.signal(false);
    let state = b.memo(move |r| {
        let local = app.local_device(r);
        let active_filter = r.get(sidebar.host_filter);
        let (local_name, host_count, offline_count, filtered_name) =
            r.with(app.data.catalog, |catalog| {
                let local_name = catalog
                    .devices
                    .values()
                    .find(|device| device.id == local)
                    .map(|device| device.name.clone())
                    .unwrap_or_else(|| "This Mac".into());
                let filtered_name = active_filter.as_deref().map(|key| {
                    catalog
                        .devices
                        .get(key)
                        .map(|device| device.name.clone())
                        .unwrap_or_else(|| key.to_string())
                });
                let mut remote_hosts = 0usize;
                let mut offline = 0usize;
                for (key, device) in &catalog.devices {
                    if device.id != local && catalog.paired_devices.contains(&device.id) {
                        if !is_mobile_os(&device.os) {
                            remote_hosts += 1;
                        }
                        if !catalog.peer_paths.contains_key(key) {
                            offline += 1;
                        }
                    }
                }
                (local_name, remote_hosts, offline, filtered_name)
            });
        let is_filtered = filtered_name.is_some();
        let pill_label = if let Some(name) = filtered_name {
            format!("@{name}")
        } else if host_count == 0 {
            local_name
        } else {
            let total = host_count + 1;
            if offline_count > 0 {
                format!("{total} hosts · {offline_count} off")
            } else {
                format!("{total} hosts")
            }
        };
        if r.get(app.status.network_online) == Some(false) {
            (
                "Network offline",
                pill_label,
                ColorToken::Warning,
                is_filtered,
            )
        } else if r.with(app.data.daemon, Option::is_some) {
            let dot = if offline_count > 0 {
                ColorToken::Warning
            } else {
                ColorToken::Success
            };
            ("Daemon connected", pill_label, dot, is_filtered)
        } else {
            (
                "Daemon status unavailable",
                pill_label,
                ColorToken::TextMuted,
                is_filtered,
            )
        }
    });
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("sidebar-peers")
        .popup(
            PopupOptions::default()
                .placement(Placement::ABOVE.align(Align::Start).fit(true))
                .width(304.0)
                .max_height(420.0),
        )
        .style_panel(|style| style_overlay_panel(style).p_3())
        .trigger(
            row()
                .role(Role::Button)
                .focusable()
                .label("Daemon and peers")
                .a11y_value(move |r: &mut ReadCx<'_>| r.get(state).0)
                .h(26.0)
                .grow(1.0)
                .min_w(0.0)
                .px(6.0)
                .gap(5.0)
                .align(AlignItems::Center)
                .justify(JustifyContent::Start)
                .rounded(Radius::Full)
                .border(0.0)
                .select_none()
                .cursor(CursorStyle::PointingHand)
                .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.42)))
                .when(State::PRESSED, |s| s.bg(ColorToken::SurfacePressed))
                .child(
                    super::dot(ColorToken::TextMuted).bg(move |r: &mut ReadCx<'_>| r.get(state).2),
                )
                .child(
                    text(move |r: &mut ReadCx<'_>| r.get(state).1)
                        .text_size(11.5)
                        .text_weight(500)
                        .text_color(move |r: &mut ReadCx<'_>| {
                            let (_, _, color, is_filtered) = r.get(state);
                            if is_filtered {
                                ColorToken::Accent
                            } else if color == ColorToken::Warning {
                                ColorToken::Warning
                            } else {
                                ColorToken::TextMuted
                            }
                        })
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis),
                ),
        )
        .content(move |b| peer_panel(b, app, sidebar, open))
        .build(b)
        .grow(1.0)
        .min_w(0.0)
}

fn peer_panel(
    b: &mut BuildCx<'_>,
    app: App,
    sidebar: SidebarState,
    popover_open: Signal<bool>,
) -> El {
    let local_host = b.memo(move |r| {
        let local = app.local_device(r);
        r.with(app.data.catalog, |catalog| {
            catalog
                .devices
                .iter()
                .find(|(_, device)| device.id == local)
                .map(|(key, device)| (Some(key.clone()), device.name.clone()))
                .unwrap_or_else(|| (None, "This Mac".into()))
        })
    });
    let remote_hosts = b.derive_list(move |r| {
        let local = app.local_device(r);
        r.with(app.data.catalog, |catalog| {
            catalog
                .devices
                .iter()
                .filter(|(_, device)| {
                    device.id != local
                        && catalog.paired_devices.contains(&device.id)
                        && !is_mobile_os(&device.os)
                })
                .map(|(key, device)| {
                    (
                        key.clone(),
                        (device.clone(), catalog.peer_paths.get(key).copied()),
                    )
                })
                .collect()
        })
    });
    let mobile_devices = b.derive_list(move |r| {
        let local = app.local_device(r);
        r.with(app.data.catalog, |catalog| {
            catalog
                .devices
                .iter()
                .filter(|(_, device)| {
                    device.id != local
                        && catalog.paired_devices.contains(&device.id)
                        && is_mobile_os(&device.os)
                })
                .map(|(key, device)| {
                    (
                        key.clone(),
                        (device.clone(), catalog.peer_paths.get(key).copied()),
                    )
                })
                .collect()
        })
    });
    let pairing = b.signal(false);
    col()
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .gap_2()
        .child(
            row()
                .w(rel(1.0))
                .align(AlignItems::Center)
                .justify(JustifyContent::SpaceBetween)
                .child(
                    text("Execution hosts")
                        .role(Role::Heading)
                        .text_sm()
                        .text_weight(600),
                )
                .child(show(
                    move |r| r.with(sidebar.host_filter, Option::is_some),
                    move |_| {
                        GhostTrigger::new("Show all")
                            .test_id("sidebar-host-filter-clear")
                            .on_press(move |w| {
                                w.set(sidebar.host_filter, None);
                                w.set(popover_open, false);
                            })
                    },
                )),
        )
        .child(local_host_row(app, sidebar, popover_open, local_host))
        .child(each(remote_hosts, move |_, key, entry| {
            peer_row(app, sidebar, popover_open, key, entry, true)
        }))
        .child(show(
            move |r| r.len(mobile_devices) > 0,
            move |_| {
                col()
                    .gap(4.0)
                    .pt(4.0)
                    .child(
                        text("PAIRED DEVICES · E2EE ROSTER")
                            .text_size(10.0)
                            .text_weight(600)
                            .text_color(ColorToken::TextMuted.alpha(0.72)),
                    )
                    .child(each(mobile_devices, move |_, key, entry| {
                        peer_row(app, sidebar, popover_open, key, entry, false)
                    }))
            },
        ))
        .child(show(
            move |r| r.len(remote_hosts) == 0 && r.len(mobile_devices) == 0,
            |_| mono_meta("No other devices paired").pt(2.0),
        ))
        .child(
            col()
                .pt(4.0)
                .gap(2.0)
                .child(
                    mono_meta(move |r: &mut ReadCx<'_>| {
                        r.with(app.data.daemon, |daemon| {
                            daemon.as_ref().map_or_else(
                                || "Resident daemon status unavailable".into(),
                                |status| format!("Local socket connected · PID {}", status.pid),
                            )
                        })
                    })
                    .test_id("sidebar-daemon-status"),
                )
                .child(show(
                    move |r| r.get(app.status.network_online) == Some(false),
                    |_| mono_meta("Network offline").test_id("sidebar-network-offline"),
                ))
                .child(show(
                    move |r| r.with(app.data.daemon, Option::is_some),
                    move |_| {
                        mono_meta(move |r: &mut ReadCx<'_>| {
                            r.with(app.data.daemon, |daemon| {
                                daemon
                                    .as_ref()
                                    .map(|status| {
                                        format!(
                                            "{} · IPC {}",
                                            status.build, status.protocol_version
                                        )
                                    })
                                    .unwrap_or_default()
                            })
                        })
                        .test_id("sidebar-daemon-build")
                    },
                ))
                .child(show(
                    move |r| r.with(app.status.last_sync, Option::is_some),
                    move |_| {
                        mono_meta(move |r: &mut ReadCx<'_>| {
                            r.get(app.status.last_sync).unwrap_or_default()
                        })
                    },
                )),
        )
        .child(
            row()
                .pt(4.0)
                .gap_2()
                .child(
                    ActionButton::subtle("Sync now")
                        .test_id("sidebar-sync")
                        .on_press(move |w| app.sync(w)),
                )
                .child(
                    ActionButton::subtle("Pair a device")
                        .test_id("sidebar-pair")
                        .on_press(move |w| w.update(pairing, |open| *open = !*open))
                        .build()
                        .expanded(pairing),
                ),
        )
        .child(show(
            move |r| r.get(pairing),
            move |b| device_enrollment(b, app),
        ))
}

fn local_host_row(
    app: App,
    sidebar: SidebarState,
    popover_open: Signal<bool>,
    local_host: ReadSignal<(Option<String>, String)>,
) -> El {
    let is_selected = move |r: &mut ReadCx<'_>| {
        let Some(local_key) = r.get(local_host).0 else {
            return false;
        };
        r.with(sidebar.host_filter, |filter| {
            filter.as_deref() == Some(local_key.as_str())
        })
    };
    row()
        .test_id("sidebar-local-host")
        .role(Role::Button)
        .focusable()
        .w(rel(1.0))
        .px(6.0)
        .py(5.0)
        .rounded(6.0)
        .align(AlignItems::Center)
        .gap(8.0)
        .cursor(CursorStyle::PointingHand)
        .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.42)))
        .when(State::PRESSED, |s| s.bg(ColorToken::SurfacePressed))
        .on_press(move |w| {
            let Some(local_key) = w.get(local_host).0 else {
                return;
            };
            w.update(sidebar.host_filter, |filter| {
                if filter.as_deref() == Some(local_key.as_str()) {
                    *filter = None;
                } else {
                    *filter = Some(local_key);
                }
            });
            w.set(popover_open, false);
        })
        .child(
            super::dot(ColorToken::Success).bg(move |r: &mut ReadCx<'_>| {
                if r.with(app.data.daemon, Option::is_some) {
                    ColorToken::Success
                } else {
                    ColorToken::TextMuted
                }
            }),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| r.get(local_host).1)
                        .text_xs()
                        .text_weight(500)
                        .text_overflow(TextOverflow::Ellipsis),
                )
                .child(mono_meta("This device · local")),
        )
        .child(show(is_selected, |_| {
            icon(icons::CHECK.into())
                .w(12.0)
                .h(12.0)
                .text_color(ColorToken::Accent)
        }))
}

fn peer_row(
    app: App,
    sidebar: SidebarState,
    popover_open: Signal<bool>,
    key: &str,
    entry: RowSignal<(DeviceProfile, Option<PeerPath>)>,
    filterable: bool,
) -> El {
    let key_owned = key.to_string();
    let key_selected = key_owned.clone();
    let key_press = key_owned.clone();
    let row_body = col()
        .grow(1.0)
        .min_w(0.0)
        .child(
            text(move |r: &mut ReadCx<'_>| {
                r.try_with(entry, |(device, _)| device.name.clone())
                    .unwrap_or_default()
            })
            .text_xs()
            .text_weight(500)
            .text_overflow(TextOverflow::Ellipsis),
        )
        .child(mono_meta(move |r: &mut ReadCx<'_>| {
            r.try_with(entry, |(_, path)| peer_status(*path))
                .unwrap_or_default()
        }));

    let leading = if filterable {
        super::dot(ColorToken::TextMuted).bg(move |r: &mut ReadCx<'_>| {
            if r.try_with(entry, |(_, path)| path.is_some())
                .unwrap_or(false)
            {
                ColorToken::Success
            } else {
                ColorToken::Warning
            }
        })
    } else {
        icon(icons::DEVICE_MOBILE.into())
            .w(13.0)
            .h(13.0)
            .text_color(ColorToken::TextMuted)
    };

    let main_trigger = if filterable {
        row()
            .role(Role::Button)
            .focusable()
            .grow(1.0)
            .min_w(0.0)
            .px(6.0)
            .py(4.0)
            .rounded(6.0)
            .align(AlignItems::Center)
            .gap(8.0)
            .cursor(CursorStyle::PointingHand)
            .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.42)))
            .when(State::PRESSED, |s| s.bg(ColorToken::SurfacePressed))
            .on_press(move |w| {
                let target = key_press.clone();
                w.update(sidebar.host_filter, |filter| {
                    if filter.as_deref() == Some(target.as_str()) {
                        *filter = None;
                    } else {
                        *filter = Some(target);
                    }
                });
                w.set(popover_open, false);
            })
            .child(leading)
            .child(row_body)
            .child(show(
                move |r| {
                    r.with(sidebar.host_filter, |filter| {
                        filter.as_deref() == Some(key_selected.as_str())
                    })
                },
                |_| {
                    icon(icons::CHECK.into())
                        .w(12.0)
                        .h(12.0)
                        .text_color(ColorToken::Accent)
                },
            ))
    } else {
        row()
            .grow(1.0)
            .min_w(0.0)
            .px(6.0)
            .py(4.0)
            .align(AlignItems::Center)
            .gap(8.0)
            .child(leading)
            .child(row_body)
    };

    row()
        .test_id(format!("sidebar-peer-{key}"))
        .w(rel(1.0))
        .align(AlignItems::Center)
        .gap(4.0)
        .child(main_trigger)
        .child(
            IconAction::ghost(icons::USER_MINUS, "Revoke device")
                .size(24.0)
                .test_id(format!("sidebar-peer-revoke-{key}"))
                .on_press(move |w| {
                    if let Some((device, _)) = w.try_get(entry) {
                        revoke_device(w, app, device);
                    }
                }),
        )
}

fn peer_status(path: Option<PeerPath>) -> String {
    let Some(path) = path else {
        return "Offline".into();
    };
    let route = match path.via {
        PeerRoute::Direct => "Direct",
        PeerRoute::Ice => "ICE",
        PeerRoute::Relay => "Relay",
        PeerRoute::Custom(_) => "Custom",
    };
    format!("Online · {route} · {} ms", path.rtt_ms)
}
