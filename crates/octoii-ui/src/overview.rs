//! Native `octara_native::list` Overview presentation shared by Desktop Sidebar and Compact Home.
//!
//! - Desktop (`Regular`): `NativeListStyle::Sidebar` (AppKit source list on macOS).
//! - Mobile (`Compact`): `NativeListStyle::InsetGrouped` (UIKit inset-grouped list on iOS)
//!   with bottom 3-piece floating Liquid Glass thumb dock (`[⚙]` `[🔍|≡]` `[👁]`).
//! - Grouping (`By Host` / `By Workspace`) and status filters live cleanly in native `Menu`
//!   popups so the sidebar stays Rex-quiet with zero chip clutter.

use std::sync::Arc;

use octara::{
    model::surface::host::capabilities::HostSurfaceKind,
    native_controls::{ControlProps, NativeListProps},
    prelude::*,
};
use octara_native::{
    NativeListAction, NativeListEvent, NativeListRow, NativeListSection, NativeListStyle,
    NativeRowAccessory, list, search_field,
};
use octoii_core::{SessionId, WorkspaceId};
use octoii_host::app::{
    AppHost,
    overview::{
        GroupBy, OverviewGroup, OverviewQuery, OverviewState, SessionFilterKind, SessionRow,
        project_overview,
    },
};

use crate::{
    symbols,
    theme::{attention_dot_color, card_color, secondary_ink_color, tokens},
};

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
                "overview.group.host",
                "Group by Host",
                group_by == GroupBy::Host,
            ),
            item(
                "overview.group.workspace",
                "Group by Workspace",
                group_by == GroupBy::Workspace,
            ),
            MenuItem::Separator,
            item("overview.status.all", "All Sessions", status.is_none()),
            item(
                "overview.status.blocked",
                "Blocked",
                status == Some(SessionFilterKind::Blocked),
            ),
            item(
                "overview.status.running",
                "Running",
                status == Some(SessionFilterKind::Running),
            ),
            item(
                "overview.status.changes",
                "Has Changes",
                status == Some(SessionFilterKind::HasChanges),
            ),
        ],
    }
}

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
            // Host -> Workspace two-level grouping: emit clean `"Studio · octoii"` native sections.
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

/// Native `octara_native::list` consuming `OverviewStore`.
#[allow(clippy::too_many_arguments)]
#[ui]
pub(crate) fn native_overview_list(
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
    if !compact && host_surface == HostSurfaceKind::Ios {
        return ios_regular_sidebar_list(
            build,
            overview_state,
            controls,
            selected_session,
            on_select,
        );
    }
    let native_refresh =
        compact && host_surface == HostSurfaceKind::Ios && build.read(|read| read.get(uses_native));
    // On iPhone Compact (iPhone 18, Duo Folded, Duo Unfolded Portrait), `InsetGrouped` renders
    // native per-section rounded cards on a full-bleed grouped canvas. On macOS, `Sidebar`
    // (`NSTableViewStyle::SourceList`) is transparent and blends seamlessly into our unified backdrop.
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

    // Full-bleed edge-to-edge list ("Zero-Line Glass Bleed"): never chop off the list
    // above the floating bottom dock or wrap native tables inside an extra padded box.
    let container = vstack()
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .theme_with(move |read, theme| {
            let scheme = read.get(resolved_scheme);
            if list_style == NativeListStyle::InsetGrouped {
                theme.set_color(ColorToken::ControlSurface, card_color(scheme));
            } else {
                // Transparent rows sit directly on the unified canvas / vibrant material.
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
    } else if host_surface == HostSurfaceKind::Ios {
        container
    } else {
        container.padding(Edges::horizontal(6.0))
    }
}

/// Sleek macOS-calibrated frameless source-list sidebar for iOS Regular (iPhone Duo Unfolded
/// Landscape & iPad): compact single-line density, real native Apple SF Symbols, zero bulky
/// `InsetGrouped` boxes or row dividers, and quiet rounded pill selection.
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
fn ios_regular_sidebar_list(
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
                        Some(SidebarItem::Header { first, .. }) => hstack()
                            .test_id(key.as_str())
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
                            ),
                        Some(SidebarItem::Row { id, .. }) => {
                            let is_selected =
                                move |r: &mut ReadCx<'_>| r.get(selected_session) == Some(id);
                            let on_select = on_select.clone();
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
                                                icon(symbols::agent())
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
                                .test_id(key.as_str())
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
                        None => hstack().decorative(),
                    }
                })),
        )
}

