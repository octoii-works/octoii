//! Rex-calibrated Command Palette (`⌘K`) and native `octara_native::sheet` Settings.

use std::sync::Arc;

use octara::prelude::*;
use octara_native::{search_field, segmented};
use octara_ui::{ModalAction, OverlayExt};
use octoii_core::SessionId;
use octoii_host::app::{
    AppHost,
    overview::{GroupBy, OverviewQuery, OverviewState, project_overview},
};

use crate::{
    shell::{QUICK_SWITCH_ID, ShellState},
    symbols,
    theme::{ThemeMode, tokens},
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

/// Rex-style floating command & session palette (`⌘K`).
#[ui]
pub(crate) fn quick_switcher_overlay(
    build: &mut BuildCx<'_>,
    _host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
    is_compact: ReadSignal<bool>,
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
        const COMMANDS: &[(&str, &str, &str)] = &[
            ("Split Pane Right", "⌘D", "octoii.split-horizontal"),
            ("Split Pane Down", "⌘⇧D", "octoii.split-vertical"),
            ("Toggle Pane Zoom", "⌘⇧⏎", "octoii.toggle-zoom"),
            ("New Tab", "⌘T", "octoii.new-tab"),
            ("Toggle Sidebar", "⌘\\", "octoii.toggle-sidebar"),
            ("Settings…", "⌘,", "octoii.settings"),
        ];
        for &(title, shortcut, cmd) in COMMANDS {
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
        .background(Color::from_rgba8(0, 0, 0, 118))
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
                .clipped()
                .background(ColorToken::Elevated)
                .border(1.0)
                .border_color(tokens::PANE_BORDER_FOCUSED)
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
                                let initial = build.read(|r| r.try_get(row));
                                let action = initial
                                    .as_ref()
                                    .map(|r| r.action.clone())
                                    .unwrap_or(PaletteAction::Command(""));
                                let is_session = matches!(action, PaletteAction::OpenSession(_));
                                let highlighted = move |r: &mut ReadCx<'_>| {
                                    r.try_get(row).is_some_and(|r| r.highlighted)
                                };
                                let title = move |r: &mut ReadCx<'_>| {
                                    r.try_get(row).map_or_else(String::new, |r| r.title)
                                };
                                let trailing = move |r: &mut ReadCx<'_>| {
                                    r.try_get(row).map_or_else(String::new, |r| r.trailing)
                                };
                                hstack()
                                    .test_id(key.as_str())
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
                                            style.background(ColorToken::Accent)
                                        } else {
                                            style.background(Color::TRANSPARENT)
                                        }
                                    })
                                    .for_state(octara::State::HOVER, |p| {
                                        p.background(ColorToken::FillHover)
                                    })
                                    .on_tap(move |w| match &action {
                                        PaletteAction::OpenSession(id) => {
                                            let compact = w.get(is_compact);
                                            shell.open_session(w, compact, *id);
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
                                                s.foreground(ColorToken::OnAccent)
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
                                            .style_with(move |r, s| {
                                                if highlighted(r) {
                                                    s.foreground(ColorToken::OnAccent)
                                                } else {
                                                    s.foreground(ColorToken::Label)
                                                }
                                            })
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
                                                    s.foreground(ColorToken::OnAccent)
                                                } else {
                                                    s.foreground(ColorToken::LabelTertiary)
                                                }
                                            }),
                                    )
                            })),
                    ),
                )
                .child(
                    hstack()
                        .fill_width()
                        .height(1.0)
                        .shrink(0.0)
                        .background(ColorToken::Separator)
                        .decorative(),
                )
                .child(
                    hstack()
                        .fill_width()
                        .shrink(0.0)
                        .padding(Edges::horizontal(6.0))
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

/// Native Settings sheet (`OverlayExt::sheet`) with Rex grouped card styling and native `Segmented`.
#[ui]
pub(crate) fn settings_sheet(
    _build: &mut BuildCx<'_>,
    _host: Arc<AppHost>,
    shell: ShellState,
) -> El {
    vstack()
        .position(Position::Absolute)
        .size(0.0)
        .sheet(shell.settings_open.into(), move |sheet| {
            sheet
                .test_id("settings-overlay")
                .title("Settings")
                .primary_action_config(
                    ModalAction::new("Done", move |w| w.set(shell.settings_open, false))
                        .test_id("settings-close"),
                )
                .content(move |build| {
                    let mode_binding = build.binding(
                        move |read| {
                            Some(match read.get(shell.theme_mode) {
                                ThemeMode::Auto => 0,
                                ThemeMode::Light => 1,
                                ThemeMode::Dark => 2,
                            })
                        },
                        move |write, idx| {
                            let next = match idx {
                                Some(1) => ThemeMode::Light,
                                Some(2) => ThemeMode::Dark,
                                _ => ThemeMode::Auto,
                            };
                            write.set(shell.theme_mode, next);
                        },
                    );
                    vstack()
                        .fill_width()
                        .spacing(16.0)
                        // Rex grouped card: Appearance
                        .child(
                            vstack()
                                .fill_width()
                                .spacing(6.0)
                                .child(
                                    text("Appearance")
                                        .font(Font::Caption)
                                        .font_weight(600)
                                        .foreground(ColorToken::LabelSecondary),
                                )
                                .child(
                                    hstack()
                                        .fill_width()
                                        .padding(Edges::all(14.0))
                                        .corner_radius(12.0)
                                        .background(tokens::CARD)
                                        .border(0.5)
                                        .border_color(tokens::PANE_BORDER)
                                        .align(Align::Center)
                                        .spacing(12.0)
                                        .child(
                                            vstack()
                                                .spacing(2.0)
                                                .grow(1.0)
                                                .child(
                                                    text("Theme · Quiet Instrument v1")
                                                        .font(Font::Subheadline)
                                                        .font_weight(500)
                                                        .foreground(ColorToken::Label),
                                                )
                                                .child(
                                                    text("Switch between Ice Merino and Abyssal Ink")
                                                        .font(Font::Caption)
                                                        .foreground(ColorToken::LabelSecondary),
                                                ),
                                        )
                                        .child(
                                            segmented(mode_binding, ["Auto", "Light", "Dark"])
                                                .test_id("settings-theme-segmented")
                                                .label("Theme")
                                                .build(build),
                                        ),
                                ),
                        )
                        .child(
                            text("Remote Hosts, Synced Home (MEMORY.md budget), and Security arrive in Stage H4-4.")
                                .font(Font::Caption)
                                .foreground(ColorToken::LabelTertiary),
                        )
                })
        })
}
