//! Rex-calibrated adaptive native shell:
//! - `Regular` (macOS / iPad): Rex frame-in-frame rounded pane cards on dark/light chrome,
//!   zero redundant top bar when sidebar is open, native `NativeListStyle::Sidebar` + native
//!   `popup_menu` filter/group menu + native `sheet` Settings + `⌘K` palette.
//! - `Compact` (iPhone): native `NativeListStyle::InsetGrouped` Home + bottom 3-piece
//!   floating Liquid Glass dock -> Session push.

use std::{fmt, sync::Arc};

use octara::{
    model::{
        scene::geometry::{FoldState, SurfaceViewport},
        surface::host::capabilities::HostSurfaceKind,
    },
    prelude::*,
};
use octara_native::popup_menu;
use octara_ui::icon_button;
use octoii_core::SessionId;
use octoii_host::app::{
    AppHost,
    overview::{
        GroupBy, OverviewGroup, OverviewQuery, OverviewState, SessionFilterKind, project_overview,
    },
};

use crate::{
    bridge::watch_signal,
    overlays::{quick_switcher_overlay, settings_sheet},
    overview::{self, OverviewControls},
    pane::{render_leaf_pane, render_split_node, session_pane_body, structure_key},
    symbols,
    theme::{ThemeMode, apply_quiet_instrument_for_surface, tokens},
    workspace::{PaneContent, SplitAxis, TabId, WorkspaceLayout},
};

const SESSION_DEEP_LINK: &str = "octoii://session/";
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
    pub filter_menu_open: Signal<bool>,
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
            filter_menu_open: build.signal(false),
        }
    }

    pub(crate) fn open_session(self, write: &mut WriteCx<'_>, compact: bool, id: SessionId) {
        if compact {
            write.set(self.compact_route, CompactRoute::Session(id));
        }
        write.update(self.layout, |layout| layout.open_session_in_focused(id));
        write.set(self.quick_switch_open, false);
        write.set(self.quick_switch_query, String::new());
    }
}

/// Decides whether the shell uses the single-column Compact iPhone layout or the two-column
/// Regular split layout (iPadOS / macOS).
///
/// Follows Apple HIG (iOS 27 / iPadOS) available-space + SizeClass rules rather than device names:
/// - Compact: iPhone 18 (all orientations), iPhone Duo Folded (`466×678`), iPhone Duo Unfolded
///   Portrait (`669×951`), and iPad mini Portrait (`744×1133`) — all share the single-column shell.
/// - Regular (2-column split): iPhone Duo Unfolded Landscape (`951×669`), iPad mini Landscape,
///   and 11"/13" iPad (`width >= 760pt`, `Regular × Regular`).
pub(crate) fn uses_compact_shell(
    surface: HostSurfaceKind,
    viewport: &SurfaceViewport,
    horizontal: SizeClass,
    vertical: SizeClass,
) -> bool {
    if surface == HostSurfaceKind::Ios {
        let folded_closed = viewport
            .fold
            .is_some_and(|fold| fold.state == FoldState::Closed);
        return folded_closed
            || horizontal != SizeClass::Regular
            || vertical != SizeClass::Regular
            || viewport.size.width < 760.0;
    }
    horizontal == SizeClass::Compact
}

