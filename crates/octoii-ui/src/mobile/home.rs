//! Mobile Home and single-thread detail.

mod dock;
mod list;
mod wide_list;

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
    design::metrics::{MobileMetrics, SafeInsets},
    design::{
        primitives::{GlassSurface, glass_circle_button},
        symbols,
        theme::tokens,
    },
    mobile::thread::{ThreadViewOptions, session_pane_body},
    overview,
};

use super::{MobileRoute, MobileState};

const COMPACT_FILTER_ID: &str = "octoii-compact-filter";

#[ui]
pub(super) fn phone_stack(
    _build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: MobileState,
    resolved_scheme: ReadSignal<ColorScheme>,
    insets: ReadSignal<SafeInsets>,
    vibrant: ReadSignal<bool>,
) -> El {
    vstack().fill().min_width(0.0).min_height(0.0).child(keyed(
        move |read| read.get(shell.route),
        move |build, route| match *route {
            MobileRoute::Home => phone_home(
                build,
                host.clone(),
                overview_state,
                shell,
                resolved_scheme,
                insets,
                vibrant,
            ),
            MobileRoute::Session(id) => {
                session_detail(build, host.clone(), shell, id, vibrant, insets, false)
            }
        },
    ))
}

#[ui]
fn phone_home(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: MobileState,
    resolved_scheme: ReadSignal<ColorScheme>,
    insets: ReadSignal<SafeInsets>,
    vibrant: ReadSignal<bool>,
) -> El {
    let list_view = list::native_overview_list(
        build,
        host,
        overview_state,
        shell.controls,
        resolved_scheme,
        move |write, id| shell.open_session(write, id),
    );

    vstack()
        .test_id("compact-home")
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .background(tokens::GROUPED_CANVAS)
        .child(
            hstack()
                .shrink(0.0)
                .style_with(move |read, style| style.height(read.get(insets).top))
                .decorative(),
        )
        .child(show(
            move |read| read.get(shell.controls.show_filter_bar),
            move |build| dock::native_filter_bar(build, shell.controls, COMPACT_FILTER_ID),
        ))
        .child(
            vstack()
                .grow(1.0)
                .basis(0.0)
                .min_width(0.0)
                .min_height(0.0)
                .child(list_view),
        )
        .child(dock::compact_bottom_dock(
            build,
            shell.controls,
            vibrant,
            20.0,
            insets,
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
fn session_detail(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    shell: MobileState,
    id: SessionId,
    vibrant: ReadSignal<bool>,
    insets: ReadSignal<SafeInsets>,
    wide: bool,
) -> El {
    let handle = host.session(id);
    let session_state = watch_signal(build, handle.subscribe());
    let keep_handle = handle.clone();
    build.on_cleanup(move |_| drop(keep_handle));
    let more_menu_open = build.signal(false);
    let glass = GlassSurface::new(vibrant, 2);

    let header = hstack()
        .test_id(if wide {
            "wide-detail-header"
        } else {
            "compact-session-header"
        })
        .fill_width()
        .shrink(0.0)
        .style_with(move |read, style| {
            let safe = read.get(insets);
            if wide {
                style
                    .height(MobileMetrics::HEADER_HEIGHT)
                    .padding(Edges::horizontal(16.0))
            } else {
                style.padding(Edges::from([
                    Some(Length::Px(safe.top + 8.0)),
                    Some(Length::Px(safe.right + 16.0)),
                    Some(Length::Px(8.0)),
                    Some(Length::Px(safe.left + 16.0)),
                ]))
            }
        })
        .spacing(12.0)
        .align(Align::Center)
        .child((!wide).then(|| {
            glass_circle_button(
                symbols::chevron_left(),
                "Back to sessions",
                "back-to-sessions",
                if wide { 32.0 } else { 38.0 },
                15.0,
                glass,
                move |write| write.set(shell.route, MobileRoute::Home),
            )
        }))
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
            if wide { 32.0 } else { 38.0 },
            15.0,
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
        .test_id(if wide {
            "wide-mobile-detail"
        } else {
            "compact-session-detail"
        })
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
                insets,
                wide,
                vibrant,
            },
        ))
}

#[ui]
pub(super) fn wide_home(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    state: ReadSignal<OverviewState>,
    shell: MobileState,
    vibrant: ReadSignal<bool>,
    insets: ReadSignal<SafeInsets>,
) -> El {
    let selection = build.memo(move |read| match read.get(shell.wide_route) {
        MobileRoute::Home => None,
        MobileRoute::Session(id) => Some(id),
    });
    let filter = build.signal(false);
    let glass = GlassSurface::new(vibrant, 2);
    let header = hstack()
        .test_id("wide-sidebar-header")
        .height(MobileMetrics::HEADER_HEIGHT)
        .shrink(0.0)
        .fill_width()
        .align(Align::Center)
        .padding(Edges::horizontal(10.0))
        .spacing(6.0)
        .child(
            text("Sessions")
                .semantic_role(SemanticRole::Heading)
                .grow(1.0),
        )
        .child(glass_circle_button(
            symbols::filter_lines(),
            "Grouping and filters",
            "overview-group-toggle",
            32.0,
            15.0,
            glass,
            move |write| {
                let open = !write.get(filter);
                write.set(filter, open);
            },
        ))
        .child(glass_circle_button(
            symbols::eye(),
            "Focused sessions",
            "wide-focus-toggle",
            32.0,
            15.0,
            glass,
            move |write| {
                let focused = !write.get(shell.controls.focused_only);
                write.set(shell.controls.focused_only, focused);
            },
        ))
        .child(glass_circle_button(
            symbols::gear(),
            "Settings",
            "wide-settings-button",
            32.0,
            15.0,
            glass,
            move |write| write.set(shell.settings_open, true),
        ))
        .child(
            popup_menu(
                filter,
                move |read| overview::filter_menu(read, shell.controls),
                Point::new(14.0, 42.0),
            )
            .build(build),
        );
    let list = wide_list::ios_regular_sidebar_list(
        build,
        state,
        shell.controls,
        selection,
        move |write, id| write.set(shell.wide_route, MobileRoute::Session(id)),
    );
    let sidebar = vstack()
        .test_id("wide-mobile-sidebar")
        .width(252.0)
        .shrink(0.0)
        .min_height(0.0)
        .fill_height()
        .child(header)
        .child(list);
    let detail = keyed(
        move |read| read.get(shell.wide_route),
        move |build, route| match *route {
            MobileRoute::Session(id) => {
                session_detail(build, host.clone(), shell, id, vibrant, insets, true)
            }
            MobileRoute::Home => vstack()
                .fill()
                .align(Align::Center)
                .distribute(Distribute::Center)
                .child("Select a session"),
        },
    );
    hstack()
        .test_id("wide-mobile-shell")
        .background(tokens::GROUPED_CANVAS)
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .style_with(move |read, style| {
            let safe = read.get(insets);
            let stage_v = MobileMetrics::stage_vertical(safe);
            style.padding(Edges::from([
                Some(Length::Px(stage_v)),
                Some(Length::Px(safe.right.max(stage_v))),
                Some(Length::Px(stage_v)),
                Some(Length::Px(safe.left)),
            ]))
        })
        .child(sidebar)
        .child(
            vstack()
                .test_id("wide-mobile-stage")
                .grow(1.0)
                .basis(0.0)
                .fill_height()
                .min_width(0.0)
                .min_height(0.0)
                .corner_radius(crate::design::metrics::Radius::PANE)
                .overflow_x(Overflow::Hidden)
                .overflow_y(Overflow::Hidden)
                .background(ColorToken::Canvas)
                .child(detail),
        )
}
