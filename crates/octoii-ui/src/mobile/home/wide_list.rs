//! Slim macOS-calibrated frameless source-list sidebar for iOS Regular (iPhone Duo Unfolded
//! Landscape & iPad): compact single-line density, monochrome SF Symbols + sole Cobalt dot,
//! zero bulky `InsetGrouped` boxes, and quiet rounded pill selection.

use octara::prelude::*;
use octoii_core::SessionId;
use octoii_host::app::overview::{OverviewState, SessionRow, project_overview};

use crate::design::{symbols, theme::tokens};

use crate::overview::{OVERVIEW_LIST_ID, OverviewControls, row_subtitle};

#[derive(Clone, PartialEq)]
enum SidebarItem {
    Header {
        title: String,
        first: bool,
    },
    Row {
        id: SessionId,
        title: String,
        subtitle: String,
        needs_attention_dot: bool,
    },
}

#[ui]
pub(super) fn ios_regular_sidebar_list(
    build: &mut BuildCx<'_>,
    overview_state: ReadSignal<OverviewState>,
    controls: OverviewControls,
    selected_session: ReadSignal<Option<SessionId>>,
    on_select: impl Fn(&mut WriteCx<'_>, SessionId) + Clone + 'static,
) -> El {
    let items = build.derive_list(move |read| {
        let query = controls.query(read);
        let group_by = query.group_by;
        let groups = read.with(overview_state, |state| project_overview(state, &query));
        let mut flat = Vec::new();
        let mut first_section = true;

        let mut push_section = |storage_key: String, title: String, rows: Vec<SessionRow>| {
            if rows.is_empty() {
                return;
            }
            flat.push((
                format!("{OVERVIEW_LIST_ID}-section-{storage_key}"),
                SidebarItem::Header {
                    title,
                    first: first_section,
                },
            ));
            first_section = false;
            for row in rows {
                let id = row.session.id;
                let subtitle = row_subtitle(&row, group_by);
                flat.push((
                    format!("{OVERVIEW_LIST_ID}-row-{id}"),
                    SidebarItem::Row {
                        id,
                        title: row.session.title,
                        subtitle,
                        needs_attention_dot: row.needs_attention_dot,
                    },
                ));
            }
        };

        for group in groups {
            if !group.children.is_empty() {
                for child in group.children {
                    let title = format!("{} · {}", group.label, child.label);
                    push_section(child.key.storage_key(), title, child.sessions);
                }
            } else {
                push_section(group.key.storage_key(), group.label, group.sessions);
            }
        }
        flat
    });

    let empty = show(
        move |read| {
            let query = controls.query(read);
            read.with(overview_state, |state| {
                project_overview(state, &query).is_empty()
            })
        },
        move |_| {
            vstack()
                .padding(Edges::all(20.0))
                .align(Align::Center)
                .child(
                    text("No matching sessions")
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelSecondary),
                )
        },
    );

    scroll_view(Axis::Vertical)
        .test_id(OVERVIEW_LIST_ID)
        .grow(1.0)
        .basis(0.0)
        .min_width(0.0)
        .min_height(0.0)
        .child(
            vstack()
                .fill_width()
                .padding(Edges::from([
                    Some(Length::Px(2.0)),
                    Some(Length::Px(10.0)),
                    Some(Length::Px(8.0)),
                    Some(Length::Px(10.0)),
                ]))
                .spacing(2.0)
                .child(empty)
                .child(each(items, move |build, key, item| {
                    let initial = build.read(|r| r.try_get(item));
                    match initial {
                        Some(SidebarItem::Header { first, .. }) => {
                            section_header(key.as_str(), item, first)
                        }
                        Some(SidebarItem::Row { id, .. }) => {
                            session_row(key.as_str(), item, id, selected_session, on_select.clone())
                        }
                        None => hstack().decorative(),
                    }
                })),
        )
}

