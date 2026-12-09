//! Shared Overview projection controls, menus, and platform-calibrated session lists.
//!
//! - Compact (`iPhone`, `iPhone Duo` Folded & Unfolded Portrait): native `UITableView(InsetGrouped)`
//!   + bottom floating 3-piece Liquid Glass thumb dock (`[⚙]` `[🔍|≡]` `[👁]`).
//! - Regular macOS: native `NSOutlineView(Sidebar)` transparent source list.
//! - Regular iOS (`iPhone Duo` Unfolded Landscape / `iPad`): slim frameless source-list sidebar
//!   matching macOS density with native SF Symbols and quiet rounded selection pills.

mod bottom_dock;
mod native_list;
mod sidebar_list;

use std::sync::Arc;

use octara::{model::surface::host::capabilities::HostSurfaceKind, prelude::*};
use octoii_core::{SessionId, WorkspaceId};
use octoii_host::app::{
    AppHost,
    overview::{GroupBy, OverviewQuery, OverviewState, SessionFilterKind, SessionRow},
};

use crate::commands;

pub(crate) use bottom_dock::{compact_bottom_dock, native_filter_bar};

pub const OVERVIEW_LIST_ID: &str = "overview-list";

/// Shared reactive filter/grouping state consumed by both Desktop Sidebar and Compact Home.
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

    pub fn has_active_filter(self, read: &mut ReadCx<'_>) -> bool {
        read.get(self.status_filter).is_some()
            || !read.get(self.filter_text).trim().is_empty()
            || read.get(self.group_by) == GroupBy::Workspace
    }
}

/// Builds the native `Menu` for switching `By Host / By Workspace` and status filters.
pub(crate) fn filter_menu(read: &mut ReadCx<'_>, controls: OverviewControls) -> Menu {
    let group_by = read.get(controls.group_by);
    let status = read.get(controls.status_filter);
    let item = |id: &str, label: &str, checked: bool| MenuItem::Action {
        id: id.into(),
        label: label.into(),
        enabled: true,
        checked: Some(checked),
        shortcut: None,
        icon: None,
        role: Default::default(),
        subtitle: None,
    };
    Menu {
        name: "View".into(),
        items: vec![
            item(
                commands::OVERVIEW_GROUP_HOST,
                "Group by Host",
                group_by == GroupBy::Host,
            ),
            item(
                commands::OVERVIEW_GROUP_WORKSPACE,
                "Group by Workspace",
                group_by == GroupBy::Workspace,
            ),
            MenuItem::Separator,
            item(
                commands::OVERVIEW_STATUS_ALL,
                "All Sessions",
                status.is_none(),
            ),
            item(
                commands::OVERVIEW_STATUS_BLOCKED,
                "Blocked",
                status == Some(SessionFilterKind::Blocked),
            ),
            item(
                commands::OVERVIEW_STATUS_RUNNING,
                "Running",
                status == Some(SessionFilterKind::Running),
            ),
            item(
                commands::OVERVIEW_STATUS_CHANGES,
                "Has Changes",
                status == Some(SessionFilterKind::HasChanges),
            ),
        ],
    }
}

/// Quick-create helper to pick the first registered workspace for `+`.
pub(crate) fn default_workspace(state: &OverviewState) -> Option<WorkspaceId> {
    state.workspaces.keys().next().copied()
}

/// Shared concise subtitle formatting for both native list rows and iOS Regular sidebar rows.
pub(super) fn row_subtitle(row: &SessionRow, group_by: GroupBy) -> String {
    let status_prefix = if row.blocked {
        "Blocked"
    } else if row.running {
        "Running"
    } else if row.has_changes {
        "Changes"
    } else if row.unread_done {
        "Done"
    } else {
        ""
    };

    let detail = if let Some(summary) = row.summary.as_deref() {
        summary.to_owned()
    } else if group_by == GroupBy::Workspace {
        row.primary_host_label.clone()
    } else if row.child_procs > 0 {
        format!("1+{} Procs", row.child_procs)
    } else if row.running {
        "Working…".into()
    } else {
        "Idle".into()
    };

    if !status_prefix.is_empty() && detail != status_prefix {
        format!("{status_prefix} · {detail}")
    } else {
        detail
    }
}

/// Dispatches to the calibrated session list for the active surface and layout mode.
#[allow(clippy::too_many_arguments)]
#[ui]
pub(crate) fn session_list(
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
    let host_surface = build.read(|read| read.get(env.host_capabilities).surface);
    if !compact && host_surface == HostSurfaceKind::Ios {
        return sidebar_list::ios_regular_sidebar_list(
            build,
            overview_state,
            controls,
            selected_session,
            on_select,
        );
    }
    native_list::native_overview_list(
        build,
        host,
        overview_state,
        controls,
        selected_session,
        resolved_scheme,
        compact,
        on_select,
        on_split,
    )
}
