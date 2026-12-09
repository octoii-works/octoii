//! Unified OverviewStore presentation for both Compact Home and Regular Desktop Sidebar.
//!
//! Strict Quiet Instrument v1 rules:
//! - Flat normalized state projected via `project_overview` (`By Host` / `By Workspace`).
//! - Zero global full-text search on Home: `🔍` is 0ms in-memory local filtering.
//! - Single Cobalt `#086BEC` (Dark `#2F81F7`) attention dot for `Blocked` / unread `Done`.
//! - Running sessions show muted `···` on the right with ZERO colored icon dot.
//! - `[Blocked]` pill uses calm neutral slate (`blocked_bg` / `blocked_fg`).

use std::sync::Arc;

use octara::prelude::*;
use octara_ui::{button, icon_button, search_field};
use octoii_core::{SessionId, WorkspaceId};
use octoii_host::app::{
    AppHost, ConnectivityState,
    overview::{
        GroupBy, GroupKey, OverviewGroup, OverviewQuery, OverviewState, SessionFilterKind,
        SessionRow, project_overview,
    },
};

use crate::{symbols, theme::tokens};

/// Shared reactive filter/grouping controls for both Compact Home and Desktop Sidebar.
#[derive(Clone, Copy)]
pub(crate) struct OverviewControls {
    pub group_by: Signal<GroupBy>,
    pub focused_only: Signal<bool>,
    pub filter_text: Signal<String>,
    pub status_filter: Signal<Option<SessionFilterKind>>,
    pub show_filter_bar: Signal<bool>,
}

impl OverviewControls {
    pub fn new(build: &mut BuildCx<'_>) -> Self {
        Self {
            group_by: build.signal(GroupBy::Host),
            focused_only: build.signal(false),
            filter_text: build.signal(String::new()),
            status_filter: build.signal(None),
            show_filter_bar: build.signal(false),
        }
    }

    pub fn query(self, read: &mut ReadCx<'_>) -> OverviewQuery {
        OverviewQuery {
            group_by: read.get(self.group_by),
            focused_only: read.get(self.focused_only),
            filter_text: read.get(self.filter_text),
            host_filter: None,
            status_filter: read.get(self.status_filter),
        }
    }
}

#[derive(Clone, PartialEq)]
enum FlatItem {
    HostHeader {
        key: GroupKey,
        label: String,
        collapsed: bool,
        online: bool,
        local: bool,
    },
    WorkspaceHeader {
        key: GroupKey,
        workspace: WorkspaceId,
        label: String,
        collapsed: bool,
        nested: bool,
    },
    Session(SessionRow),
}

fn flatten_groups(
    state: &OverviewState,
    groups: Vec<OverviewGroup>,
    nested: bool,
    out: &mut Vec<(String, FlatItem)>,
) {
    for group in groups {
        let storage_key = group.key.storage_key();
        match group.key {
            GroupKey::Host(host_id) => {
                let online = host_id
                    .and_then(|id| state.hosts.get(&id))
                    .is_none_or(|host| host.online);
                let local = host_id.is_some() && host_id == state.local_host;
                out.push((
                    storage_key,
                    FlatItem::HostHeader {
                        key: group.key,
                        label: group.label,
                        collapsed: group.collapsed,
                        online,
                        local,
                    },
                ));
            }
            GroupKey::Workspace(workspace) | GroupKey::HostWorkspace { workspace, .. } => {
                out.push((
                    storage_key,
                    FlatItem::WorkspaceHeader {
                        key: group.key,
                        workspace,
                        label: group.label,
                        collapsed: group.collapsed,
                        nested,
                    },
                ));
            }
        }
        if !group.collapsed {
            for row in group.sessions {
                out.push((
                    format!("session/{}", row.session.id),
                    FlatItem::Session(row),
                ));
            }
            flatten_groups(state, group.children, true, out);
        }
    }
}

