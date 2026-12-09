//! Adaptive Quiet Instrument v1 shell:
//! - `Compact` (iPhone): single Home grouped list + bottom 3-piece Liquid Glass dock -> Session push.
//! - `Regular` (macOS / iPad): collapsible frosted sidebar + unrestricted Ghostty/Rex splits + Zoom + Tabs + `⌘K`.

use std::{fmt, sync::Arc};

use octara::prelude::*;
use octara_ui::{button, icon_button};
use octoii_core::SessionId;
use octoii_host::app::{
    AppHost, ConnectivityState,
    overview::{OverviewGroup, OverviewQuery, OverviewState, project_overview},
};

use crate::{
    bridge::watch_signal,
    overlays::{quick_switcher_overlay, settings_overlay},
    overview::{self, OverviewControls},
    pane::{render_leaf_pane, render_split_node, session_pane_body, structure_key},
    symbols,
    theme::{ThemeMode, apply_quiet_instrument, tokens},
    workspace::{PaneContent, SplitAxis, TabId, WorkspaceLayout},
};

const SESSION_DEEP_LINK: &str = "octoii://session/";
const SIDEBAR_FILTER_ID: &str = "octoii-sidebar-filter";
const COMPACT_FILTER_ID: &str = "octoii-compact-filter";
pub(crate) const QUICK_SWITCH_ID: &str = "octoii-quick-switch";

#[derive(Clone, Copy, PartialEq)]
enum CompactRoute {
    Home,
    Session(SessionId),
}

impl fmt::Display for CompactRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Home => f.write_str("home"),
            Self::Session(id) => write!(f, "session/{id}"),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ShellState {
    pub theme_mode: Signal<ThemeMode>,
    pub controls: OverviewControls,
    compact_route: Signal<CompactRoute>,
    pub sidebar_open: Signal<bool>,
    pub layout: Signal<WorkspaceLayout>,
    pub quick_switch_open: Signal<bool>,
    pub quick_switch_query: Signal<String>,
    pub settings_open: Signal<bool>,
}

impl ShellState {
    fn new(build: &mut BuildCx<'_>, initial_theme: ThemeMode) -> Self {
        Self {
            theme_mode: build.signal(initial_theme),
            controls: OverviewControls::new(build),
            compact_route: build.signal(CompactRoute::Home),
            sidebar_open: build.signal(true),
            layout: build.signal(WorkspaceLayout::default()),
            quick_switch_open: build.signal(false),
            quick_switch_query: build.signal(String::new()),
            settings_open: build.signal(false),
        }
    }

    pub(crate) fn open_session(self, write: &mut WriteCx<'_>, compact: bool, id: SessionId) {
        if compact {
            write.set(self.compact_route, CompactRoute::Session(id));
        } else {
            write.update(self.layout, |layout| layout.open_session_in_focused(id));
        }
        write.set(self.quick_switch_open, false);
        write.set(self.quick_switch_query, String::new());
    }
}

