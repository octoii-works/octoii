//! Native `octara_native::list` presentation (AppKit Sidebar on macOS, UIKit InsetGrouped on iOS Compact).

use std::sync::Arc;

use octara::{
    model::surface::host::capabilities::HostSurfaceKind,
    native_controls::{ControlProps, NativeListProps},
    prelude::*,
};
use octara_native::{
    NativeListAction, NativeListEvent, NativeListRow, NativeListSection, NativeListStyle,
    NativeRowAccessory, list,
};
use octoii_core::SessionId;
use octoii_host::app::{
    AppHost,
    overview::{GroupBy, OverviewGroup, OverviewState, SessionRow, project_overview},
};

use crate::design::{
    symbols,
    theme::{attention_dot_color, card_color, secondary_ink_color},
};

use super::{OVERVIEW_LIST_ID, OverviewControls, row_subtitle};

fn build_sections(
    groups: Vec<OverviewGroup>,
    group_by: GroupBy,
    compact: bool,
    native_actions: bool,
    scheme: ColorScheme,
) -> Vec<NativeListSection> {
    let mut sections = Vec::new();
    for group in groups {
        if !group.children.is_empty() {
            for child in group.children {
                let title = format!("{} · {}", group.label, child.label);
                let rows = child
                    .sessions
                    .into_iter()
                    .map(|row| to_native_row(row, group_by, compact, native_actions, scheme))
                    .collect::<Vec<_>>();
                if !rows.is_empty() {
                    sections
                        .push(NativeListSection::new(child.key.storage_key(), rows).title(title));
                }
            }
        } else if !group.sessions.is_empty() {
            let rows = group
                .sessions
                .into_iter()
                .map(|row| to_native_row(row, group_by, compact, native_actions, scheme))
                .collect::<Vec<_>>();
            sections.push(NativeListSection::new(group.key.storage_key(), rows).title(group.label));
        }
    }
    sections
}

fn to_native_row(
    row: SessionRow,
    group_by: GroupBy,
    compact: bool,
    native_actions: bool,
    scheme: ColorScheme,
) -> NativeListRow {
    let id = row.session.id;
    let subtitle = row_subtitle(&row, group_by);
    let row_icon = if row.needs_attention_dot {
        symbols::session_attention(attention_dot_color(scheme), secondary_ink_color(scheme))
    } else {
        symbols::session_calm(secondary_ink_color(scheme))
    };

    let mut native = NativeListRow::new(id.to_string(), row.session.title)
        .subtitle(subtitle)
        .icon(row_icon);

    if compact {
        native.accessory = NativeRowAccessory::Disclosure;
    }

    // Attach swipe & context menus only when hosted by real AppKit / UIKit NativeList;
    // painted fallback renders an inline trailing glyph button that clashes with Rex silence.
    if native_actions {
        // Safe actions only (Pin / Split) — NEVER swipe-to-approve!
        native.swipe_actions = vec![NativeListAction {
            id: "pin".into(),
            label: if row.pinned {
                "Unpin".into()
            } else {
                "Pin".into()
            },
            destructive: false,
        }];
        native.context_menu = Some(Menu {
            name: "Session".into(),
            items: vec![
                MenuItem::Action {
                    id: "pin".into(),
                    label: if row.pinned {
                        "Unpin Session".into()
                    } else {
                        "Pin Session".into()
                    },
                    enabled: true,
                    checked: None,
                    shortcut: None,
                    icon: Some(symbols::pin()),
                    role: Default::default(),
                    subtitle: None,
                },
                MenuItem::Action {
                    id: "split-h".into(),
                    label: "Open in Split Right".into(),
                    enabled: true,
                    checked: None,
                    shortcut: Some("mod+d".into()),
                    icon: Some(symbols::split_horizontal()),
                    role: Default::default(),
                    subtitle: None,
                },
                MenuItem::Action {
                    id: "split-v".into(),
                    label: "Open in Split Down".into(),
                    enabled: true,
                    checked: None,
                    shortcut: Some("mod+shift+d".into()),
                    icon: Some(symbols::split_vertical()),
                    role: Default::default(),
                    subtitle: None,
                },
            ],
        });
    }
    native
}

#[allow(clippy::too_many_arguments)]
#[ui]
pub(super) fn native_overview_list(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    controls: OverviewControls,
    selected_session: ReadSignal<Option<SessionId>>,
    resolved_scheme: ReadSignal<ColorScheme>,
    compact: bool,
    on_select: impl Fn(&mut WriteCx<'_>, SessionId) + Clone + 'static,
    on_split: impl Fn(&mut WriteCx<'_>, SessionId, bool) + Clone + 'static,
) -> El {
    let env = build.env();
    let uses_native = build.memo(move |read| {
        read.get(env.host_capabilities)
            .supports_view(NativeListProps::KIND)
    });
    let host_surface = build.read(|read| read.get(env.host_capabilities).surface);
    let native_refresh =
        compact && host_surface == HostSurfaceKind::Ios && build.read(|read| read.get(uses_native));
    let list_style = if compact && host_surface != HostSurfaceKind::MacOs {
        NativeListStyle::InsetGrouped
    } else {
        NativeListStyle::Sidebar
    };

    let sections = build.memo(move |read| {
        let query = controls.query(read);
        let group_by = query.group_by;
        let native_actions = read.get(uses_native);
        let scheme = read.get(resolved_scheme);
        read.with(overview_state, |state| {
            let groups = project_overview(state, &query);
            build_sections(groups, group_by, compact, native_actions, scheme)
        })
    });

    let selection = build.binding(
        move |read| read.get(selected_session).map(|id| id.to_string()),
        |_, _| {},
    );

    let pin_host = host.clone();
    let list_el = list(Vec::new())
        .sections(sections)
        .test_id(OVERVIEW_LIST_ID)
        .label("Sessions")
        .style(list_style)
        .selection(selection)
        .refreshable(native_refresh)
        .on_event(move |write, event| match event {
            NativeListEvent::Select { id, .. } => {
                if let Ok(session_id) = id.parse::<SessionId>() {
                    on_select(write, session_id);
                }
            }
            NativeListEvent::Action { id, action, .. } => {
                if let Ok(session_id) = id.parse::<SessionId>() {
                    match action.as_str() {
                        "pin" => {
                            let pinned = pin_host
                                .overview()
                                .subscribe()
                                .borrow()
                                .local
                                .pinned_sessions
                                .contains(&session_id);
                            let _ = pin_host.overview().set_pinned(session_id, !pinned);
                        }
                        "split-h" => on_split(write, session_id, true),
                        "split-v" => on_split(write, session_id, false),
                        _ => {}
                    }
                }
            }
            _ => {}
        })
        .build(build)
        .grow(1.0)
        .basis(0.0)
        .min_width(0.0)
        .min_height(0.0);

    let empty = show(
        move |read| read.with(sections, Vec::is_empty),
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

    let container = vstack()
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .theme_with(move |read, theme| {
            let scheme = read.get(resolved_scheme);
            if list_style == NativeListStyle::InsetGrouped {
                theme.set_color(ColorToken::ControlSurface, card_color(scheme));
            } else {
                theme.set_color(ColorToken::ControlSurface, Color::TRANSPARENT);
            }
        })
        .child(empty)
        .child(list_el);

    if compact {
        if host_surface == HostSurfaceKind::Headless {
            container.padding(Edges::from([
                Some(Length::Px(8.0)),
                Some(Length::Px(12.0)),
                Some(Length::Px(0.0)),
                Some(Length::Px(12.0)),
            ]))
        } else {
            container
        }
    } else {
        container.padding(Edges::horizontal(6.0))
    }
}