/// Renders the grouped session list body shared by Compact Home and Regular Sidebar.
#[ui]
pub(crate) fn list_body(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    controls: OverviewControls,
    selected_session: ReadSignal<Option<SessionId>>,
    compact: bool,
    on_select: impl Fn(&mut WriteCx<'_>, SessionId) + Clone + 'static,
) -> El {
    let rows = build.derive_list(move |read| {
        let query = controls.query(read);
        read.with(overview_state, |state| {
            let groups = project_overview(state, &query);
            let mut items = Vec::new();
            flatten_groups(state, groups, false, &mut items);
            items
        })
    });

    let empty = show(
        move |read| read.len(rows) == 0,
        move |_| {
            vstack()
                .padding(Edges::all(24.0))
                .spacing(6.0)
                .align(Align::Center)
                .child(
                    text(move |read: &mut ReadCx<'_>| {
                        if !read.get(controls.filter_text).trim().is_empty()
                            || read.get(controls.focused_only)
                            || read.get(controls.status_filter).is_some()
                        {
                            "No matching sessions"
                        } else {
                            match read.with(overview_state, |s| s.connectivity) {
                                ConnectivityState::Degraded { .. } => "Connecting to host…",
                                ConnectivityState::SyncedOffline => "Offline · no cached sessions",
                                ConnectivityState::Live => "No sessions yet",
                            }
                        }
                    })
                    .font(Font::Subheadline)
                    .foreground(ColorToken::LabelSecondary),
                )
        },
    );

    let list = vstack()
        .spacing(2.0)
        .padding(Edges::from([
            Some(Length::Px(if compact { 8.0 } else { 4.0 })),
            Some(Length::Px(if compact { 16.0 } else { 10.0 })),
            Some(Length::Px(if compact { 96.0 } else { 16.0 })),
            Some(Length::Px(if compact { 16.0 } else { 10.0 })),
        ]))
        .child(empty)
        .child(each(rows, move |build, key, item| {
            let snapshot = build.read(|read| read.try_get(item));
            let Some(initial) = snapshot else {
                return hstack().height(0.0);
            };
            match initial {
                FlatItem::HostHeader { key: group_key, .. } => {
                    host_header(host.clone(), key.as_str(), group_key, item)
                }
                FlatItem::WorkspaceHeader {
                    key: group_key,
                    workspace,
                    nested,
                    ..
                } => workspace_header(
                    build,
                    host.clone(),
                    key.as_str(),
                    group_key,
                    workspace,
                    nested,
                    item,
                    on_select.clone(),
                ),
                FlatItem::Session(ref row) => {
                    let id = row.session.id;
                    session_row(
                        key.as_str(),
                        id,
                        item,
                        controls.group_by,
                        selected_session,
                        compact,
                        on_select.clone(),
                    )
                }
            }
        }));

    scroll_view(Axis::Vertical)
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .child(list)
}

fn host_header(
    host: Arc<AppHost>,
    test_id: &str,
    group_key: GroupKey,
    item: RowSignal<FlatItem>,
) -> El {
    let label = move |read: &mut ReadCx<'_>| match read.try_get(item) {
        Some(FlatItem::HostHeader { label, .. }) => label,
        _ => String::new(),
    };
    let is_local = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::HostHeader { local: true, .. })
        )
    };
    let is_online = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::HostHeader { online: true, .. })
        )
    };
    let is_collapsed = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::HostHeader {
                collapsed: true,
                ..
            })
        )
    };

    hstack()
        .test_id(test_id)
        .semantic_role(SemanticRole::Heading)
        .label(label)
        .padding(Edges::from([
            Some(Length::Px(12.0)),
            Some(Length::Px(4.0)),
            Some(Length::Px(4.0)),
            Some(Length::Px(4.0)),
        ]))
        .spacing(6.0)
        .align(Align::Center)
        .cursor(CursorStyle::PointingHand)
        .on_tap(move |write| {
            let collapsed = matches!(
                write.read(|read| read.try_get(item)),
                Some(FlatItem::HostHeader {
                    collapsed: true,
                    ..
                })
            );
            let _ = host.overview().set_collapsed(&group_key, !collapsed);
        })
        .child(keyed(is_local, |_, &local| {
            icon(if local {
                symbols::host_desktop()
            } else {
                symbols::host_server()
            })
            .size(14.0)
            .foreground(ColorToken::LabelSecondary)
            .decorative()
        }))
        .child(
            text(label)
                .font(Font::Subheadline)
                .font_weight(600)
                .foreground(ColorToken::Label)
                .line_limit(1)
                .min_width(0.0)
                .grow(1.0),
        )
        .child(
            text(move |read: &mut ReadCx<'_>| if is_online(read) { "" } else { "Offline" })
                .font(Font::Caption)
                .foreground(ColorToken::LabelTertiary),
        )
        .child(keyed(is_collapsed, |_, &collapsed| {
            icon(if collapsed {
                symbols::chevron_right()
            } else {
                symbols::chevron_down()
            })
            .size(12.0)
            .foreground(ColorToken::LabelTertiary)
            .decorative()
        }))
}