#[ui]
pub(super) fn root(build: &mut BuildCx<'_>, host: Arc<AppHost>, initial_theme: ThemeMode) -> El {
    let shell = ShellState::new(build, initial_theme);

    let env = build.env();
    let overview_state = watch_signal(build, host.overview().subscribe());
    let is_compact = build.memo(move |read| read.get(env.size_class) == SizeClass::Compact);
    let vibrant = build.memo(move |read| {
        read.get(env.host_capabilities).surface_materials && !read.get(env.reduce_transparency)
    });

    register_shortcuts(build);
    let link_compact = is_compact;
    build.on_open_url(move |write, url| {
        let Some(raw) = url.as_str().strip_prefix(SESSION_DEEP_LINK) else {
            return false;
        };
        let Some(id) = raw
            .split('/')
            .next()
            .and_then(|s| s.parse::<SessionId>().ok())
        else {
            return false;
        };
        let compact = write.get(link_compact);
        shell.open_session(write, compact, id);
        true
    });

    // Auto-select the first available session in Regular mode when the focused pane is empty.
    build.watch(
        move |read| {
            if read.get(is_compact) {
                return None;
            }
            if read.with(shell.layout, |l| {
                l.active().focused_content() != PaneContent::Empty
            }) {
                return None;
            }
            read.with(overview_state, |state| {
                project_overview(state, &OverviewQuery::default())
                    .into_iter()
                    .find_map(first_session_in_group)
            })
        },
        move |write, first, _| {
            if let Some(id) = *first {
                write.update(shell.layout, |layout| {
                    if layout.active().focused_content() == PaneContent::Empty {
                        layout.open_session_in_focused(id);
                    }
                });
            }
        },
    );

    let viewport = build.viewport();
    let root_host = host.clone();
    let overlay_host = host.clone();
    let quick_host = host.clone();

    zstack()
        .test_id("octoii-root")
        .relative()
        .fill()
        .theme_with(move |read, theme| {
            let system = read.get(env.color_scheme);
            let scheme = read.get(shell.theme_mode).resolve(system);
            apply_quiet_instrument(theme, scheme);
        })
        .background(move |read: &mut ReadCx<'_>| -> ColorValue {
            if read.get(is_compact) {
                tokens::GROUPED_CANVAS.into()
            } else if read.get(vibrant) {
                Color::TRANSPARENT.into()
            } else {
                ColorToken::Canvas.into()
            }
        })
        .foreground(ColorToken::Label)
        .style_with(move |read, style| {
            let vp = read.get(viewport);
            let visible = vp.visible_bounds();
            style.padding(Edges::from([
                Some(Length::Px(visible.y)),
                Some(Length::Px((vp.size.width - visible.right()).max(0.0))),
                Some(Length::Px(
                    (vp.unobscured_size().height - visible.bottom()).max(0.0),
                )),
                Some(Length::Px(visible.x)),
            ]))
        })
        .on_command("octoii.toggle-sidebar", move |w| {
            let open = w.get(shell.sidebar_open);
            w.set(shell.sidebar_open, !open);
        })
        .on_command("octoii.split-horizontal", move |w| {
            w.update(shell.layout, |l| {
                l.split_focused(SplitAxis::Horizontal, None);
            });
        })
        .on_command("octoii.split-vertical", move |w| {
            w.update(shell.layout, |l| {
                l.split_focused(SplitAxis::Vertical, None);
            });
        })
        .on_command("octoii.toggle-zoom", move |w| {
            w.update(shell.layout, WorkspaceLayout::toggle_zoom);
        })
        .on_command("octoii.new-tab", move |w| {
            w.update(shell.layout, |l| {
                let seed = l.active().focused_content();
                l.new_tab(seed);
            });
        })
        .on_command("octoii.close-pane", move |w| {
            w.update(shell.layout, |l| {
                let focused = l.active().focused;
                l.close_pane(focused);
            });
        })
        .on_command("octoii.quick-switch", move |w| {
            let open = !w.get(shell.quick_switch_open);
            w.set(shell.quick_switch_open, open);
            if open {
                w.focus(QUICK_SWITCH_ID);
            }
        })
        .on_command("octoii.settings", move |w| {
            let open = !w.get(shell.settings_open);
            w.set(shell.settings_open, open);
        })
        .on_command("navigation.back", move |w| {
            if w.get(shell.quick_switch_open) {
                w.set(shell.quick_switch_open, false);
            } else if w.get(shell.settings_open) {
                w.set(shell.settings_open, false);
            } else if w.get(is_compact) {
                w.set(shell.compact_route, CompactRoute::Home);
            }
        })
        .on_key(move |w, key| {
            if key.key == Key::Escape {
                if w.get(shell.quick_switch_open) {
                    w.set(shell.quick_switch_open, false);
                    return true;
                }
                if w.get(shell.settings_open) {
                    w.set(shell.settings_open, false);
                    return true;
                }
                if w.get(is_compact) && w.get(shell.compact_route) != CompactRoute::Home {
                    w.set(shell.compact_route, CompactRoute::Home);
                    return true;
                }
            }
            false
        })
        .child(keyed(
            move |read| read.get(is_compact),
            move |build, &compact| {
                if compact {
                    compact_shell(build, root_host.clone(), overview_state, shell)
                } else {
                    regular_shell(build, root_host.clone(), overview_state, shell, vibrant)
                }
            },
        ))
        .child(show(
            move |read| read.get(shell.quick_switch_open),
            move |build| {
                quick_switcher_overlay(build, quick_host.clone(), overview_state, shell, is_compact)
            },
        ))
        .child(show(
            move |read| read.get(shell.settings_open),
            move |build| settings_overlay(build, overlay_host.clone(), shell),
        ))
}

fn first_session_in_group(group: OverviewGroup) -> Option<SessionId> {
    if let Some(row) = group.sessions.into_iter().next() {
        return Some(row.session.id);
    }
    group.children.into_iter().find_map(first_session_in_group)
}

