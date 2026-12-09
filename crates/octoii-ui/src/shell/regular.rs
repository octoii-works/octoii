//! Two-column Regular shell (macOS Desktop, iPhone Duo Unfolded Landscape, iPad):
//! Slim frameless sidebar + Rex frame-in-frame unrestricted multi-pane workspace stage.

use std::sync::Arc;

use octara::prelude::*;
use octara_native::popup_menu;
use octoii_core::SessionId;
use octoii_host::app::{AppHost, overview::OverviewState};

use crate::{
    commands,
    design::{metrics::SurfaceMetrics, primitives::chrome_icon_button, symbols, theme::tokens},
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
    resolved_scheme: ReadSignal<ColorScheme>,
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
        resolved_scheme,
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
    resolved_scheme: ReadSignal<ColorScheme>,
    vibrant: ReadSignal<bool>,
) -> El {
    let metrics = SurfaceMetrics::from_build(build);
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
                shell.open_session(write, false, session_id);
            }
        },
    );
    let create_host = host.clone();

    let sidebar_top = hstack()
        .test_id("desktop-sidebar-header")
        .window_drag_region(!metrics.is_ios())
        .fill_width()
        .height(metrics.sidebar_top_height)
        .shrink(0.0)
        .align(Align::Center)
        .spacing(4.0)
        .padding(Edges::from([
            Some(Length::Px(metrics.sidebar_top_inset)),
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

    let list_view = overview::session_list(
        build,
        host,
        overview_state,
        shell.controls,
        selected,
        resolved_scheme,
        false,
        move |write, id| shell.open_session(write, false, id),
        move |write, id, horizontal| {
            let axis = if horizontal {
                SplitAxis::Horizontal
            } else {
                SplitAxis::Vertical
            };
            write.update(shell.layout, |l| {
                l.split_focused(
                    axis,
                    Some(PaneContent::Thread {
                        session: id,
                        focus_proc: None,
                    }),
                );
            });
        },
    );

    vstack()
        .test_id("desktop-sidebar")
        .semantic_role(SemanticRole::Region)
        .label("Sessions sidebar")
        .width(metrics.sidebar_width)
        .shrink(0.0)
        .fill_height()
        .min_height(0.0)
        .style_with(move |read, style| {
            if !metrics.is_ios() && read.get(vibrant) {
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
    let metrics = SurfaceMetrics::from_build(build);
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
        .window_drag_region(!metrics.is_ios())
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