#[allow(clippy::too_many_arguments)]
fn workspace_header(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    test_id: &str,
    group_key: GroupKey,
    workspace: WorkspaceId,
    nested: bool,
    item: RowSignal<FlatItem>,
    on_select: impl Fn(&mut WriteCx<'_>, SessionId) + Clone + 'static,
) -> El {
    let label = move |read: &mut ReadCx<'_>| match read.try_get(item) {
        Some(FlatItem::WorkspaceHeader { label, .. }) => label,
        _ => String::new(),
    };
    let is_collapsed = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::WorkspaceHeader {
                collapsed: true,
                ..
            })
        )
    };
    let create_host = host.clone();
    let created = build.signal(None::<SessionId>);
    build.watch(
        move |read| read.get(created),
        move |write, id, _| {
            if let Some(session_id) = *id {
                write.set(created, None);
                on_select(write, session_id);
            }
        },
    );

    let create_action = move |write: &mut WriteCx<'_>| {
        let host = create_host.clone();
        write.spawn("create session", move |task| async move {
            if let Ok(record) = host.create_session(workspace, "New session".into()).await {
                let _ = task.write(|w| w.set(created, Some(record.id)));
            }
        });
    };

    let collapse_host = host.clone();
    hstack()
        .test_id(test_id)
        .padding(Edges::from([
            Some(Length::Px(if nested { 4.0 } else { 10.0 })),
            Some(Length::Px(4.0)),
            Some(Length::Px(4.0)),
            Some(Length::Px(if nested { 8.0 } else { 4.0 })),
        ]))
        .spacing(6.0)
        .align(Align::Center)
        .child(
            hstack()
                .spacing(6.0)
                .align(Align::Center)
                .grow(1.0)
                .min_width(0.0)
                .cursor(CursorStyle::PointingHand)
                .on_tap(move |write| {
                    let collapsed = matches!(
                        write.read(|read| read.try_get(item)),
                        Some(FlatItem::WorkspaceHeader {
                            collapsed: true,
                            ..
                        })
                    );
                    let _ = collapse_host
                        .overview()
                        .set_collapsed(&group_key, !collapsed);
                })
                .child(
                    icon(symbols::folder())
                        .size(13.0)
                        .foreground(ColorToken::LabelTertiary)
                        .decorative(),
                )
                .child(
                    text(label)
                        .font(Font::Caption)
                        .font_weight(500)
                        .foreground(ColorToken::LabelSecondary)
                        .line_limit(1)
                        .min_width(0.0)
                        .grow(1.0),
                ),
        )
        .child(
            icon_button(symbols::plus_circle())
                .label("New session")
                .tooltip("New session in workspace")
                .test_id(format!("new-session/{workspace}"))
                .on_tap(create_action),
        )
        .child(keyed(is_collapsed, move |_, &collapsed| {
            let host = host.clone();
            icon_button(if collapsed {
                symbols::chevron_right()
            } else {
                symbols::chevron_down()
            })
            .label("Toggle workspace group")
            .on_tap(move |_| {
                let _ = host.overview().set_collapsed(&group_key, !collapsed);
            })
        }))
}