fn row_subtitle(row: &SessionRow, group_by: GroupBy) -> String {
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

/// Optional native `SearchField` bar (0ms local filter; hidden by default to keep Rex chrome clean).
#[ui]
pub(crate) fn native_filter_bar(
    build: &mut BuildCx<'_>,
    controls: OverviewControls,
    input_id: &'static str,
) -> El {
    let binding = build.binding(
        move |read| read.get(controls.filter_text),
        move |write, next| write.set(controls.filter_text, next),
    );
    hstack()
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(4.0)),
            Some(Length::Px(12.0)),
            Some(Length::Px(6.0)),
            Some(Length::Px(12.0)),
        ]))
        .child(
            search_field(binding)
                .test_id(input_id)
                .placeholder("Filter sessions…")
                .label("Filter sessions")
                .build(build)
                .fill_width(),
        )
}

/// Quick-create helper to pick the first registered workspace for `+`.
pub(crate) fn default_workspace(state: &OverviewState) -> Option<WorkspaceId> {
    state.workspaces.keys().next().copied()
}

/// Compact Home / iOS Landscape sidebar bottom thumb zone: three floating Liquid Glass controls
/// (`[⚙]` `[🔍|≡]` `[👁]`). Uses native Apple `SurfaceMaterial::Glass` (`GlassEffectContainer`).
#[ui]
pub(crate) fn compact_bottom_dock(
    _build: &mut BuildCx<'_>,
    controls: OverviewControls,
    vibrant: ReadSignal<bool>,
    horizontal_pad: f32,
    bottom_pad: f32,
    on_open_settings: impl Fn(&mut WriteCx<'_>) + 'static,
    on_toggle_filter_menu: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let focused_active = move |read: &mut ReadCx<'_>| read.get(controls.focused_only);
    let filter_open = move |read: &mut ReadCx<'_>| read.get(controls.show_filter_bar);
    let glass_group = GlassEffectContainer::new(1);

    let apply_glass = move |read: &mut ReadCx<'_>, style: StylePatch| {
        if read.get(vibrant) {
            // Native Apple UIGlassEffect / NSGlassEffectView with subtle translucent tint + hairline
            // rim so floating capsules stay tactile even over empty grouped canvas.
            style
                .background(tokens::GLASS)
                .border(0.5)
                .border_color(tokens::GLASS_RIM)
                .surface_material(glass_group.material(GlassStyle::Regular, None, true))
        } else {
            style
                .material(Material::GlassRegular)
                .shadow(Elevation::Floating)
        }
    };

    hstack()
        .test_id("compact-home-dock")
        .fill_width()
        .shrink(0.0)
        .padding(Edges::from([
            Some(Length::Px(8.0)),
            Some(Length::Px(horizontal_pad)),
            Some(Length::Px(bottom_pad)),
            Some(Length::Px(horizontal_pad)),
        ]))
        .align(Align::Center)
        .distribute(Distribute::Between)
        .child(
            hstack()
                .test_id("compact-settings-button")
                .semantic_role(SemanticRole::Button)
                .label("Settings")
                .width(44.0)
                .height(44.0)
                .corner_radius(22.0)
                .style_with(apply_glass)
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
        .child(
            hstack()
                .spacing(10.0)
                .align(Align::Center)
                .child(
                    hstack()
                        .height(44.0)
                        .corner_radius(22.0)
                        .padding(Edges::horizontal(6.0))
                        .spacing(4.0)
                        .style_with(apply_glass)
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
                                .label("Grouping and filters")
                                .width(34.0)
                                .height(34.0)
                                .corner_radius(17.0)
                                .align(Align::Center)
                                .distribute(Distribute::Center)
                                .cursor(CursorStyle::PointingHand)
                                .on_tap(on_toggle_filter_menu)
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
                        .width(44.0)
                        .height(44.0)
                        .corner_radius(22.0)
                        .align(Align::Center)
                        .distribute(Distribute::Center)
                        .cursor(CursorStyle::PointingHand)
                        .style_with(move |read, style| {
                            if focused_active(read) {
                                style
                                    .background(ColorToken::Accent)
                                    .border(0.5)
                                    .border_color(ColorToken::Accent)
                            } else {
                                apply_glass(read, style)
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
