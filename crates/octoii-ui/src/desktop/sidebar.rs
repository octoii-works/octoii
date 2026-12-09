//! Desktop sidebar and workspace stage.
//! Slim frameless sidebar + Rex frame-in-frame unrestricted multi-pane workspace stage.

use std::sync::Arc;

use octara::prelude::*;
use octara_native::{context_menu, popup_menu};
use octoii_core::SessionId;
use octoii_host::app::{AppHost, overview::OverviewState};

use crate::{
    commands,
    design::{metrics::DesktopMetrics, primitives::chrome_icon_button, symbols, theme::tokens},
    overview,
    workspace::{
        PaneContent, SplitAxis, TabId,
        pane::{render_leaf_pane, render_split_node, structure_key},
    },
};

use super::ShellState;

#[ui]
pub(super) fn regular_shell(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
    vibrant: ReadSignal<bool>,
) -> El {
    let selected =
        build.memo(move |read| read.with(shell.layout, |l| l.active().focused_session()));
    let sidebar = desktop_sidebar(
        build,
        host.clone(),
        overview_state,
        shell,
        selected,
        vibrant,
    );
    let stage = desktop_workspace_stage(build, host, overview_state, shell);

    hstack()
        .test_id("desktop-shell")
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .background(tokens::GROUPED_CANVAS)
        .child(sidebar.visible_when(shell.sidebar_open))
        .child(stage)
}

#[ui]
fn desktop_sidebar(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
    selected: ReadSignal<Option<SessionId>>,
    vibrant: ReadSignal<bool>,
) -> El {
    let metrics = DesktopMetrics::DEFAULT;
    let chrome = build.window_chrome();
    let focused_active = move |read: &mut ReadCx<'_>| read.get(shell.controls.focused_only);
    let filter_active = move |read: &mut ReadCx<'_>| shell.controls.has_active_filter(read);

    // Quick-create session in default workspace on `+`
    let created = build.signal(None::<SessionId>);
    build.watch(
        move |read| read.get(created),
        move |write, id, _| {
            if let Some(session_id) = *id {
                write.set(created, None);
                shell.open_session(write, session_id);
            }
        },
    );
    let create_host = host.clone();

    let sidebar_top = hstack()
        .test_id("desktop-sidebar-header")
        .window_drag_region(true)
        .fill_width()
        .height(metrics.sidebar_top_height)
        .shrink(0.0)
        .align(Align::Center)
        .spacing(4.0)
        .padding(Edges::from([
            Some(Length::Px(metrics.stage_edge_inset)),
            Some(Length::Px(metrics.sidebar_horizontal_pad)),
            Some(Length::Px(0.0)),
            Some(Length::Px(metrics.sidebar_horizontal_pad)),
        ]))
        .style_with(move |read, style| {
            let chrome = read.get(chrome);
            if chrome.traffic_light_rect.is_some() {
                style.padding_start(78.0_f32.max(chrome.leading_inset + 10.0))
            } else {
                style
            }
        })
        .child(chrome_icon_button(
            symbols::sidebar(),
            "Toggle sidebar",
            "desktop-toggle-sidebar",
            |_| false,
            move |w| {
                let open = w.get(shell.sidebar_open);
                w.set(shell.sidebar_open, !open);
            },
        ))
        .child(hstack().grow(1.0).decorative())
        .child(chrome_icon_button(
            symbols::eye(),
            "Focused sessions",
            "desktop-focus-toggle",
            focused_active,
            move |w| {
                let next = !w.get(shell.controls.focused_only);
                w.set(shell.controls.focused_only, next);
            },
        ))
        .child(chrome_icon_button(
            symbols::search(),
            "Quick switcher (⌘K)",
            "workspace-quick-switch",
            |_| false,
            move |w| w.request_command(commands::QUICK_SWITCH),
        ))
        .child(chrome_icon_button(
            symbols::plus(),
            "New session",
            "sidebar-new-session",
            |_| false,
            move |w| {
                let Some(workspace) =
                    w.read(|r| r.with(overview_state, overview::default_workspace))
                else {
                    return;
                };
                let host = create_host.clone();
                w.spawn("create session", move |task| async move {
                    if let Ok(record) = host.create_session(workspace, "New session".into()).await {
                        let _ = task.write(|w| w.set(created, Some(record.id)));
                    }
                });
            },
        ));

    let sidebar_bottom = hstack()
        .fill_width()
        .height(metrics.sidebar_bottom_height)
        .shrink(0.0)
        .padding(Edges::from([
            Some(Length::Px(2.0)),
            Some(Length::Px(metrics.sidebar_horizontal_pad)),
            Some(Length::Px(metrics.sidebar_bottom_inset)),
            Some(Length::Px(metrics.sidebar_horizontal_pad)),
        ]))
        .spacing(4.0)
        .align(Align::Center)
        .child(chrome_icon_button(
            symbols::filter_lines(),
            "Grouping and filters",
            "overview-group-toggle",
            filter_active,
            move |w| {
                let open = !w.get(shell.filter_menu_open);
                w.set(shell.filter_menu_open, open);
            },
        ))
        .child(
            popup_menu(
                shell.filter_menu_open,
                move |read| overview::filter_menu(read, shell.controls),
                Point::new(12.0, 560.0),
            )
            .test_id("overview-filter-menu")
            .build(build),
        )
        .child(hstack().grow(1.0).decorative())
        .child(chrome_icon_button(
            symbols::theme_contrast(),
            "Switch theme",
            "desktop-theme-toggle",
            |_| false,
            move |w| {
                let next = w.get(shell.theme_mode).cycle();
                w.set(shell.theme_mode, next);
            },
        ))
        .child(chrome_icon_button(
            symbols::gear(),
            "Settings",
            "desktop-settings-button",
            |_| false,
            move |w| w.set(shell.settings_open, true),
        ));

    let list_view = desktop_sessions(build, overview_state, host, shell, selected);

    vstack()
        .test_id("desktop-sidebar")
        .semantic_role(SemanticRole::Region)
        .label("Sessions sidebar")
        .width(metrics.sidebar_width)
        .shrink(0.0)
        .fill_height()
        .min_height(0.0)
        .style_with(move |read, style| {
            if read.get(vibrant) {
                style
                    .background(Color::TRANSPARENT)
                    .surface_material(SurfaceMaterial::Sidebar)
            } else {
                style.background(tokens::GROUPED_CANVAS)
            }
        })
        .child(sidebar_top)
        .child(
            vstack()
                .grow(1.0)
                .basis(0.0)
                .min_width(0.0)
                .min_height(0.0)
                .child(list_view)
                .child(sidebar_bottom),
        )
}