#[allow(clippy::too_many_arguments)]
fn session_row(
    test_id: &str,
    session_id: SessionId,
    item: RowSignal<FlatItem>,
    group_by: Signal<GroupBy>,
    selected_session: ReadSignal<Option<SessionId>>,
    compact: bool,
    on_select: impl Fn(&mut WriteCx<'_>, SessionId) + Clone + 'static,
) -> El {
    let title = move |read: &mut ReadCx<'_>| match read.try_get(item) {
        Some(FlatItem::Session(row)) => row.session.title,
        _ => String::new(),
    };
    let subtitle = move |read: &mut ReadCx<'_>| match read.try_get(item) {
        Some(FlatItem::Session(row)) => {
            if let Some(summary) = row.summary {
                summary
            } else if read.get(group_by) == GroupBy::Workspace {
                row.primary_host_label
            } else if row.child_procs > 0 {
                format!("1+{} Procs", row.child_procs)
            } else if row.has_changes {
                "Worktree changes ready".into()
            } else if row.running {
                "Working…".into()
            } else {
                "Idle".into()
            }
        }
        _ => String::new(),
    };

    let needs_dot = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::Session(row)) if row.needs_attention_dot
        )
    };
    let is_blocked = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::Session(row)) if row.blocked
        )
    };
    let is_running = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::Session(row)) if row.running && !row.blocked
        )
    };
    let has_changes = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::Session(row)) if row.has_changes && !row.blocked
        )
    };
    let is_pinned = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::Session(row)) if row.pinned
        )
    };
    let has_remote_children = move |read: &mut ReadCx<'_>| {
        matches!(
            read.try_get(item),
            Some(FlatItem::Session(row)) if !row.remote_hosts.is_empty()
        )
    };

    let icon_badge = zstack()
        .width(28.0)
        .height(28.0)
        .shrink(0.0)
        .align(Align::Center)
        .distribute(Distribute::Center)
        .child(
            hstack()
                .width(26.0)
                .height(26.0)
                .corner_radius(8.0)
                .background(ColorToken::Recessed)
                .align(Align::Center)
                .distribute(Distribute::Center)
                .child(
                    icon(symbols::agent())
                        .size(14.0)
                        .foreground(ColorToken::LabelSecondary)
                        .decorative(),
                ),
        )
        // Single Cobalt attention dot law: ONLY for Blocked or unread Done (zero dot for Running).
        .child(
            hstack()
                .width(8.0)
                .height(8.0)
                .corner_radius(4.0)
                .background(tokens::ATTENTION_DOT)
                .border(1.5)
                .border_color(tokens::CARD)
                .align_self(AlignItems::Start)
                .visible_when(needs_dot)
                .decorative(),
        );

    let trailing = hstack()
        .spacing(6.0)
        .align(Align::Center)
        .shrink(0.0)
        .child(
            icon(symbols::pin())
                .size(11.0)
                .foreground(ColorToken::LabelTertiary)
                .visible_when(is_pinned)
                .decorative(),
        )
        // Calm neutral slate `[Blocked]` pill (never orange on Home list).
        .child(
            hstack()
                .padding(Edges::from([
                    Some(Length::Px(2.0)),
                    Some(Length::Px(7.0)),
                    Some(Length::Px(2.0)),
                    Some(Length::Px(7.0)),
                ]))
                .corner_radius(6.0)
                .background(tokens::BLOCKED_BG)
                .visible_when(is_blocked)
                .child(
                    text("Blocked")
                        .font(Font::Caption)
                        .font_size(11.0)
                        .font_weight(500)
                        .foreground(tokens::BLOCKED_FG),
                ),
        )
        // Quiet muted `···` when Running (no colored icon dot).
        .child(
            text("···")
                .font(Font::Caption)
                .font_weight(600)
                .foreground(ColorToken::LabelTertiary)
                .visible_when(is_running),
        )
        // Subtle change indicator when Worktree changes exist.
        .child(
            hstack()
                .padding(Edges::from([
                    Some(Length::Px(2.0)),
                    Some(Length::Px(6.0)),
                    Some(Length::Px(2.0)),
                    Some(Length::Px(6.0)),
                ]))
                .corner_radius(6.0)
                .background(ColorToken::Recessed)
                .visible_when(has_changes)
                .child(
                    text("Diff")
                        .font(Font::Caption)
                        .font_size(11.0)
                        .foreground(ColorToken::LabelSecondary),
                ),
        )
        .child(
            icon(symbols::chevron_right())
                .size(12.0)
                .foreground(ColorToken::LabelQuaternary)
                .visible_when(compact)
                .decorative(),
        );

    let is_selected = move |read: &mut ReadCx<'_>| read.get(selected_session) == Some(session_id);

    hstack()
        .test_id(test_id)
        .semantic_role(SemanticRole::Button)
        .label(title)
        .selected(is_selected)
        .fill_width()
        .min_width(0.0)
        .padding(Edges::from([
            Some(Length::Px(if compact { 10.0 } else { 8.0 })),
            Some(Length::Px(10.0)),
            Some(Length::Px(if compact { 10.0 } else { 8.0 })),
            Some(Length::Px(10.0)),
        ]))
        .corner_radius(if compact { 12.0 } else { 8.0 })
        .spacing(10.0)
        .align(Align::Center)
        .cursor(CursorStyle::PointingHand)
        .style_with(move |read, style| {
            if is_selected(read) {
                style.background(ColorToken::FillSelected)
            } else if compact {
                style.background(tokens::CARD)
            } else {
                style.background(Color::TRANSPARENT)
            }
        })
        .for_state(octara::State::HOVER, |p| {
            p.background(ColorToken::FillHover)
        })
        .on_tap(move |write| on_select(write, session_id))
        .child(icon_badge)
        .child(
            vstack()
                .spacing(2.0)
                .grow(1.0)
                .min_width(0.0)
                .child(
                    hstack()
                        .spacing(6.0)
                        .align(Align::Center)
                        .min_width(0.0)
                        .child(
                            text(title)
                                .font(Font::Subheadline)
                                .font_weight(500)
                                .foreground(ColorToken::Label)
                                .line_limit(1)
                                .text_overflow(TextOverflow::Ellipsis)
                                .min_width(0.0)
                                .grow(1.0),
                        )
                        .child(
                            text("multi-host")
                                .font(Font::Caption)
                                .font_size(11.0)
                                .foreground(ColorToken::LabelTertiary)
                                .visible_when(has_remote_children),
                        ),
                )
                .child(
                    text(subtitle)
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelSecondary)
                        .line_limit(1)
                        .text_overflow(TextOverflow::Ellipsis)
                        .min_width(0.0),
                ),
        )
        .child(trailing)
}