fn section_header(key: &str, item: RowSignal<SidebarItem>, first: bool) -> El {
    hstack()
        .test_id(key)
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(if first { 4.0 } else { 14.0 })),
            Some(Length::Px(10.0)),
            Some(Length::Px(4.0)),
            Some(Length::Px(10.0)),
        ]))
        .child(
            text(move |r: &mut ReadCx<'_>| match r.try_get(item) {
                Some(SidebarItem::Header { title, .. }) => title,
                _ => String::new(),
            })
            .font(Font::Caption)
            .font_size(11.5)
            .font_weight(600)
            .foreground(ColorToken::LabelSecondary)
            .line_limit(1)
            .text_overflow(TextOverflow::Ellipsis),
        )
}

fn session_row(
    key: &str,
    item: RowSignal<SidebarItem>,
    id: SessionId,
    selected_session: ReadSignal<Option<SessionId>>,
    on_select: impl Fn(&mut WriteCx<'_>, SessionId) + 'static,
) -> El {
    let is_selected = move |r: &mut ReadCx<'_>| r.get(selected_session) == Some(id);
    let icon_view = keyed(
        move |r: &mut ReadCx<'_>| {
            matches!(
                r.try_get(item),
                Some(SidebarItem::Row {
                    needs_attention_dot: true,
                    ..
                })
            )
        },
        move |_, &attention| {
            if attention {
                // Crisp monochrome SF Symbol `app` + sole Quiet Instrument Cobalt badge dot.
                zstack()
                    .width(17.0)
                    .height(17.0)
                    .child(
                        hstack()
                            .fill()
                            .align(Align::Center)
                            .distribute(Distribute::Center)
                            .child(
                                icon(symbols::app_outline())
                                    .size(15.0)
                                    .foreground(ColorToken::LabelSecondary)
                                    .decorative(),
                            ),
                    )
                    .child(
                        hstack()
                            .fill()
                            .align(Align::Start)
                            .distribute(Distribute::End)
                            .child(
                                hstack()
                                    .width(5.5)
                                    .height(5.5)
                                    .corner_radius(2.75)
                                    .background(tokens::ATTENTION_DOT)
                                    .decorative(),
                            ),
                    )
            } else {
                hstack()
                    .width(17.0)
                    .height(17.0)
                    .align(Align::Center)
                    .distribute(Distribute::Center)
                    .child(
                        icon(symbols::app_outline())
                            .size(14.5)
                            .foreground(ColorToken::LabelSecondary)
                            .decorative(),
                    )
            }
        },
    );
    let row_label = move |r: &mut ReadCx<'_>| match r.try_get(item) {
        Some(SidebarItem::Row { title, .. }) => title,
        _ => String::new(),
    };
    let row_sub = move |r: &mut ReadCx<'_>| match r.try_get(item) {
        Some(SidebarItem::Row { subtitle, .. }) => subtitle,
        _ => String::new(),
    };
    hstack()
        .test_id(key)
        .semantic_role(SemanticRole::Button)
        .label(row_label)
        .selected(is_selected)
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(7.0)),
            Some(Length::Px(10.0)),
            Some(Length::Px(7.0)),
            Some(Length::Px(10.0)),
        ]))
        .spacing(9.0)
        .align(Align::Center)
        .corner_radius(10.0)
        .cursor(CursorStyle::PointingHand)
        .style_with(move |r, style| {
            if is_selected(r) {
                style.background(ColorToken::FillSelected)
            } else {
                style.background(Color::TRANSPARENT)
            }
        })
        .on_tap(move |w| on_select(w, id))
        .child(icon_view)
        .child(
            vstack()
                .grow(1.0)
                .min_width(0.0)
                .spacing(1.5)
                .child(
                    text(row_label)
                        .font(Font::Caption)
                        .font_size(13.0)
                        .font_weight(600)
                        .foreground(ColorToken::Label)
                        .line_limit(1)
                        .text_overflow(TextOverflow::Ellipsis),
                )
                .child(
                    text(row_sub)
                        .font(Font::Caption)
                        .font_size(11.5)
                        .foreground(ColorToken::LabelSecondary)
                        .line_limit(1)
                        .text_overflow(TextOverflow::Ellipsis),
                ),
        )
}