fn register_shortcuts(build: &mut BuildCx<'_>) {
    const CHORDS: &[(&str, &str)] = &[
        ("mod+\\", "octoii.toggle-sidebar"),
        ("mod+d", "octoii.split-horizontal"),
        ("mod+shift+d", "octoii.split-vertical"),
        ("mod+shift+enter", "octoii.toggle-zoom"),
        ("mod+t", "octoii.new-tab"),
        ("mod+w", "octoii.close-pane"),
        ("mod+k", "octoii.quick-switch"),
        ("mod+,", "octoii.settings"),
    ];
    for &(chord, command) in CHORDS {
        if let Ok(parsed) = chord.parse() {
            build.on_chord(parsed, move |w| w.request_command(command));
        }
    }
}

#[ui]
fn compact_shell(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
) -> El {
    let selected = build.memo(move |read| match read.get(shell.compact_route) {
        CompactRoute::Home => None,
        CompactRoute::Session(id) => Some(id),
    });

    vstack().fill().min_width(0.0).min_height(0.0).child(keyed(
        move |read| read.get(shell.compact_route),
        move |build, route| match *route {
            CompactRoute::Home => {
                compact_home(build, host.clone(), overview_state, shell, selected)
            }
            CompactRoute::Session(id) => compact_session_detail(build, host.clone(), shell, id),
        },
    ))
}

#[ui]
fn compact_home(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
    selected: ReadSignal<Option<SessionId>>,
) -> El {
    let list = overview::list_body(
        build,
        host,
        overview_state,
        shell.controls,
        selected,
        true,
        move |write, id| write.set(shell.compact_route, CompactRoute::Session(id)),
    );

    vstack()
        .test_id("compact-home")
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .background(tokens::GROUPED_CANVAS)
        .child(show(
            move |read| read.get(shell.controls.show_filter_bar),
            move |build| overview::filter_strip(build, shell.controls, COMPACT_FILTER_ID),
        ))
        .child(
            zstack()
                .grow(1.0)
                .basis(0.0)
                .min_width(0.0)
                .min_height(0.0)
                .child(list)
                .child(vstack().fill().distribute(Distribute::End).child(
                    overview::compact_bottom_dock(build, shell.controls, move |write| {
                        write.set(shell.settings_open, true)
                    }),
                )),
        )
}

#[ui]
fn compact_session_detail(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    shell: ShellState,
    id: SessionId,
) -> El {
    let handle = host.session(id);
    let session_state = watch_signal(build, handle.subscribe());
    build.on_cleanup(move |_| drop(handle));

    let header = hstack()
        .test_id("compact-session-header")
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(8.0)),
            Some(Length::Px(16.0)),
            Some(Length::Px(8.0)),
            Some(Length::Px(16.0)),
        ]))
        .spacing(12.0)
        .align(Align::Center)
        .child(
            hstack()
                .test_id("back-to-sessions")
                .semantic_role(SemanticRole::Button)
                .label("Back to sessions")
                .width(36.0)
                .height(36.0)
                .corner_radius(18.0)
                .background(tokens::GLASS)
                .border(0.5)
                .border_color(tokens::GLASS_RIM)
                .align(Align::Center)
                .distribute(Distribute::Center)
                .cursor(CursorStyle::PointingHand)
                .on_tap(move |write| write.set(shell.compact_route, CompactRoute::Home))
                .child(
                    icon(symbols::chevron_left())
                        .size(16.0)
                        .foreground(ColorToken::Label)
                        .decorative(),
                ),
        )
        .child(
            vstack()
                .grow(1.0)
                .min_width(0.0)
                .align(Align::Center)
                .spacing(1.0)
                .child(
                    text(move |read: &mut ReadCx<'_>| {
                        read.get(session_state)
                            .session
                            .map_or_else(|| "Session".into(), |s| s.title)
                    })
                    .test_id("session-title")
                    .semantic_role(SemanticRole::Heading)
                    .font(Font::Subheadline)
                    .font_weight(600)
                    .foreground(ColorToken::Label)
                    .line_limit(1)
                    .text_overflow(TextOverflow::Ellipsis),
                )
                .child(
                    text(move |read: &mut ReadCx<'_>| {
                        format!("{} Procs", read.get(session_state).procs.len())
                    })
                    .font(Font::Caption)
                    .font_size(11.0)
                    .foreground(ColorToken::LabelSecondary)
                    .line_limit(1),
                ),
        )
        .child(hstack().width(36.0).height(36.0).decorative());

    vstack()
        .test_id("compact-session-detail")
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .background(ColorToken::Canvas)
        .child(header)
        .child(session_pane_body(build, host, id, session_state, None))
}

