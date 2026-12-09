//! Rex-style floating Command & Session Palette (`⌘K`).

use std::sync::Arc;

use octara::prelude::*;
use octara_native::search_field;
use octoii_core::SessionId;
use octoii_host::app::{
    AppHost,
    overview::{GroupBy, OverviewQuery, OverviewState, project_overview},
};

use crate::{
    design::symbols,
    desktop::{QUICK_SWITCH_ID, ShellState},
};

#[derive(Clone, PartialEq)]
enum PaletteAction {
    OpenSession(SessionId),
    Command(&'static str),
}

#[derive(Clone, PartialEq)]
struct PaletteRow {
    title: String,
    trailing: String,
    action: PaletteAction,
    highlighted: bool,
}

#[ui]
pub(crate) fn quick_switcher_overlay(
    build: &mut BuildCx<'_>,
    _host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
) -> El {
    let query_binding = build.binding(
        move |read| read.get(shell.quick_switch_query),
        move |write, next| write.set(shell.quick_switch_query, next),
    );

    let items = build.derive_list(move |read| {
        let raw_query = read.get(shell.quick_switch_query);
        let needle = raw_query.trim().to_lowercase();
        let query = OverviewQuery {
            group_by: GroupBy::Workspace,
            focused_only: false,
            filter_text: raw_query,
            host_filter: None,
            status_filter: None,
        };
        let mut out = Vec::new();
        read.with(overview_state, |state| {
            for group in project_overview(state, &query) {
                for row in group.sessions {
                    out.push((
                        format!("quick/{}", row.session.id),
                        PaletteRow {
                            title: row.session.title,
                            trailing: format!("{} · {}", row.primary_host_label, group.label),
                            action: PaletteAction::OpenSession(row.session.id),
                            highlighted: out.is_empty(),
                        },
                    ));
                }
            }
        });
        for &(title, shortcut, cmd) in PALETTE_COMMANDS {
            if needle.is_empty() || title.to_lowercase().contains(&needle) {
                out.push((
                    format!("cmd/{cmd}"),
                    PaletteRow {
                        title: title.into(),
                        trailing: shortcut.into(),
                        action: PaletteAction::Command(cmd),
                        highlighted: out.is_empty(),
                    },
                ));
            }
        }
        out
    });

    vstack()
        .test_id("quick-switcher-overlay")
        .fill()
        .background(Color::from_rgba8(0, 0, 0, 72))
        .align(Align::Center)
        .distribute(Distribute::Start)
        .padding(Edges::from([
            Some(Length::Px(76.0)),
            Some(Length::Px(20.0)),
            Some(Length::Px(20.0)),
            Some(Length::Px(20.0)),
        ]))
        .on_tap(move |w| w.set(shell.quick_switch_open, false))
        .child(
            vstack()
                .width(460.0)
                .max_width(460.0)
                .corner_radius(14.0)
                .material(Material::GlassThick)
                .shadow(Elevation::Modal)
                .padding(Edges::all(10.0))
                .spacing(8.0)
                .on_tap(|_| {})
                .child(
                    search_field(query_binding)
                        .test_id(QUICK_SWITCH_ID)
                        .placeholder("Search sessions and commands…")
                        .label("Search sessions and commands")
                        .build(build)
                        .fill_width(),
                )
                .child(
                    scroll_view(Axis::Vertical).height(276.0).clipped().child(
                        vstack()
                            .spacing(2.0)
                            .child(each(items, move |build, key, row| {
                                palette_row(build, key.as_str(), row, shell)
                            })),
                    ),
                )
                .child(
                    hstack()
                        .fill_width()
                        .shrink(0.0)
                        .padding(Edges::from([
                            Some(Length::Px(4.0)),
                            Some(Length::Px(6.0)),
                            Some(Length::Px(2.0)),
                            Some(Length::Px(6.0)),
                        ]))
                        .distribute(Distribute::Between)
                        .align(Align::Center)
                        .child(
                            text("Sessions & Workspace Commands")
                                .font(Font::Caption)
                                .font_size(11.0)
                                .foreground(ColorToken::LabelTertiary),
                        )
                        .child(
                            text("⏎ Open · Esc Close")
                                .font(Font::Caption)
                                .font_size(11.0)
                                .foreground(ColorToken::LabelTertiary),
                        ),
                ),
        )
}

fn palette_row(
    build: &mut BuildCx<'_>,
    key: &str,
    row: RowSignal<PaletteRow>,
    shell: ShellState,
) -> El {
    let initial = build.read(|r| r.try_get(row));
    let action = initial
        .as_ref()
        .map(|r| r.action.clone())
        .unwrap_or(PaletteAction::Command(""));
    let is_session = matches!(action, PaletteAction::OpenSession(_));
    let highlighted = move |r: &mut ReadCx<'_>| r.try_get(row).is_some_and(|r| r.highlighted);
    let title = move |r: &mut ReadCx<'_>| r.try_get(row).map_or_else(String::new, |r| r.title);
    let trailing =
        move |r: &mut ReadCx<'_>| r.try_get(row).map_or_else(String::new, |r| r.trailing);
    hstack()
        .test_id(key)
        .semantic_role(SemanticRole::Button)
        .label(title)
        .fill_width()
        .height(32.0)
        .padding(Edges::horizontal(10.0))
        .corner_radius(7.0)
        .spacing(8.0)
        .align(Align::Center)
        .cursor(CursorStyle::PointingHand)
        .style_with(move |r, style| {
            if highlighted(r) {
                style.background(ColorToken::FillSelected)
            } else {
                style.background(Color::TRANSPARENT)
            }
        })
        .for_state(octara::State::HOVER, |p| {
            p.background(ColorToken::FillHover)
        })
        .on_tap(move |w| match &action {
            PaletteAction::OpenSession(id) => {
                shell.open_session(w, *id);
            }
            PaletteAction::Command(cmd) => {
                w.set(shell.quick_switch_open, false);
                if !cmd.is_empty() {
                    w.request_command(cmd);
                }
            }
        })
        .child(
            icon(if is_session {
                symbols::agent()
            } else {
                symbols::command()
            })
            .size(13.0)
            .style_with(move |r, s| {
                if highlighted(r) {
                    s.foreground(ColorToken::Label)
                } else {
                    s.foreground(ColorToken::LabelSecondary)
                }
            })
            .decorative(),
        )
        .child(
            text(title)
                .font(Font::Caption)
                .font_size(13.0)
                .font_weight(500)
                .foreground(ColorToken::Label)
                .line_limit(1)
                .text_overflow(TextOverflow::Ellipsis)
                .grow(1.0)
                .min_width(0.0),
        )
        .child(
            text(trailing)
                .font(Font::Caption)
                .font_size(11.0)
                .style_with(move |r, s| {
                    if highlighted(r) {
                        s.foreground(ColorToken::Label)
                    } else {
                        s.foreground(ColorToken::LabelTertiary)
                    }
                }),
        )
}

/// Palette command entries (`label`, `shortcut_hint`, `command_id`).
pub const PALETTE_COMMANDS: &[(&str, &str, &str)] = &[
    ("Split Pane Right", "⌘D", crate::commands::SPLIT_HORIZONTAL),
    ("Split Pane Down", "⌘⇧D", crate::commands::SPLIT_VERTICAL),
    ("Toggle Pane Zoom", "⌘⇧⏎", crate::commands::TOGGLE_ZOOM),
    ("New Tab", "⌘T", crate::commands::NEW_TAB),
    ("Toggle Sidebar", "⌘\\", crate::commands::TOGGLE_SIDEBAR),
    ("Settings…", "⌘,", crate::commands::SETTINGS),
];
