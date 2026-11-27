use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, headless::PopoverState, icon_button, popover};
use octoii_runtime::reactive::PeerPath;

use crate::{
    App, Section,
    design::{
        controls::{nav_row, quiet_text},
        surface::popover_frame,
        tokens::{SPACE_2, SPACE_3},
    },
};

pub(super) fn footer(b: &mut BuildCx<'_>, app: App) -> El {
    row()
        .test_id("sidebar-footer")
        .align(AlignItems::Center)
        .shrink(0.0)
        .gap(4.0)
        .pt(7.0)
        .pb(8.0)
        .child(
            icon_button(icons::SETTINGS, "Settings")
                .test_id("sidebar-settings")
                .on_press(move |w| app.navigate(w, Section::Settings)),
        )
        .child(peers(b, app))
        .child(spacer().grow(1.0))
        .child(quick_navigation(b, app))
}

fn quick_navigation(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    popover(
        b,
        "sidebar-tools",
        open.into(),
        PopupOptions::default().placement(Placement::ABOVE.align(Align::End).fit(true)),
        icon_button(icons::ELLIPSIS, "More sidebar tools")
            .size(24.0)
            .text_color(ColorToken::TextMuted),
        move |_| {
            col().min_w(150.0).children(
                [
                    (
                        icons::ALARM_CLOCK,
                        "Automations",
                        "sidebar-automations",
                        Section::Automations,
                    ),
                    (
                        icons::PLUG,
                        "Skills & MCP",
                        "sidebar-integrations",
                        Section::Integrations,
                    ),
                ]
                .map(|(glyph, title, id, section)| {
                    action(app, glyph, title)
                        .test_id(id)
                        .text_weight(400)
                        .on_press(move |w| {
                            w.set(open, false);
                            app.navigate(w, section);
                        })
                }),
            )
        },
    )
}

fn action(app: App, glyph: icons::LucideIcon, label: &'static str) -> El {
    nav_row(
        app,
        row()
            .gap(8.0)
            .child(
                icon(glyph.into())
                    .size(15.0)
                    .shrink(0.0)
                    .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                    .a11y_hidden(),
            )
            .child(text(label).grow(1.0)),
    )
    .label(label)
}

fn peers(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    let state = PopoverState::controlled(open.into())
        .focus_trap(FocusTrapFeatures::INITIAL_FOCUS | FocusTrapFeatures::RESTORE_FOCUS);
    let trigger = state.button(
        nav_row(
            app,
            row()
                .min_w(0.0)
                .gap(6.0)
                .child(el().size(6.0).shrink(0.0).rounded(3.0).a11y_hidden().bg(
                    move |r: &mut ReadCx<'_>| {
                        let token = if r.with(app.data.daemon, Option::is_some) {
                            ColorToken::Success
                        } else {
                            ColorToken::TextMuted
                        };
                        app.color(r, token)
                    },
                ))
                .child(
                    quiet_text(app, move |r: &mut ReadCx<'_>| {
                        let daemon = if r.with(app.data.daemon, Option::is_some) {
                            "Daemon"
                        } else {
                            "Runtime"
                        };
                        let peers = r.with(app.data.catalog, |catalog| catalog.peer_paths.len());
                        let noun = if peers == 1 { "peer" } else { "peers" };
                        format!("{daemon} · {peers} {noun}")
                    })
                    .text_overflow(TextOverflow::Ellipsis),
                ),
        )
        .min_w(0.0)
        .grow(1.0)
        .test_id("sidebar-peers")
        .label("Daemon and peers"),
    );
    state.overlay(
        trigger,
        Placement::ABOVE.align(Align::Start).fit(true),
        move |b| state.panel(peer_panel(b, app)),
    )
}

fn peer_panel(b: &mut BuildCx<'_>, app: App) -> El {
    let peers = b.derive_list(move |r| {
        let local = app.local_device(r);
        r.with(app.data.catalog, |catalog| {
            let mut entries = catalog
                .devices
                .iter()
                .filter(|(_, device)| device.id != local)
                .map(|(key, device)| {
                    (
                        key.clone(),
                        (device.name.clone(), catalog.peer_paths.get(key).copied()),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>();
            for (key, path) in &catalog.peer_paths {
                entries.entry(key.clone()).or_insert_with(|| {
                    (
                        format!("Peer {}", key.chars().take(8).collect::<String>()),
                        Some(*path),
                    )
                });
            }
            entries.into_iter().collect()
        })
    });
    popover_frame(app)
        .test_id("sidebar-peers-popover")
        .w(260.0)
        .max_h(300.0)
        .overflow_y(Overflow::Scroll)
        .gap(SPACE_2)
        .p(SPACE_3)
        .child(
            text("Daemon & peers")
                .role(Role::Heading)
                .text_size(13.0)
                .text_weight(600),
        )
        .child(
            quiet_text(app, move |r: &mut ReadCx<'_>| {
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
            move |r| r.len(peers) == 0,
            move |_| quiet_text(app, "No other devices enrolled"),
        ))
        .child(each(peers, move |_, key, entry| {
            let name = entry.clone();
            row()
                .test_id(format!("sidebar-peer-{key}"))
                .gap(8.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        name.with(r, |peer| peer.map(|p| p.0.clone()).unwrap_or_default())
                    })
                    .text_size(12.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_overflow(TextOverflow::Ellipsis),
                )
                .child(quiet_text(app, move |r: &mut ReadCx<'_>| {
                    entry.with(r, |peer| {
                        peer.and_then(|peer| peer.1.as_ref())
                            .map_or_else(|| "No active path".into(), path_label)
                    })
                }))
        }))
        .child(show(
            move |r| r.with(app.status.last_sync, Option::is_some),
            move |_| {
                quiet_text(app, move |r: &mut ReadCx<'_>| {
                    r.get(app.status.last_sync).unwrap_or_default()
                })
            },
        ))
        .child(
            action(app, icons::REFRESH_CW, "Sync now")
                .test_id("sidebar-sync")
                .on_press(move |w| app.sync(w)),
        )
}

fn path_label(path: &PeerPath) -> String {
    let via = format!("{:?}", path.via);
    let via = if via == "Ice" { "ICE" } else { via.as_str() };
    format!("{via} {} ms", path.rtt_ms)
}
