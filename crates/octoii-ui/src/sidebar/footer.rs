use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, button, icon_button, popover};
use octoii_client::reactive::{PeerPath, PeerRoute};
use octoii_core::catalog::DeviceProfile;
use octoii_ui_settings::settings::{device_enrollment, revoke_device};

use crate::{
    App,
    design::{
        controls::quiet_text,
        surface::hairline_divider,
        tokens::{CONTROL_SM, SPACE_1, SPACE_2},
        workbench::{ActionGlyph, telemetry},
    },
};

pub(super) fn footer(b: &mut BuildCx<'_>, app: App) -> El {
    col()
        .test_id("sidebar-footer")
        .shrink(0.0)
        .pt(SPACE_1)
        .child(undo(app))
        .child(
            row()
                .test_id("sidebar-footer-controls")
                .shrink(0.0)
                .align(AlignItems::Center)
                .gap(SPACE_1)
                .px(SPACE_2)
                .h(32.0)
                .child(
                    icon_button(ActionGlyph::Settings.icon())
                        .label("Settings")
                        .build()
                        .size(CONTROL_SM)
                        .test_id("sidebar-settings")
                        .on_press(|w| w.request_command("octoii.settings")),
                )
                .child(peers(b, app))
                .child(el().grow(1.0).a11y_hidden())
                .child(
                    button("")
                        .sm()
                        .ghost()
                        .build()
                        .label("Command palette")
                        .tooltip("Command palette")
                        .test_id("sidebar-commands")
                        .on_press(|w| w.request_command("octoii.commands"))
                        .child(
                            row()
                                .align(AlignItems::Center)
                                .gap(1.5)
                                .a11y_hidden()
                                .text_color(ColorToken::TextMuted)
                                .child(icon(icons::COMMAND.into()).size(11.0))
                                .child(telemetry("K").text_size(11.0)),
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
                .gap(SPACE_2)
                .px(SPACE_2)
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
        .trigger(
            button("")
                .sm()
                .ghost()
                .build()
                .label("Daemon and peers")
                .a11y_value(move |r: &mut ReadCx<'_>| r.get(state).0)
                .size(CONTROL_SM)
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