#[derive(Clone, PartialEq)]
struct TabRow {
    id: TabId,
    title: String,
    active: bool,
    panes: usize,
}

#[ui]
fn desktop_workspace_stage(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
) -> El {
    let metrics = DesktopMetrics::DEFAULT;
    let chrome = build.window_chrome();
    let focused_active = move |read: &mut ReadCx<'_>| read.get(shell.controls.focused_only);
    let show_top_bar = build.memo(move |read| {
        !read.get(shell.sidebar_open) || read.with(shell.layout, |l| l.tabs.len() > 1)
    });

    let tabs = build.derive_list(move |read| {
        let ov = read.get(overview_state);
        read.with(shell.layout, |layout| {
            layout
                .tabs
                .iter()
                .enumerate()
                .map(|(index, tab)| {
                    let title = tab
                        .focused_session()
                        .and_then(|id| ov.sessions.get(&id))
                        .map_or_else(
                            || format!("Tab {}", index + 1),
                            |session| session.title.clone(),
                        );
                    (
                        tab.id.to_string(),
                        TabRow {
                            id: tab.id,
                            title,
                            active: index == layout.active_tab,
                            panes: tab.pane_count(),
                        },
                    )
                })
                .collect::<Vec<_>>()
        })
    });

    // Rex-style chrome strip — ONLY shown when sidebar is collapsed OR multiple tabs exist.
    let top_bar = hstack()
        .test_id("desktop-workspace-toolbar")
        .window_drag_region(true)
        .fill_width()
        .height(40.0)
        .shrink(0.0)
        .padding(Edges::horizontal(10.0))
        .spacing(6.0)
        .align(Align::Center)
        .visible_when(show_top_bar)
        .style_with(move |read, style| {
            let chrome = read.get(chrome);
            if chrome.traffic_light_rect.is_some() && !read.get(shell.sidebar_open) {
                style.padding_start(78.0_f32.max(chrome.leading_inset + 10.0))
            } else {
                style
            }
        })
        .child(
            chrome_icon_button(
                symbols::sidebar(),
                "Show sidebar",
                "desktop-show-sidebar",
                |_| false,
                move |w| w.set(shell.sidebar_open, true),
            )
            .visible_when(move |r: &mut ReadCx<'_>| !r.get(shell.sidebar_open)),
        )
        .child(
            hstack()
                .spacing(4.0)
                .align(Align::Center)
                .grow(1.0)
                .min_width(0.0)
                .child(each(tabs, move |build, key, row| {
                    tab_pill(build, key.as_str(), row, shell)
                })),
        )
        .child(chrome_icon_button(
            symbols::eye(),
            "Focused sessions",
            "toolbar-focus-toggle",
            focused_active,
            move |w| {
                let next = !w.get(shell.controls.focused_only);
                w.set(shell.controls.focused_only, next);
            },
        ))
        .child(chrome_icon_button(
            symbols::search(),
            "Command palette (⌘K)",
            "toolbar-quick-switch",
            |_| false,
            move |w| w.request_command(commands::QUICK_SWITCH),
        ))
        .child(chrome_icon_button(
            symbols::plus(),
            "New tab",
            "workspace-new-tab",
            |_| false,
            move |w| {
                w.update(shell.layout, |l| {
                    let seed = l.active().focused_content();
                    l.new_tab(seed);
                });
            },
        ));

    let tree_key = build.memo(move |read| {
        read.with(shell.layout, |l| {
            let tab = l.active();
            format!("{}:{:?}:{}", tab.id, tab.zoomed, structure_key(&tab.root))
        })
    });

    let split_stage = keyed(
        move |read| read.get(tree_key),
        move |build, _| {
            let (root_node, zoomed) = build.read(|read| {
                read.with(shell.layout, |l| {
                    let tab = l.active();
                    (tab.root.clone(), tab.zoomed)
                })
            });
            if let Some(zoom_id) = zoomed {
                render_leaf_pane(build, host.clone(), overview_state, shell, zoom_id, true)
            } else {
                render_split_node(build, host.clone(), overview_state, shell, &root_node)
            }
        },
    );

    vstack()
        .test_id("desktop-workspace-stage")
        .grow(1.0)
        .basis(0.0)
        .min_width(0.0)
        .min_height(0.0)
        .child(top_bar)
        .child(
            vstack()
                .grow(1.0)
                .basis(0.0)
                .min_width(0.0)
                .min_height(0.0)
                .style_with(move |read, style| {
                    let edge = metrics.stage_edge_inset;
                    let top = if read.get(show_top_bar) { 2.0 } else { edge };
                    let left = if read.get(shell.sidebar_open) {
                        0.0
                    } else {
                        edge
                    };
                    style.padding(Edges::from([
                        Some(Length::Px(top)),
                        Some(Length::Px(edge)),
                        Some(Length::Px(edge)),
                        Some(Length::Px(left)),
                    ]))
                })
                .child(split_stage),
        )
}

fn tab_pill(build: &mut BuildCx<'_>, key: &str, row: RowSignal<TabRow>, shell: ShellState) -> El {
    let initial = build.read(|r| r.try_get(row));
    let tab_id = initial.as_ref().map_or(TabId(0), |r| r.id);
    let active = move |r: &mut ReadCx<'_>| r.try_get(row).is_some_and(|r| r.active);
    let title = move |r: &mut ReadCx<'_>| {
        r.try_get(row).map_or_else(String::new, |r| {
            if r.panes > 1 {
                format!("{} ({})", r.title, r.panes)
            } else {
                r.title
            }
        })
    };
    hstack()
        .test_id(key)
        .semantic_role(SemanticRole::Tab)
        .label(title)
        .selected(active)
        .height(26.0)
        .padding(Edges::horizontal(10.0))
        .corner_radius(13.0)
        .spacing(6.0)
        .align(Align::Center)
        .cursor(CursorStyle::PointingHand)
        .style_with(move |r, style| {
            if active(r) {
                style
                    .background(ColorToken::FillSelected)
                    .border(0.5)
                    .border_color(tokens::PANE_BORDER_FOCUSED)
            } else {
                style.background(Color::TRANSPARENT)
            }
        })
        .on_tap(move |w| {
            w.update(shell.layout, |l| {
                l.select_tab(tab_id);
            });
        })
        .child(
            text(title)
                .font(Font::Caption)
                .font_weight(500)
                .foreground(ColorToken::Label)
                .line_limit(1),
        )
        .child(
            icon(symbols::close())
                .size(10.0)
                .foreground(ColorToken::LabelTertiary)
                .cursor(CursorStyle::PointingHand)
                .on_tap(move |w| {
                    w.update(shell.layout, |l| l.close_tab(tab_id));
                }),
        )
}

