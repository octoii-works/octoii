//! Adaptive shell root: routes between single-column `Compact` (iPhone / iPhone Duo Folded &
//! Unfolded Portrait) and two-column `Regular` (macOS / iPhone Duo Unfolded Landscape / iPad).

mod compact;
mod regular;

use std::{fmt, sync::Arc};

use octara::{
    model::{
        scene::geometry::{FoldState, SurfaceViewport},
        surface::host::capabilities::HostSurfaceKind,
    },
    prelude::*,
};
use octoii_core::SessionId;
use octoii_host::app::{
    AppHost,
    overview::{GroupBy, OverviewGroup, OverviewQuery, SessionFilterKind, project_overview},
};

use crate::{
    bridge::watch_signal,
    commands,
    design::theme::{ThemeMode, apply_quiet_instrument_for_surface, tokens},
    features::{palette::quick_switcher_overlay, settings::settings_sheet},
    overview::OverviewControls,
    workspace::{PaneContent, SplitAxis, WorkspaceLayout},
};

const SESSION_DEEP_LINK: &str = "octoii://session/";
pub(crate) const QUICK_SWITCH_ID: &str = "octoii-quick-switch";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum CompactRoute {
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
    pub(super) compact_route: Signal<CompactRoute>,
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

    commands::register_shortcuts_and_menus(build);
    bind_deep_links(build, shell, is_compact);
    auto_select_initial_session(build, overview_state, shell, is_compact);

    let root_host = host.clone();
    let quick_host = host.clone();
    let settings_host = host.clone();

    let base = zstack()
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
        });

    attach_shell_commands(base, shell, is_compact)
        .child(keyed(
            move |read| read.get(is_compact),
            move |build, &is_compact_mode| {
                if is_compact_mode {
                    compact::compact_shell(
                        build,
                        root_host.clone(),
                        overview_state,
                        shell,
                        resolved_scheme,
                        vibrant,
                    )
                } else {
                    regular::regular_shell(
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

fn bind_deep_links(build: &mut BuildCx<'_>, shell: ShellState, is_compact: ReadSignal<bool>) {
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
        let compact = write.get(is_compact);
        shell.open_session(write, compact, id);
        true
    });
}

fn auto_select_initial_session(
    build: &mut BuildCx<'_>,
    overview_state: ReadSignal<octoii_host::app::overview::OverviewState>,
    shell: ShellState,
    is_compact: ReadSignal<bool>,
) {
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
}

fn attach_shell_commands(el: El, shell: ShellState, is_compact: ReadSignal<bool>) -> El {
    el.on_command(commands::TOGGLE_SIDEBAR, move |w| {
        let open = w.get(shell.sidebar_open);
        w.set(shell.sidebar_open, !open);
    })
    .on_command(commands::SPLIT_HORIZONTAL, move |w| {
        w.update(shell.layout, |l| {
            l.split_focused(SplitAxis::Horizontal, None);
        });
    })
    .on_command(commands::SPLIT_VERTICAL, move |w| {
        w.update(shell.layout, |l| {
            l.split_focused(SplitAxis::Vertical, None);
        });
    })
    .on_command(commands::TOGGLE_ZOOM, move |w| {
        w.update(shell.layout, WorkspaceLayout::toggle_zoom);
    })
    .on_command(commands::NEW_TAB, move |w| {
        w.update(shell.layout, |l| {
            let seed = l.active().focused_content();
            l.new_tab(seed);
        });
    })
    .on_command(commands::CLOSE_PANE, move |w| {
        w.update(shell.layout, |l| {
            let focused = l.active().focused;
            l.close_pane(focused);
        });
    })
    .on_command(commands::QUICK_SWITCH, move |w| {
        let open = !w.get(shell.quick_switch_open);
        w.set(shell.quick_switch_open, open);
        if open {
            w.focus(QUICK_SWITCH_ID);
        }
    })
    .on_command(commands::SETTINGS, move |w| {
        let open = !w.get(shell.settings_open);
        w.set(shell.settings_open, open);
    })
    .on_command(commands::OVERVIEW_GROUP_HOST, move |w| {
        w.set(shell.controls.group_by, GroupBy::Host);
    })
    .on_command(commands::OVERVIEW_GROUP_WORKSPACE, move |w| {
        w.set(shell.controls.group_by, GroupBy::Workspace);
    })
    .on_command(commands::OVERVIEW_STATUS_ALL, move |w| {
        w.set(shell.controls.status_filter, None);
    })
    .on_command(commands::OVERVIEW_STATUS_BLOCKED, move |w| {
        w.set(
            shell.controls.status_filter,
            Some(SessionFilterKind::Blocked),
        );
    })
    .on_command(commands::OVERVIEW_STATUS_RUNNING, move |w| {
        w.set(
            shell.controls.status_filter,
            Some(SessionFilterKind::Running),
        );
    })
    .on_command(commands::OVERVIEW_STATUS_CHANGES, move |w| {
        w.set(
            shell.controls.status_filter,
            Some(SessionFilterKind::HasChanges),
        );
    })
    .on_command(commands::NAVIGATION_BACK, move |w| {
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
}

fn first_session_in_group(group: OverviewGroup) -> Option<SessionId> {
    if let Some(row) = group.sessions.into_iter().next() {
        return Some(row.session.id);
    }
    group.children.into_iter().find_map(first_session_in_group)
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
