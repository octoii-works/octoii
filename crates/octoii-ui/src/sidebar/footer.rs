use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, button, popover};
use octoii_client::reactive::{PeerPath, PeerRoute};
use octoii_core::catalog::DeviceProfile;
use octoii_ui_settings::settings::{device_enrollment, revoke_device};

use crate::{
    App,
    design::{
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
                .shrink(0.0)
                .align(AlignItems::Center)
                .gap(6.0)
                .child(
                    IconAction::circle(icons::GEAR_SIX, "Settings")
                        .size(28.0)
                        .test_id("sidebar-settings")
                        .on_press(|w| w.request_command("octoii.settings")),
                )
                .child(peers(b, app))
                .child(el().grow(1.0).a11y_hidden())
                .child(
                    row()
                        .align(AlignItems::Center)
                        .h(28.0)
                        .px(4.0)
                        .gap(2.0)
                        .rounded(Radius::Full)
                        .bg(ColorToken::SurfaceElevated)
                        .border(0.0)
                        .child(
                            IconAction::ghost(icons::MAGNIFYING_GLASS, "Filter sidebar")
                                .size(24.0)
                                .icon_size(13.0)
                                .test_id("sidebar-filter-toggle")
                                .on_press(move |w| {
                                    if w.get(state.filter_open) {
                                        state.close_filter(w);
                                    } else {
                                        state.open_filter(w);
                                    }
                                }),
                        )
                        .child(
                            IconAction::ghost(icons::FUNNEL_SIMPLE, "Activity mode")
                                .size(24.0)
                                .icon_size(13.0)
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
                        ),
                )
                .child(
                    IconAction::circle(icons::SQUARES_FOUR, "Command palette & overview")
                        .size(28.0)
                        .test_id("sidebar-commands")
                        .on_press(|w| w.request_command("octoii.commands")),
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

fn peers(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    let state = b.memo(move |r| {
        if r.get(app.status.network_online) == Some(false) {
            ("Network offline", ColorToken::Warning)
        } else if r.with(app.data.daemon, Option::is_some) {
            ("Daemon connected", ColorToken::Success)
        } else {
            ("Daemon status unavailable", ColorToken::TextMuted)
        }
    });
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("sidebar-peers")
        .popup(
            PopupOptions::default()
                .placement(Placement::ABOVE.align(Align::Start).fit(true))
                .width(290.0)
                .max_height(370.0),
        )
        .style_panel(|style| style_overlay_panel(style).p_3())
        .trigger(
            button("")
                .sm()
                .ghost()
                .build()
                .label("Daemon and peers")
                .a11y_value(move |r: &mut ReadCx<'_>| r.get(state).0)
                .size(24.0)
                .rounded(Radius::Full)
                .border(0.0)
                .child(
                    super::dot(ColorToken::TextMuted).bg(move |r: &mut ReadCx<'_>| r.get(state).1),
                ),
        )
        .content(move |b| peer_panel(b, app))
        .build(b)
}

fn peer_panel(b: &mut BuildCx<'_>, app: App) -> El {
    let peers = b.derive_list(move |r| {
        let local = app.local_device(r);
        r.with(app.data.catalog, |catalog| {
            catalog
                .devices
                .iter()
                .filter(|(_, device)| {
                    device.id != local && catalog.paired_devices.contains(&device.id)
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
            text("Daemon & peers")
                .role(Role::Heading)
                .text_sm()
                .text_weight(600),
        )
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
                                format!("{} · IPC {}", status.build, status.protocol_version)
                            })
                            .unwrap_or_default()
                    })
                })
                .test_id("sidebar-daemon-build")
            },
        ))
        .child(show(
            move |r| r.len(peers) == 0,
            |_| mono_meta("No other devices paired").pt(4.0),
        ))
        .child(each(peers, move |_, key, entry| peer_row(app, key, entry)))
        .child(show(
            move |r| r.with(app.status.last_sync, Option::is_some),
            move |_| {
                mono_meta(move |r: &mut ReadCx<'_>| r.get(app.status.last_sync).unwrap_or_default())
            },
        ))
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

fn peer_row(app: App, key: &str, entry: RowSignal<(DeviceProfile, Option<PeerPath>)>) -> El {
    row()
        .test_id(format!("sidebar-peer-{key}"))
        .align(AlignItems::Center)
        .gap_2()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        r.try_with(entry, |(device, _)| device.name.clone())
                            .unwrap_or_default()
                    })
                    .text_xs()
                    .text_overflow(TextOverflow::Ellipsis),
                )
                .child(mono_meta(move |r: &mut ReadCx<'_>| {
                    r.try_with(entry, |(_, path)| peer_status(*path))
                        .unwrap_or_default()
                })),
        )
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
