//! Single-column Compact shell (iPhone 18, iPhone Duo Folded & Unfolded Portrait, narrow windows):
//! Native `InsetGrouped` Home + bottom 3-piece Liquid Glass dock -> Session push.

use std::sync::Arc;

use octara::prelude::*;
use octara_native::popup_menu;
use octoii_core::SessionId;
use octoii_host::app::{
    AppHost,
    overview::{GroupBy, OverviewState},
};

use crate::{
    bridge::watch_signal,
    commands,
    design::{
        primitives::{GlassSurface, glass_circle_button},
        symbols,
        theme::tokens,
    },
    features::thread::{ThreadViewOptions, session_pane_body},
    overview,
};

use super::{CompactRoute, ShellState};

const COMPACT_FILTER_ID: &str = "octoii-compact-filter";

#[ui]
pub(super) fn compact_shell(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
    resolved_scheme: ReadSignal<ColorScheme>,
    vibrant: ReadSignal<bool>,
) -> El {
    let selected = build.memo(move |read| match read.get(shell.compact_route) {
        CompactRoute::Home => None,
        CompactRoute::Session(id) => Some(id),
    });

    vstack().fill().min_width(0.0).min_height(0.0).child(keyed(
        move |read| read.get(shell.compact_route),
        move |build, route| match *route {
            CompactRoute::Home => compact_home(
                build,
                host.clone(),
                overview_state,
                shell,
                selected,
                resolved_scheme,
                vibrant,
            ),
            CompactRoute::Session(id) => {
                compact_session_detail(build, host.clone(), shell, id, vibrant)
            }
        },
    ))
}

#[ui]
fn compact_home(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
    selected: ReadSignal<Option<SessionId>>,
    resolved_scheme: ReadSignal<ColorScheme>,
    vibrant: ReadSignal<bool>,
) -> El {
    let list_view = overview::session_list(
        build,
        host,
        overview_state,
        shell.controls,
        selected,
        resolved_scheme,
        true,
        move |write, id| shell.open_session(write, true, id),
        move |write, id, _| shell.open_session(write, true, id),
    );

    let chrome = build.window_chrome();
    // On macOS narrow compact windows, reserve a clean drag band for the inline traffic lights;
    // on iOS (`traffic_light_rect == None`), zero top chrome so content starts cleanly under safe area.
    let mac_drag_band = hstack()
        .window_drag_region(true)
        .fill_width()
        .shrink(0.0)
        .style_with(move |read, style| {
            if read.get(chrome).traffic_light_rect.is_some() {
                style.height(38.0)
            } else {
                style.height(0.0)
            }
        })
        .decorative();

    vstack()
        .test_id("compact-home")
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .style_with(move |read, style| {
            if read.get(vibrant) && read.get(chrome).traffic_light_rect.is_some() {
                style
                    .background(Color::TRANSPARENT)
                    .surface_material(SurfaceMaterial::Sidebar)
            } else {
                style.background(tokens::GROUPED_CANVAS)
            }
        })
        .child(mac_drag_band)
        .child(show(
            move |read| read.get(shell.controls.show_filter_bar),
            move |build| overview::native_filter_bar(build, shell.controls, COMPACT_FILTER_ID),
        ))
        .child(
            vstack()
                .grow(1.0)
                .basis(0.0)
                .min_width(0.0)
                .min_height(0.0)
                .child(list_view),
        )
        .child(overview::compact_bottom_dock(
            build,
            shell.controls,
            vibrant,
            20.0,
            14.0,
            move |write| write.set(shell.settings_open, true),
            move |write| {
                let next = match write.get(shell.controls.group_by) {
                    GroupBy::Host => GroupBy::Workspace,
                    GroupBy::Workspace => GroupBy::Host,
                };
                write.set(shell.controls.group_by, next);
            },
        ))
}

#[ui]
fn compact_session_detail(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    shell: ShellState,
    id: SessionId,
    vibrant: ReadSignal<bool>,
) -> El {
    let handle = host.session(id);
    let session_state = watch_signal(build, handle.subscribe());
    let keep_handle = handle.clone();
    build.on_cleanup(move |_| drop(keep_handle));
    let more_menu_open = build.signal(false);
    let glass = GlassSurface::new(vibrant, 2);

    let header = hstack()
        .test_id("compact-session-header")
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(10.0)),
            Some(Length::Px(16.0)),
            Some(Length::Px(10.0)),
            Some(Length::Px(16.0)),
        ]))
        .spacing(12.0)
        .align(Align::Center)
        .child(glass_circle_button(
            symbols::chevron_left(),
            "Back to sessions",
            "back-to-sessions",
            38.0,
            16.0,
            glass,
            move |write| write.set(shell.compact_route, CompactRoute::Home),
        ))
        .child(
            vstack()
                .grow(1.0)
                .min_width(0.0)
                .align(Align::Center)
                .spacing(1.0)
                .child(
                    text(move |read: &mut ReadCx<'_>| {
                        read.get(session_state)
                            .session
                            .map_or_else(|| "Session".into(), |s| s.title)
                    })
                    .test_id("session-title")
                    .semantic_role(SemanticRole::Heading)
                    .font(Font::Subheadline)
                    .font_weight(600)
                    .foreground(ColorToken::Label)
                    .line_limit(1)
                    .text_overflow(TextOverflow::Ellipsis),
                )
                .child(
                    text(move |read: &mut ReadCx<'_>| {
                        format!("{} Procs", read.get(session_state).procs.len())
                    })
                    .font(Font::Caption)
                    .font_size(11.5)
                    .foreground(ColorToken::LabelSecondary)
                    .line_limit(1),
                ),
        )
        .child(glass_circle_button(
            symbols::ellipsis(),
            "Session actions",
            "compact-session-more",
            38.0,
            16.0,
            glass,
            move |write| {
                let open = !write.get(more_menu_open);
                write.set(more_menu_open, open);
            },
        ))
        .child(
            popup_menu(
                more_menu_open,
                |_| Menu {
                    name: "Session".into(),
                    items: vec![MenuItem::Action {
                        id: commands::SETTINGS.into(),
                        label: "Settings…".into(),
                        enabled: true,
                        checked: None,
                        shortcut: None,
                        icon: Some(symbols::gear()),
                        role: Default::default(),
                        subtitle: None,
                    }],
                },
                Point::new(340.0, 56.0),
            )
            .test_id("compact-session-menu")
            .build(build),
        );

    vstack()
        .test_id("compact-session-detail")
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .background(ColorToken::Canvas)
        .child(header)
        .child(session_pane_body(
            build,
            host,
            handle,
            session_state,
            ThreadViewOptions {
                session_id: id,
                preferred_proc: None,
                compact: true,
                vibrant,
            },
        ))
}
