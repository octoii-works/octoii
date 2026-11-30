use std::sync::Arc;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, button, icon_button, popover};
use octoii_client::reactive::{PeerPath, PeerRoute};
use octoii_core::catalog::DeviceProfile;
use octoii_ui_settings::settings::{device_enrollment, revoke_device};

use crate::{
    App, Section,
    design::{
        controls::quiet_text,
        surface::{hairline_divider, popover_style},
        tokens::{APP_RAIL_WIDTH, CONTROL_SM, SPACE_2, SPACE_3},
        workbench::{ActionGlyph, HAIRLINE},
    },
};

use super::dot;

const RAIL_PITCH: f32 = 38.0;

static RAIL: CompiledStyle = CompiledStyle::new(
    [
        CompiledStyle::fingerprint("octoii app rail layout"),
        CompiledStyle::fingerprint("octoii app rail edge"),
        0,
    ],
    &[
        StyleProp::Width(px(APP_RAIL_WIDTH)),
        StyleProp::Shrink(0.0),
        StyleProp::Gap(px(RAIL_PITCH - CONTROL_SM)),
        StyleProp::AlignItems(AlignItems::Center),
        StyleProp::PaddingBottom(px(7.0)),
        StyleProp::BorderRight(px(1.0)),
    ],
    &[StyleProp::StaticColor(ColorTarget::Border, &HAIRLINE)],
    &[],
    &[],
);

#[ui]
pub(crate) fn app_rail(b: &mut BuildCx<'_>, app: App) -> El {
    let viewport = b.viewport();
    let compact = move |r: &mut ReadCx<'_>| r.get(app.layout.compact);
    let room = move |r: &mut ReadCx<'_>| {
        let titlebar = if compact(r) {
            0.0
        } else {
            r.get(app.layout.chrome_padding).bottom.max(36.0)
        };
        r.get(viewport).size.height - titlebar - 14.0
    };
    col()
        .compiled_style(&RAIL)
        .test_id("app-rail")
        .role(Role::Navigation)
        .label("App navigation")
        .h(rel(1.0))
        .style_with(move |r, style| {
            let height = if compact(r) {
                7.0
            } else {
                r.get(app.layout.chrome_padding).bottom.max(36.0)
            };
            style.pt(height)
        })
        .child((
            icon_button(ActionGlyph::Sidebar.icon())
                .label("Threads")
                .build()
                .size(CONTROL_SM)
                .test_id("app-rail-threads")
                .on_press(move |w| {
                    if w.get(app.layout.section) != Section::Thread {
                        app.navigate(w, Section::Thread);
                    }
                    w.set(app.layout.sidebar_open, true);
                    if let Some(id) = w.get(app.layout.current) {
                        w.reveal_row(
                            "sidebar-threads",
                            super::list::projection::RowKey::Thread(id),
                        );
                    }
                }),
            show(
                move |r| room(r) >= 4.0 * RAIL_PITCH,
                move |_| automations(app),
            ),
            show(move |r| room(r) >= 5.0 * RAIL_PITCH, move |b| peers(b, app)),
            el().grow(1.0).min_h(0.0).a11y_hidden(),
            icon_button(ActionGlyph::Account.icon())
                .label("Account")
                .build()
                .size(CONTROL_SM)
                .test_id("app-rail-account")
                .on_press(|w| w.request_command("octoii.settings.accounts")),
            icon_button(ActionGlyph::Settings.icon())
                .label("Settings")
                .build()
                .size(CONTROL_SM)
                .test_id("sidebar-settings")
                .on_press(|w| w.request_command("octoii.settings")),
        ))
}

pub(super) fn footer(app: App) -> El {
    col().test_id("sidebar-footer").shrink(0.0).child(undo(app))
}

