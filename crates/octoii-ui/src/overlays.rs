//! Keyboard-first overlays (`⌘K` 0ms quick switcher and Settings sheet).

use std::sync::Arc;

use octara::prelude::*;
use octara_ui::{icon_button, search_field};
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
struct QuickRow {
    id: SessionId,
    title: String,
    subtitle: String,
}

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
    let matches = build.derive_list(move |read| {
        let query = OverviewQuery {
            group_by: GroupBy::Workspace,
            focused_only: false,
            filter_text: read.get(shell.quick_switch_query),
            host_filter: None,
            status_filter: None,
        };
        read.with(overview_state, |state| {
            let mut out = Vec::new();
            for group in project_overview(state, &query) {
                for row in group.sessions {
                    out.push((
                        format!("quick/{}", row.session.id),
                        QuickRow {
                            id: row.session.id,
                            title: row.session.title,
                            subtitle: format!("{} · {}", row.primary_host_label, group.label),
                        },
                    ));
                }
            }
            out
        })
    });

    zstack()
        .test_id("quick-switcher-overlay")
        .fill()
        .background(Color::from_rgba8(11, 17, 23, 110))
        .align(Align::Center)
        .distribute(Distribute::Start)
        .padding(Edges::from([
            Some(Length::Px(80.0)),
            Some(Length::Px(20.0)),
            Some(Length::Px(20.0)),
            Some(Length::Px(20.0)),
        ]))
        .on_tap(move |w| w.set(shell.quick_switch_open, false))
        .child(
            vstack()
                .width(520.0)
                .max_width(520.0)
                .max_height(420.0)
                .corner_radius(16.0)
                .background(tokens::GLASS)
                .border(0.5)
                .border_color(tokens::GLASS_RIM)
                .padding(Edges::all(12.0))
                .spacing(8.0)
                .child(
                    search_field(query_binding)
                        .input_id(QUICK_SWITCH_ID)
                        .placeholder("Jump to session, workspace, or host…")
                        .build(build)
                        .fill_width(),
                )
                .child(
                    scroll_view(Axis::Vertical).grow(1.0).min_height(0.0).child(
                        vstack()
                            .spacing(2.0)
                            .child(each(matches, move |build, key, row| {
                                let initial = build.read(|r| r.try_get(row));
                                let id = initial.as_ref().map_or(SessionId([0; 16]), |r| r.id);
                                let title = move |r: &mut ReadCx<'_>| {
                                    r.try_get(row).map_or_else(String::new, |r| r.title)
                                };
                                let subtitle = move |r: &mut ReadCx<'_>| {
                                    r.try_get(row).map_or_else(String::new, |r| r.subtitle)
                                };
                                hstack()
                                    .test_id(key.as_str())
                                    .semantic_role(SemanticRole::Button)
                                    .label(title)
                                    .fill_width()
                                    .padding(Edges::from([
                                        Some(Length::Px(8.0)),
                                        Some(Length::Px(10.0)),
                                        Some(Length::Px(8.0)),
                                        Some(Length::Px(10.0)),
                                    ]))
                                    .corner_radius(8.0)
                                    .spacing(8.0)
                                    .cursor(CursorStyle::PointingHand)
                                    .for_state(octara::State::HOVER, |p| {
                                        p.background(ColorToken::FillHover)
                                    })
                                    .on_tap(move |w| {
                                        let compact = w.get(is_compact);
                                        shell.open_session(w, compact, id);
                                    })
                                    .child(
                                        text(title)
                                            .font(Font::Subheadline)
                                            .font_weight(500)
                                            .foreground(ColorToken::Label)
                                            .grow(1.0)
                                            .min_width(0.0),
                                    )
                                    .child(
                                        text(subtitle)
                                            .font(Font::Caption)
                                            .foreground(ColorToken::LabelSecondary),
                                    )
                            })),
                    ),
                ),
        )
}

#[ui]
pub(crate) fn settings_overlay(
    _build: &mut BuildCx<'_>,
    _host: Arc<AppHost>,
    shell: ShellState,
) -> El {
    let current_mode =
        move |mode: ThemeMode| move |read: &mut ReadCx<'_>| read.get(shell.theme_mode) == mode;
    zstack()
        .test_id("settings-overlay")
        .fill()
        .background(Color::from_rgba8(11, 17, 23, 110))
        .align(Align::Center)
        .distribute(Distribute::Center)
        .padding(Edges::all(20.0))
        .child(
            vstack()
                .width(420.0)
                .max_width(420.0)
                .corner_radius(16.0)
                .background(tokens::CARD)
                .border(0.5)
                .border_color(ColorToken::Border)
                .padding(Edges::all(18.0))
                .spacing(14.0)
                .child(
                    hstack()
                        .align(Align::Center)
                        .child(
                            text("Settings")
                                .font(Font::Title3)
                                .font_weight(600)
                                .foreground(ColorToken::Label)
                                .grow(1.0),
                        )
                        .child(
                            icon_button(symbols::close())
                                .label("Close settings")
                                .test_id("settings-close")
                                .on_tap(move |w| w.set(shell.settings_open, false)),
                        ),
                )
                .child(
                    vstack()
                        .spacing(8.0)
                        .child(
                            text("Appearance · Quiet Instrument v1")
                                .font(Font::Caption)
                                .font_weight(600)
                                .foreground(ColorToken::LabelSecondary),
                        )
                        .child(
                            hstack()
                                .spacing(6.0)
                                .child(theme_mode_button(
                                    "Auto",
                                    "theme-auto",
                                    current_mode(ThemeMode::Auto),
                                    move |w| w.set(shell.theme_mode, ThemeMode::Auto),
                                ))
                                .child(theme_mode_button(
                                    "Ice Merino (Light)",
                                    "theme-light",
                                    current_mode(ThemeMode::Light),
                                    move |w| w.set(shell.theme_mode, ThemeMode::Light),
                                ))
                                .child(theme_mode_button(
                                    "Abyssal Ink (Dark)",
                                    "theme-dark",
                                    current_mode(ThemeMode::Dark),
                                    move |w| w.set(shell.theme_mode, ThemeMode::Dark),
                                )),
                        ),
                )
                .child(
                    text("Remote Hosts, Synced Home, and Security settings arrive in Stage H4-4.")
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelTertiary),
                ),
        )
}

fn theme_mode_button(
    label: &'static str,
    test_id: &'static str,
    selected: impl Fn(&mut ReadCx<'_>) -> bool + Copy + 'static,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    hstack()
        .test_id(test_id)
        .semantic_role(SemanticRole::Button)
        .label(label)
        .selected(selected)
        .padding(Edges::from([
            Some(Length::Px(6.0)),
            Some(Length::Px(10.0)),
            Some(Length::Px(6.0)),
            Some(Length::Px(10.0)),
        ]))
        .corner_radius(8.0)
        .cursor(CursorStyle::PointingHand)
        .style_with(move |read, style| {
            if selected(read) {
                style
                    .background(ColorToken::Accent)
                    .foreground(ColorToken::OnAccent)
            } else {
                style
                    .background(ColorToken::Recessed)
                    .foreground(ColorToken::Label)
            }
        })
        .on_tap(on_tap)
        .child(text(label).font(Font::Caption).font_weight(500))
}