#[ui]
pub(super) fn root(build: &mut BuildCx<'_>, host: Arc<AppHost>, initial_theme: ThemeMode) -> El {
    let shell = ShellState::new(build, initial_theme);
    let env = build.env();
    let overview_state = watch_signal(build, host.overview().subscribe());
    let viewport = build.viewport();
    let is_compact = build.memo(move |read| {
        let surface = read.get(env.host_capabilities).surface;
        let vp = read.get(viewport);
        let horizontal = read.get(env.size_class);
        let vertical = read.get(env.vertical_size_class);
        uses_compact_shell(surface, &vp, horizontal, vertical)
    });
    let resolved_scheme = build.memo(move |read| {
        let system = read.get(env.color_scheme);
        read.get(shell.theme_mode).resolve(system)
    });
    let vibrant = build.memo(move |read| {
        read.get(env.host_capabilities).surface_materials && !read.get(env.reduce_transparency)
    });

    register_shortcuts_and_menus(build);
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

    let root_host = host.clone();
    let quick_host = host.clone();
    let settings_host = host.clone();

    zstack()
        .test_id("octoii-root")
        .relative()
        .fill()
        .theme_with(move |read, theme| {
            let system = read.get(env.color_scheme);
            let scheme = read.get(shell.theme_mode).resolve(system);
            let surface = read.get(env.host_capabilities).surface;
            apply_quiet_instrument_for_surface(theme, scheme, surface);
        })
        .background(move |read: &mut ReadCx<'_>| -> ColorValue {
            let is_macos = read.get(env.host_capabilities).surface == HostSurfaceKind::MacOs;
            if is_macos && read.get(vibrant) && !read.get(is_compact) {
                Color::TRANSPARENT.into()
            } else {
                tokens::GROUPED_CANVAS.into()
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
        .on_command("overview.group.host", move |w| {
            w.set(shell.controls.group_by, GroupBy::Host);
        })
        .on_command("overview.group.workspace", move |w| {
            w.set(shell.controls.group_by, GroupBy::Workspace);
        })
        .on_command("overview.status.all", move |w| {
            w.set(shell.controls.status_filter, None);
        })
        .on_command("overview.status.blocked", move |w| {
            w.set(
                shell.controls.status_filter,
                Some(SessionFilterKind::Blocked),
            );
        })
        .on_command("overview.status.running", move |w| {
            w.set(
                shell.controls.status_filter,
                Some(SessionFilterKind::Running),
            );
        })
        .on_command("overview.status.changes", move |w| {
            w.set(
                shell.controls.status_filter,
                Some(SessionFilterKind::HasChanges),
            );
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
                    compact_shell(
                        build,
                        root_host.clone(),
                        overview_state,
                        shell,
                        resolved_scheme,
                        vibrant,
                    )
                } else {
                    regular_shell(
                        build,
                        root_host.clone(),
                        overview_state,
                        shell,
                        resolved_scheme,
                        vibrant,
                    )
                }
            },
        ))
        .child(show(
            move |read| read.get(shell.quick_switch_open),
            move |build| {
                quick_switcher_overlay(build, quick_host.clone(), overview_state, shell, is_compact)
            },
        ))
        .child(settings_sheet(build, settings_host, shell))
}

fn first_session_in_group(group: OverviewGroup) -> Option<SessionId> {
    if let Some(row) = group.sessions.into_iter().next() {
        return Some(row.session.id);
    }
    group.children.into_iter().find_map(first_session_in_group)
}

fn register_shortcuts_and_menus(build: &mut BuildCx<'_>) {
    const WORKSPACE_ACTIONS: &[(&str, &str, &str)] = &[
        ("Quick Switcher…", "octoii.quick-switch", "mod+k"),
        ("New Tab", "octoii.new-tab", "mod+t"),
        ("Toggle Sidebar", "octoii.toggle-sidebar", "mod+\\"),
        ("Settings…", "octoii.settings", "mod+,"),
    ];
    const PANE_ACTIONS: &[(&str, &str, &str)] = &[
        ("Split Right", "octoii.split-horizontal", "mod+d"),
        ("Split Down", "octoii.split-vertical", "mod+shift+d"),
        ("Toggle Pane Zoom", "octoii.toggle-zoom", "mod+shift+enter"),
        ("Close Pane", "octoii.close-pane", "mod+w"),
    ];
    let to_items = |actions: &[(&str, &str, &str)]| {
        actions
            .iter()
            .map(|&(label, id, shortcut)| MenuItem::Action {
                id: id.into(),
                label: label.into(),
                enabled: true,
                checked: None,
                shortcut: Some(shortcut.into()),
                icon: None,
                role: Default::default(),
                subtitle: None,
            })
            .collect::<Vec<_>>()
    };
    build.menus(move |_| {
        vec![
            Menu {
                name: "Workspace".into(),
                items: to_items(WORKSPACE_ACTIONS),
            },
            Menu {
                name: "Pane".into(),
                items: to_items(PANE_ACTIONS),
            },
        ]
    });
    for &(_, command, chord) in WORKSPACE_ACTIONS.iter().chain(PANE_ACTIONS.iter()) {
        if let Ok(parsed) = chord.parse() {
            build.on_chord(parsed, move |w| w.request_command(command));
        }
    }
}

// ---------------------------------------------------------------------------
// Compact (iPhone) shell
// ---------------------------------------------------------------------------