/// Compact inline 0ms local filter + grouping bar (used in Desktop Sidebar and toggled in Compact Home).
#[ui]
pub(crate) fn filter_strip(
    build: &mut BuildCx<'_>,
    controls: OverviewControls,
    input_id: &'static str,
) -> El {
    let filter_binding = build.binding(
        move |read| read.get(controls.filter_text),
        move |write, next| write.set(controls.filter_text, next),
    );
    let active_status = move |kind: SessionFilterKind| {
        move |read: &mut ReadCx<'_>| read.get(controls.status_filter) == Some(kind)
    };

    vstack()
        .spacing(6.0)
        .padding(Edges::from([
            Some(Length::Px(4.0)),
            Some(Length::Px(10.0)),
            Some(Length::Px(6.0)),
            Some(Length::Px(10.0)),
        ]))
        .child(
            search_field(filter_binding)
                .input_id(input_id)
                .placeholder("Filter hosts, workspaces, sessions")
                .build(build)
                .fill_width(),
        )
        .child(
            hstack()
                .spacing(6.0)
                .align(Align::Center)
                .child(
                    button(
                        move |read: &mut ReadCx<'_>| match read.get(controls.group_by) {
                            GroupBy::Host => "By Host",
                            GroupBy::Workspace => "By Workspace",
                        },
                    )
                    .ghost()
                    .haptic(None)
                    .test_id("overview-group-toggle")
                    .on_tap(move |write| {
                        let next = match write.get(controls.group_by) {
                            GroupBy::Host => GroupBy::Workspace,
                            GroupBy::Workspace => GroupBy::Host,
                        };
                        write.set(controls.group_by, next);
                    })
                    .build(),
                )
                .child(filter_chip(
                    "Blocked",
                    "filter-blocked",
                    active_status(SessionFilterKind::Blocked),
                    move |write| {
                        toggle_status(write, controls.status_filter, SessionFilterKind::Blocked)
                    },
                ))
                .child(filter_chip(
                    "Running",
                    "filter-running",
                    active_status(SessionFilterKind::Running),
                    move |write| {
                        toggle_status(write, controls.status_filter, SessionFilterKind::Running)
                    },
                ))
                .child(filter_chip(
                    "Diff",
                    "filter-diff",
                    active_status(SessionFilterKind::HasChanges),
                    move |write| {
                        toggle_status(write, controls.status_filter, SessionFilterKind::HasChanges)
                    },
                )),
        )
}