fn undo(app: App) -> View {
    show(
        move |r| r.with(app.activity.undo, Option::is_some),
        move |_| {
            row()
                .test_id("sidebar-undo")
                .role(Role::Status)
                .align(AlignItems::Center)
                .gap(SPACE_2)
                .px(SPACE_2)
                .rounded(RadiusToken::Md)
                .bg(ColorToken::SurfaceSelected)
                .child(
                    quiet_text(move |r: &mut ReadCx<'_>| {
                        r.with(app.activity.undo, |undo| {
                            undo.as_ref().map_or("", |undo| undo.label())
                        })
                    })
                    .grow(1.0),
                )
                .child(
                    button("Undo")
                        .sm()
                        .ghost()
                        .build()
                        .test_id("sidebar-undo-action")
                        .on_press(move |w| app.undo(w)),
                )
        },
    )
}

fn automations(app: App) -> El {
    let active = move |r: &mut ReadCx<'_>| {
        r.with(app.data.catalog, |catalog| {
            catalog
                .threads
                .values()
                .any(|thread| !thread.archived && thread.active_watch_count > 0)
        })
    };
    icon_button(icons::ALARM_CLOCK)
        .label("Automations")
        .build()
        .test_id("sidebar-automations")
        .size(CONTROL_SM)
        .position(Position::Relative)
        .a11y_value(move |r: &mut ReadCx<'_>| {
            Arc::<str>::from(if active(r) { "Active automations" } else { "" })
        })
        .on_press(move |w| app.navigate(w, Section::Automations))
        .child(show(active, |_| {
            dot(ColorToken::Accent)
                .test_id("sidebar-automation-active")
                .position(Position::Absolute)
                .top(3.0)
                .right(3.0)
        }))
}

fn peers(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("sidebar-peers")
        .popup(
            PopupOptions::default()
                .placement(Placement::RIGHT.align(Align::Start).fit(true))
                .width(290.0)
                .max_height(370.0)
                .surface_style(popover_style().p(SPACE_3)),
        )
        .trigger(
            icon_button(icons::SERVER)
                .label("Daemon and peers")
                .build()
                .size(CONTROL_SM),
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
        .gap(SPACE_2)
        .child(
            text("Daemon & peers")
                .role(Role::Heading)
                .text_size(13.0)
                .text_weight(600),
        )
        .child(
            quiet_text(move |r: &mut ReadCx<'_>| {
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
            |_| quiet_text("Network offline").test_id("sidebar-network-offline"),
        ))
        .child(show(
            move |r| r.with(app.data.daemon, Option::is_some),
            move |_| {
                quiet_text(move |r: &mut ReadCx<'_>| {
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
        .child(hairline_divider())
        .child(show(
            move |r| r.len(peers) == 0,
            |_| quiet_text("No other devices paired"),
        ))
        .child(each(peers, move |_, key, entry| peer_row(app, key, entry)))
        .child(show(
            move |r| r.with(app.status.last_sync, Option::is_some),
            move |_| {
                quiet_text(move |r: &mut ReadCx<'_>| {
                    r.get(app.status.last_sync).unwrap_or_default()
                })
            },
        ))
        .child(
            row()
                .gap(SPACE_2)
                .child(
                    button("Sync now")
                        .sm()
                        .ghost()
                        .build()
                        .test_id("sidebar-sync")
                        .on_press(move |w| app.sync(w)),
                )
                .child(
                    button("Pair a device")
                        .sm()
                        .secondary()
                        .build()
                        .test_id("sidebar-pair")
                        .expanded(pairing)
                        .on_press(move |w| w.update(pairing, |open| *open = !*open)),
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
        .gap(SPACE_2)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        r.try_with(entry, |(device, _)| device.name.clone())
                            .unwrap_or_default()
                    })
                    .text_size(12.0)
                    .text_overflow(TextOverflow::Ellipsis),
                )
                .child(quiet_text(move |r: &mut ReadCx<'_>| {
                    r.try_with(entry, |(_, path)| peer_status(*path))
                        .unwrap_or_default()
                })),
        )
        .child(
            icon_button(icons::USER_MINUS)
                .label("Revoke device")
                .build()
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