#[ui]
fn regular_shell(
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
        .child(sidebar.visible_when(shell.sidebar_open))
        .child(
            hstack()
                .width(hairline())
                .fill_height()
                .background(ColorToken::Separator)
                .visible_when(shell.sidebar_open)
                .decorative(),
        )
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
    let chrome = build.window_chrome();
    let focused_active = move |read: &mut ReadCx<'_>| read.get(shell.controls.focused_only);

    let header = hstack()
        .test_id("desktop-sidebar-header")
        .window_drag_region(true)
        .fill_width()
        .min_height(46.0)
        .shrink(0.0)
        .align(Align::Center)
        .spacing(4.0)
        .padding(Edges::horizontal(10.0))
        .style_with(move |read, style| {
            let chrome = read.get(chrome);
            if chrome.traffic_light_rect.is_some() {
                style.padding_start(78.0_f32.max(chrome.leading_inset + 12.0))
            } else {
                style
            }
        })
        .child(
            text("Octoii")
                .font(Font::Subheadline)
                .font_weight(600)
                .foreground(ColorToken::Label)
                .semantic_role(SemanticRole::Heading)
                .level(1)
                .grow(1.0)
                .min_width(0.0),
        )
        .child(
            icon_button(symbols::eye())
                .label("Focused sessions")
                .tooltip("Toggle Focused filter")
                .test_id("desktop-focus-toggle")
                .on_tap(move |w| {
                    let next = !w.get(shell.controls.focused_only);
                    w.set(shell.controls.focused_only, next);
                })
                .build()
                .selected(focused_active)
                .for_state(octara::State::SELECTED, |p| {
                    p.background(ColorToken::Accent)
                        .foreground(ColorToken::OnAccent)
                }),
        )
        .child(
            icon_button(symbols::theme_contrast())
                .label("Switch theme")
                .tooltip("Cycle Auto / Light / Dark")
                .test_id("desktop-theme-toggle")
                .on_tap(move |w| {
                    let next = w.get(shell.theme_mode).cycle();
                    w.set(shell.theme_mode, next);
                }),
        )
        .child(
            icon_button(symbols::gear())
                .label("Settings")
                .tooltip("Settings (⌘,)")
                .test_id("desktop-settings-button")
                .on_tap(move |w| w.set(shell.settings_open, true)),
        );

    let connectivity_footer = hstack()
        .padding(Edges::from([
            Some(Length::Px(6.0)),
            Some(Length::Px(12.0)),
            Some(Length::Px(8.0)),
            Some(Length::Px(12.0)),
        ]))
        .spacing(6.0)
        .align(Align::Center)
        .child(
            hstack()
                .width(6.0)
                .height(6.0)
                .corner_radius(3.0)
                .style_with(move |read, style| {
                    match read.with(overview_state, |s| s.connectivity) {
                        ConnectivityState::Live => style.background(ColorToken::Success),
                        ConnectivityState::SyncedOffline => style.background(ColorToken::Warning),
                        ConnectivityState::Degraded { .. } => {
                            style.background(ColorToken::LabelTertiary)
                        }
                    }
                })
                .decorative(),
        )
        .child(
            text(move |read: &mut ReadCx<'_>| {
                let state = read.get(overview_state);
                let host_count = state.hosts.len();
                match state.connectivity {
                    ConnectivityState::Live => {
                        format!(
                            "Live · {host_count} {}",
                            if host_count == 1 { "host" } else { "hosts" }
                        )
                    }
                    ConnectivityState::SyncedOffline => "Offline · Synced snapshot".into(),
                    ConnectivityState::Degraded { .. } => "Reconnecting…".into(),
                }
            })
            .font(Font::Caption)
            .font_size(11.0)
            .foreground(ColorToken::LabelSecondary)
            .grow(1.0)
            .min_width(0.0),
        )
        .child(
            text(move |read: &mut ReadCx<'_>| read.get(shell.theme_mode).label())
                .font(Font::Caption)
                .font_size(11.0)
                .foreground(ColorToken::LabelTertiary),
        );

    vstack()
        .test_id("desktop-sidebar")
        .semantic_role(SemanticRole::Region)
        .label("Sessions sidebar")
        .width(272.0)
        .shrink(0.0)
        .fill_height()
        .min_height(0.0)
        .style_with(move |read, style| {
            if read.get(vibrant) {
                style.surface_material(SurfaceMaterial::Sidebar)
            } else {
                style.background(tokens::GROUPED_CANVAS)
            }
        })
        .child(header)
        .child(overview::filter_strip(
            build,
            shell.controls,
            SIDEBAR_FILTER_ID,
        ))
        .child(
            overview::list_body(
                build,
                host,
                overview_state,
                shell.controls,
                selected,
                false,
                move |write, id| shell.open_session(write, false, id),
            )
            .grow(1.0)
            .basis(0.0),
        )
        .child(connectivity_footer)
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
    let chrome = build.window_chrome();
    let is_zoomed =
        build.memo(move |read| read.with(shell.layout, |l| l.active().zoomed.is_some()));
    let pane_count = build.memo(move |read| read.with(shell.layout, |l| l.active().pane_count()));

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

    let top_bar = hstack()
        .test_id("desktop-workspace-toolbar")
        .window_drag_region(true)
        .fill_width()
        .min_height(46.0)
        .shrink(0.0)
        .padding(Edges::horizontal(12.0))
        .spacing(6.0)
        .align(Align::Center)
        .style_with(move |read, style| {
            let chrome = read.get(chrome);
            if chrome.traffic_light_rect.is_some() && !read.get(shell.sidebar_open) {
                style.padding_start(78.0_f32.max(chrome.leading_inset + 12.0))
            } else {
                style
            }
        })
        .child(
            icon_button(symbols::sidebar())
                .label("Toggle sidebar")
                .tooltip("Toggle sidebar (⌘\\)")
                .test_id("desktop-toggle-sidebar")
                .on_tap(move |w| {
                    let open = w.get(shell.sidebar_open);
                    w.set(shell.sidebar_open, !open);
                }),
        )
        .child(
            hstack()
                .spacing(4.0)
                .align(Align::Center)
                .grow(1.0)
                .min_width(0.0)
                .child(each(tabs, move |build, key, row| {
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
                        .test_id(key.as_str())
                        .semantic_role(SemanticRole::Tab)
                        .label(title)
                        .selected(active)
                        .padding(Edges::from([
                            Some(Length::Px(4.0)),
                            Some(Length::Px(10.0)),
                            Some(Length::Px(4.0)),
                            Some(Length::Px(10.0)),
                        ]))
                        .corner_radius(8.0)
                        .spacing(6.0)
                        .align(Align::Center)
                        .cursor(CursorStyle::PointingHand)
                        .style_with(move |r, style| {
                            if active(r) {
                                style.background(ColorToken::Recessed)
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
                                .size(11.0)
                                .foreground(ColorToken::LabelTertiary)
                                .cursor(CursorStyle::PointingHand)
                                .on_tap(move |w| {
                                    w.update(shell.layout, |l| l.close_tab(tab_id));
                                }),
                        )
                }))
                .child(
                    icon_button(symbols::plus())
                        .label("New tab")
                        .tooltip("New tab (⌘T)")
                        .test_id("workspace-new-tab")
                        .on_tap(move |w| {
                            w.update(shell.layout, |l| {
                                let seed = l.active().focused_content();
                                l.new_tab(seed);
                            });
                        }),
                ),
        )
        .child(
            button("⌘K")
                .ghost()
                .haptic(None)
                .test_id("workspace-quick-switch")
                .on_tap(move |w| w.request_command("octoii.quick-switch"))
                .build(),
        )
        .child(
            icon_button(symbols::split_horizontal())
                .label("Split right")
                .tooltip("Split right (⌘D)")
                .test_id("workspace-split-horizontal")
                .on_tap(move |w| {
                    w.update(shell.layout, |l| {
                        l.split_focused(SplitAxis::Horizontal, None);
                    });
                }),
        )
        .child(
            icon_button(symbols::split_vertical())
                .label("Split down")
                .tooltip("Split down (⌘⇧D)")
                .test_id("workspace-split-vertical")
                .on_tap(move |w| {
                    w.update(shell.layout, |l| {
                        l.split_focused(SplitAxis::Vertical, None);
                    });
                }),
        )
        .child(
            icon_button(symbols::zoom_pane())
                .label("Toggle pane zoom")
                .tooltip("Zoom focused pane (⌘⇧⏎)")
                .test_id("workspace-toggle-zoom")
                .on_tap(move |w| w.update(shell.layout, WorkspaceLayout::toggle_zoom))
                .build()
                .visible_when(move |r: &mut ReadCx<'_>| r.get(pane_count) > 1)
                .selected(is_zoomed)
                .for_state(octara::State::SELECTED, |p| {
                    p.background(ColorToken::Accent)
                        .foreground(ColorToken::OnAccent)
                }),
        );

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
        .background(ColorToken::Canvas)
        .child(top_bar)
        .child(split_stage)
}