fn toggle_status(
    write: &mut WriteCx<'_>,
    signal: Signal<Option<SessionFilterKind>>,
    kind: SessionFilterKind,
) {
    let next = if write.get(signal) == Some(kind) {
        None
    } else {
        Some(kind)
    };
    write.set(signal, next);
}

fn filter_chip(
    label: &'static str,
    test_id: &'static str,
    active: impl Fn(&mut ReadCx<'_>) -> bool + Copy + 'static,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    hstack()
        .test_id(test_id)
        .semantic_role(SemanticRole::Button)
        .label(label)
        .selected(active)
        .padding(Edges::from([
            Some(Length::Px(3.0)),
            Some(Length::Px(8.0)),
            Some(Length::Px(3.0)),
            Some(Length::Px(8.0)),
        ]))
        .corner_radius(6.0)
        .cursor(CursorStyle::PointingHand)
        .style_with(move |read, style| {
            if active(read) {
                style
                    .background(ColorToken::Accent)
                    .foreground(ColorToken::OnAccent)
            } else {
                style
                    .background(ColorToken::Recessed)
                    .foreground(ColorToken::LabelSecondary)
            }
        })
        .on_tap(on_tap)
        .child(
            text(label)
                .font(Font::Caption)
                .font_size(11.0)
                .font_weight(500),
        )
}

/// Compact Home bottom thumb zone: three floating Liquid Glass controls (`[⚙]` `[🔍|≡]` `[👁]`).
#[ui]
pub(crate) fn compact_bottom_dock(
    _build: &mut BuildCx<'_>,
    controls: OverviewControls,
    on_open_settings: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let focused_active = move |read: &mut ReadCx<'_>| read.get(controls.focused_only);
    let filter_open = move |read: &mut ReadCx<'_>| read.get(controls.show_filter_bar);

    hstack()
        .test_id("compact-home-dock")
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(8.0)),
            Some(Length::Px(20.0)),
            Some(Length::Px(12.0)),
            Some(Length::Px(20.0)),
        ]))
        .align(Align::Center)
        .distribute(Distribute::Between)
        // Left circular [⚙]
        .child(
            hstack()
                .test_id("compact-settings-button")
                .semantic_role(SemanticRole::Button)
                .label("Settings")
                .width(42.0)
                .height(42.0)
                .corner_radius(21.0)
                .background(tokens::GLASS)
                .border(0.5)
                .border_color(tokens::GLASS_RIM)
                .align(Align::Center)
                .distribute(Distribute::Center)
                .cursor(CursorStyle::PointingHand)
                .on_tap(on_open_settings)
                .child(
                    icon(symbols::gear())
                        .size(18.0)
                        .foreground(ColorToken::Label)
                        .decorative(),
                ),
        )
        // Right cluster: [ 🔍 | ≡ ] dual pill + [ 👁 ] Focus toggle
        .child(
            hstack()
                .spacing(10.0)
                .align(Align::Center)
                .child(
                    hstack()
                        .height(42.0)
                        .corner_radius(21.0)
                        .padding(Edges::horizontal(6.0))
                        .spacing(4.0)
                        .background(tokens::GLASS)
                        .border(0.5)
                        .border_color(tokens::GLASS_RIM)
                        .align(Align::Center)
                        .child(
                            hstack()
                                .test_id("compact-search-toggle")
                                .semantic_role(SemanticRole::Button)
                                .label("Filter sessions")
                                .width(34.0)
                                .height(34.0)
                                .corner_radius(17.0)
                                .align(Align::Center)
                                .distribute(Distribute::Center)
                                .cursor(CursorStyle::PointingHand)
                                .style_with(move |read, style| {
                                    if filter_open(read) {
                                        style.background(tokens::GLASS_CHIP)
                                    } else {
                                        style
                                    }
                                })
                                .on_tap(move |write| {
                                    let open = !write.get(controls.show_filter_bar);
                                    write.set(controls.show_filter_bar, open);
                                    if !open {
                                        write.set(controls.filter_text, String::new());
                                    }
                                })
                                .child(
                                    icon(symbols::search())
                                        .size(16.0)
                                        .foreground(ColorToken::Label)
                                        .decorative(),
                                ),
                        )
                        .child(
                            hstack()
                                .width(1.0)
                                .height(18.0)
                                .background(ColorToken::Separator)
                                .decorative(),
                        )
                        .child(
                            hstack()
                                .test_id("compact-group-toggle")
                                .semantic_role(SemanticRole::Button)
                                .label("Switch grouping")
                                .width(34.0)
                                .height(34.0)
                                .corner_radius(17.0)
                                .align(Align::Center)
                                .distribute(Distribute::Center)
                                .cursor(CursorStyle::PointingHand)
                                .on_tap(move |write| {
                                    let next = match write.get(controls.group_by) {
                                        GroupBy::Host => GroupBy::Workspace,
                                        GroupBy::Workspace => GroupBy::Host,
                                    };
                                    write.set(controls.group_by, next);
                                })
                                .child(
                                    icon(symbols::filter_lines())
                                        .size(16.0)
                                        .foreground(ColorToken::Label)
                                        .decorative(),
                                ),
                        ),
                )
                .child(
                    hstack()
                        .test_id("compact-focus-toggle")
                        .semantic_role(SemanticRole::Button)
                        .label("Focused sessions")
                        .selected(focused_active)
                        .width(42.0)
                        .height(42.0)
                        .corner_radius(21.0)
                        .border(0.5)
                        .align(Align::Center)
                        .distribute(Distribute::Center)
                        .cursor(CursorStyle::PointingHand)
                        .style_with(move |read, style| {
                            if focused_active(read) {
                                style
                                    .background(ColorToken::Accent)
                                    .border_color(ColorToken::Accent)
                            } else {
                                style
                                    .background(tokens::GLASS)
                                    .border_color(tokens::GLASS_RIM)
                            }
                        })
                        .on_tap(move |write| {
                            let next = !write.get(controls.focused_only);
                            write.set(controls.focused_only, next);
                        })
                        .child(
                            icon(symbols::eye())
                                .size(18.0)
                                .style_with(move |read, style| {
                                    if focused_active(read) {
                                        style.foreground(ColorToken::OnAccent)
                                    } else {
                                        style.foreground(ColorToken::Label)
                                    }
                                })
                                .decorative(),
                        ),
                ),
        )
}