#[ui]
fn compact_shell(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
    resolved_scheme: ReadSignal<ColorScheme>,
    vibrant: ReadSignal<bool>,
) -> El {
    let selected = build.memo(move |read| match read.get(shell.compact_route) {
        CompactRoute::Home => None,
        CompactRoute::Session(id) => Some(id),
    });

    vstack().fill().min_width(0.0).min_height(0.0).child(keyed(
        move |read| read.get(shell.compact_route),
        move |build, route| match *route {
            CompactRoute::Home => compact_home(
                build,
                host.clone(),
                overview_state,
                shell,
                selected,
                resolved_scheme,
                vibrant,
            ),
            CompactRoute::Session(id) => {
                compact_session_detail(build, host.clone(), shell, id, vibrant)
            }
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
    resolved_scheme: ReadSignal<ColorScheme>,
    vibrant: ReadSignal<bool>,
) -> El {
    let list_view = overview::native_overview_list(
        build,
        host,
        overview_state,
        shell.controls,
        selected,
        resolved_scheme,
        true,
        move |write, id| write.set(shell.compact_route, CompactRoute::Session(id)),
        move |write, id, _| write.set(shell.compact_route, CompactRoute::Session(id)),
    );

    let chrome = build.window_chrome();
    // On macOS narrow compact windows, reserve a clean drag band for the inline traffic lights;
    // on iOS (`traffic_light_rect == None`), zero top chrome so content starts cleanly under safe area.
    let mac_drag_band = hstack()
        .window_drag_region(true)
        .fill_width()
        .shrink(0.0)
        .style_with(move |read, style| {
            if read.get(chrome).traffic_light_rect.is_some() {
                style.height(38.0)
            } else {
                style.height(0.0)
            }
        })
        .decorative();

    vstack()
        .test_id("compact-home")
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .style_with(move |read, style| {
            if read.get(vibrant) && read.get(chrome).traffic_light_rect.is_some() {
                style
                    .background(Color::TRANSPARENT)
                    .surface_material(SurfaceMaterial::Sidebar)
            } else {
                style.background(tokens::GROUPED_CANVAS)
            }
        })
        .child(mac_drag_band)
        .child(show(
            move |read| read.get(shell.controls.show_filter_bar),
            move |build| overview::native_filter_bar(build, shell.controls, COMPACT_FILTER_ID),
        ))
        .child(
            vstack()
                .grow(1.0)
                .basis(0.0)
                .min_width(0.0)
                .min_height(0.0)
                .child(list_view),
        )
        .child(overview::compact_bottom_dock(
            build,
            shell.controls,
            vibrant,
            20.0,
            14.0,
            move |write| write.set(shell.settings_open, true),
            move |write| {
                let next = match write.get(shell.controls.group_by) {
                    GroupBy::Host => GroupBy::Workspace,
                    GroupBy::Workspace => GroupBy::Host,
                };
                write.set(shell.controls.group_by, next);
            },
        ))
}

#[ui]
fn compact_session_detail(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    shell: ShellState,
    id: SessionId,
    vibrant: ReadSignal<bool>,
) -> El {
    let handle = host.session(id);
    let session_state = watch_signal(build, handle.subscribe());
    build.on_cleanup(move |_| drop(handle));
    let more_menu_open = build.signal(false);
    let glass_group = GlassEffectContainer::new(2);
    let apply_glass = move |read: &mut ReadCx<'_>, style: StylePatch| {
        if read.get(vibrant) {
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

    // Centered 3-piece floating Liquid Glass header: [ ‹ ]   Title / N Procs   [ ··· ]
    let header = hstack()
        .test_id("compact-session-header")
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(10.0)),
            Some(Length::Px(16.0)),
            Some(Length::Px(10.0)),
            Some(Length::Px(16.0)),
        ]))
        .spacing(12.0)
        .align(Align::Center)
        .child(
            hstack()
                .test_id("back-to-sessions")
                .semantic_role(SemanticRole::Button)
                .label("Back to sessions")
                .width(38.0)
                .height(38.0)
                .corner_radius(19.0)
                .style_with(apply_glass)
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
                    .font_size(11.5)
                    .foreground(ColorToken::LabelSecondary)
                    .line_limit(1),
                ),
        )
        .child(
            hstack()
                .test_id("compact-session-more")
                .semantic_role(SemanticRole::Button)
                .label("Session actions")
                .width(38.0)
                .height(38.0)
                .corner_radius(19.0)
                .style_with(apply_glass)
                .align(Align::Center)
                .distribute(Distribute::Center)
                .cursor(CursorStyle::PointingHand)
                .on_tap(move |write| {
                    let open = !write.get(more_menu_open);
                    write.set(more_menu_open, open);
                })
                .child(
                    icon(symbols::ellipsis())
                        .size(16.0)
                        .foreground(ColorToken::Label)
                        .decorative(),
                ),
        )
        .child(
            popup_menu(
                more_menu_open,
                |_| Menu {
                    name: "Session".into(),
                    items: vec![MenuItem::Action {
                        id: "octoii.settings".into(),
                        label: "Settings…".into(),
                        enabled: true,
                        checked: None,
                        shortcut: None,
                        icon: Some(symbols::gear()),
                        role: Default::default(),
                        subtitle: None,
                    }],
                },
                Point::new(340.0, 56.0),
            )
            .test_id("compact-session-menu")
            .build(build),
        );

    vstack()
        .test_id("compact-session-detail")
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .background(ColorToken::Canvas)
        .child(header)
        .child(session_pane_body(build, host, id, session_state, None))
}