use crate::overview::{OVERVIEW_LIST_ID, row_subtitle};
use octoii_host::app::overview::{SessionRow, project_overview};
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
pub(super) fn desktop_sessions(
    build: &mut BuildCx<'_>,
    overview_state: ReadSignal<OverviewState>,
    host: Arc<AppHost>,
    shell: ShellState,
    selected_session: ReadSignal<Option<SessionId>>,
) -> El {
    let controls = shell.controls;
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
                        Some(SidebarItem::Row { id, .. }) => session_row(
                            build,
                            key.as_str(),
                            item,
                            id,
                            selected_session,
                            shell,
                            host.clone(),
                            overview_state,
                        ),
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

#[allow(clippy::too_many_arguments)]
fn session_row(
    build: &mut BuildCx<'_>,
    key: &str,
    item: RowSignal<SidebarItem>,
    id: SessionId,
    selected_session: ReadSignal<Option<SessionId>>,
    shell: ShellState,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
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
    let pin = format!("sidebar.pin.{id}");
    let split_h = format!("sidebar.split-h.{id}");
    let split_v = format!("sidebar.split-v.{id}");
    let pinned = move |read: &mut ReadCx<'_>| {
        read.with(overview_state, |state| {
            state.local.pinned_sessions.contains(&id)
        })
    };
    let row = hstack()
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
        .for_state(octara::State::HOVER, |p| {
            p.background(ColorToken::FillHover)
        })
        .on_tap(move |w| shell.open_session(w, id))
        .on_command(pin.clone(), move |w| {
            let is_pinned = w.read(pinned);
            let _ = host.overview().set_pinned(id, !is_pinned);
        })
        .on_command(split_h.clone(), move |w| {
            w.update(shell.layout, |layout| {
                layout.split_focused(
                    SplitAxis::Horizontal,
                    Some(PaneContent::Thread {
                        session: id,
                        focus_proc: None,
                    }),
                );
            });
        })
        .on_command(split_v.clone(), move |w| {
            w.update(shell.layout, |layout| {
                layout.split_focused(
                    SplitAxis::Vertical,
                    Some(PaneContent::Thread {
                        session: id,
                        focus_proc: None,
                    }),
                );
            });
        })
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
        );
    context_menu(build, row, move |read| {
        let item = |id: &str, label: &str| MenuItem::Action {
            id: id.into(),
            label: label.into(),
            enabled: true,
            checked: None,
            shortcut: None,
            icon: None,
            role: Default::default(),
            subtitle: None,
        };
        Menu {
            name: "Session".into(),
            items: vec![
                item(
                    &pin,
                    if pinned(read) {
                        "Unpin Session"
                    } else {
                        "Pin Session"
                    },
                ),
                item(&split_h, "Open in Split Right"),
                item(&split_v, "Open in Split Down"),
            ],
        }
    })
}