// ---------------------------------------------------------------------------
// Regular (macOS Desktop / iPadOS) shell — Rex frame-in-frame architecture
// ---------------------------------------------------------------------------

#[ui]
fn regular_shell(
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

    let caps_signal = build.env().host_capabilities;
    let host_surface = build.read(|read| read.get(caps_signal).surface);
    let is_ios = host_surface == HostSurfaceKind::Ios;

    // On iOS Regular (iPhone Duo Unfolded Landscape / iPad Landscape), match the Compact iPhone
    // aesthetic: top bar aligns horizontally with the 44pt right-pane header (12pt top inset),
    // 16pt side insets match InsetGrouped cards, and bottom uses the exact same Liquid Glass dock.
    let sidebar_top = if is_ios {
        hstack()
            .test_id("desktop-sidebar-header")
            .fill_width()
            .height(56.0)
            .shrink(0.0)
            .align(Align::Center)
            .spacing(6.0)
            .padding(Edges::from([
                Some(Length::Px(12.0)),
                Some(Length::Px(16.0)),
                Some(Length::Px(0.0)),
                Some(Length::Px(16.0)),
            ]))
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
                        if let Ok(record) =
                            host.create_session(workspace, "New session".into()).await
                        {
                            let _ = task.write(|w| w.set(created, Some(record.id)));
                        }
                    });
                },
            ))
    } else {
        // Rex-style 40px macOS sidebar titlebar: [traffic lights] [sidebar]   [👁] [🔍] [+]
        hstack()
            .test_id("desktop-sidebar-header")
            .window_drag_region(true)
            .fill_width()
            .height(40.0)
            .shrink(0.0)
            .align(Align::Center)
            .spacing(4.0)
            .padding(Edges::horizontal(10.0))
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
                move |w| w.request_command("octoii.quick-switch"),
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
                        if let Ok(record) =
                            host.create_session(workspace, "New session".into()).await
                        {
                            let _ = task.write(|w| w.set(created, Some(record.id)));
                        }
                    });
                },
            ))
    };

    // Bottom utility area: on iOS Regular reuse the exact same Liquid Glass 3-piece
    // dock as Compact iPhone (`[⚙]` `[🔍|≡]` `[👁]`); on macOS keep Rex's quiet utility strip.
    let sidebar_bottom = if is_ios {
        overview::compact_bottom_dock(
            build,
            shell.controls,
            vibrant,
            16.0,
            12.0,
            move |write| write.set(shell.settings_open, true),
            move |write| {
                let next = match write.get(shell.controls.group_by) {
                    GroupBy::Host => GroupBy::Workspace,
                    GroupBy::Workspace => GroupBy::Host,
                };
                write.set(shell.controls.group_by, next);
            },
        )
    } else {
        hstack()
            .fill_width()
            .height(38.0)
            .shrink(0.0)
            .padding(Edges::from([
                Some(Length::Px(2.0)),
                Some(Length::Px(10.0)),
                Some(Length::Px(6.0)),
                Some(Length::Px(10.0)),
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
                    Point::new(12.0, 620.0),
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
            ))
    };

    let list_view = overview::native_overview_list(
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

    let sidebar_body = vstack()
        .grow(1.0)
        .basis(0.0)
        .min_width(0.0)
        .min_height(0.0)
        .child(list_view)
        .child(sidebar_bottom);

    vstack()
        .test_id("desktop-sidebar")
        .semantic_role(SemanticRole::Region)
        .label("Sessions sidebar")
        .width(if is_ios { 336.0 } else { 252.0 })
        .shrink(0.0)
        .fill_height()
        .min_height(0.0)
        .style_with(move |read, style| {
            if !is_ios && read.get(vibrant) {
                style
                    .background(Color::TRANSPARENT)
                    .surface_material(SurfaceMaterial::Sidebar)
            } else {
                style.background(tokens::GROUPED_CANVAS)
            }
        })
        .child(sidebar_top)
        .child(show(
            move |read| is_ios && read.get(shell.controls.show_filter_bar),
            move |build| overview::native_filter_bar(build, shell.controls, COMPACT_FILTER_ID),
        ))
        .child(sidebar_body)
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

    // Rex-style 40px chrome strip — ONLY shown when sidebar is collapsed OR multiple tabs exist!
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
            move |w| w.request_command("octoii.quick-switch"),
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

    let caps_signal = build.env().host_capabilities;
    let is_ios = build.read(|read| read.get(caps_signal).surface) == HostSurfaceKind::Ios;

    // 8px Rex frame-in-frame inset on desktop; 12px outer breathing room on iOS Landscape.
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
                    let edge = if is_ios { 12.0 } else { 8.0 };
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

fn chrome_icon_button(
    glyph: Icon,
    label: &'static str,
    test_id: &'static str,
    selected: impl Fn(&mut ReadCx<'_>) -> bool + Copy + 'static,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    icon_button(glyph)
        .tooltip(label)
        .label(label)
        .test_id(test_id)
        .on_tap(on_tap)
        .build()
        .selected(selected)
        .for_state(octara::State::SELECTED, |p| {
            p.background(ColorToken::AccentSubtle)
                .foreground(ColorToken::Accent)
        })
}

#[cfg(test)]
mod tests {
    use octara::model::scene::geometry::{DisplayFold, InsetRect};

    use super::*;

    fn viewport(width: f32, height: f32, fold: Option<FoldState>) -> SurfaceViewport {
        let mut vp = SurfaceViewport::new(Size::new(width, height), 3.0);
        if let Some(state) = fold {
            vp.fold = Some(DisplayFold {
                bounds: Rect::default(),
                margins: InsetRect::default(),
                orientation: octara::model::interaction::state::Orientation::Vertical,
                state,
            });
        }
        vp
    }

    #[test]
    fn iphone_duo_uses_compact_when_folded_or_unfolded_portrait_and_regular_only_in_landscape() {
        // iPhone 18 Pro Max portrait & landscape -> Compact
        assert!(uses_compact_shell(
            HostSurfaceKind::Ios,
            &viewport(440.0, 956.0, None),
            SizeClass::Compact,
            SizeClass::Regular,
        ));
        assert!(uses_compact_shell(
            HostSurfaceKind::Ios,
            &viewport(956.0, 440.0, None),
            SizeClass::Regular,
            SizeClass::Compact,
        ));

        // iPhone Duo Folded (cover screen) -> Compact (identical to iPhone 18)
        assert!(uses_compact_shell(
            HostSurfaceKind::Ios,
            &viewport(466.0, 678.0, Some(FoldState::Closed)),
            SizeClass::Compact,
            SizeClass::Regular,
        ));
        assert!(uses_compact_shell(
            HostSurfaceKind::Ios,
            &viewport(678.0, 466.0, Some(FoldState::Closed)),
            SizeClass::Regular,
            SizeClass::Compact,
        ));

        // iPhone Duo Unfolded Portrait (669×951, even when UIKit reports Regular) -> Compact!
        assert!(uses_compact_shell(
            HostSurfaceKind::Ios,
            &viewport(669.0, 951.0, Some(FoldState::Flat)),
            SizeClass::Regular,
            SizeClass::Regular,
        ));

        // iPhone Duo Unfolded Landscape (951×669) -> Regular (two-column split shell!)
        assert!(!uses_compact_shell(
            HostSurfaceKind::Ios,
            &viewport(951.0, 669.0, Some(FoldState::Flat)),
            SizeClass::Regular,
            SizeClass::Regular,
        ));

        // Full-size iPad Portrait (834×1194) -> Regular; iPad mini Portrait (744×1133) -> Compact
        assert!(!uses_compact_shell(
            HostSurfaceKind::Ios,
            &viewport(834.0, 1194.0, None),
            SizeClass::Regular,
            SizeClass::Regular,
        ));
        assert!(uses_compact_shell(
            HostSurfaceKind::Ios,
            &viewport(744.0, 1133.0, None),
            SizeClass::Regular,
            SizeClass::Regular,
        ));

        // macOS / Headless follow horizontal SizeClass directly
        assert!(!uses_compact_shell(
            HostSurfaceKind::MacOs,
            &viewport(1360.0, 880.0, None),
            SizeClass::Regular,
            SizeClass::Regular,
        ));
        assert!(uses_compact_shell(
            HostSurfaceKind::MacOs,
            &viewport(480.0, 800.0, None),
            SizeClass::Compact,
            SizeClass::Regular,
        ));
    }
}
