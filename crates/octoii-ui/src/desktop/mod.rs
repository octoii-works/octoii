//! Desktop workspace and command routing.

mod palette;
mod settings;
mod sidebar;
mod thread;
pub mod workspace;

use self::{palette::quick_switcher_overlay, settings::settings_sheet};
use std::sync::Arc;

use octara::prelude::*;
use octoii_core::SessionId;
use octoii_host::app::{
    AppHost,
    overview::{GroupBy, OverviewQuery, SessionFilterKind, project_overview},
};

use crate::{
    bridge::watch_signal,
    commands,
    design::theme::{ThemeMode, apply_quiet_instrument},
    overview::{OverviewControls, first_session_in_group},
    workspace::{PaneContent, SplitAxis, WorkspaceLayout},
};

const SESSION_DEEP_LINK: &str = "octoii://session/";
pub(crate) const QUICK_SWITCH_ID: &str = "octoii-quick-switch";

#[derive(Clone, Copy)]
pub(crate) struct ShellState {
    pub theme_mode: Signal<ThemeMode>,
    pub controls: OverviewControls,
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
            sidebar_open: build.signal(true),
            layout: build.signal(WorkspaceLayout::default()),
            quick_switch_open: build.signal(false),
            quick_switch_query: build.signal(String::new()),
            settings_open: build.signal(false),
            filter_menu_open: build.signal(false),
        }
    }

    pub(crate) fn open_session(self, write: &mut WriteCx<'_>, id: SessionId) {
        write.update(self.layout, |layout| layout.open_session_in_focused(id));
        write.set(self.quick_switch_open, false);
        write.set(self.quick_switch_query, String::new());
    }
}

#[ui]
pub(crate) fn root(build: &mut BuildCx<'_>, host: Arc<AppHost>, initial_theme: ThemeMode) -> El {
    let shell = ShellState::new(build, initial_theme);
    let env = build.env();
    let overview_state = watch_signal(build, host.overview().subscribe());
    let vibrant = build.memo(move |read| {
        read.get(env.host_capabilities).surface_materials && !read.get(env.reduce_transparency)
    });

    register_shortcuts_and_menus(build);
    bind_deep_links(build, shell);
    auto_select_initial_session(build, overview_state, shell);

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
            apply_quiet_instrument(theme, scheme);
        })
        .foreground(ColorToken::Label);
    attach_shell_commands(base, shell)
        .child(sidebar::regular_shell(
            build,
            root_host,
            overview_state,
            shell,
            vibrant,
        ))
        .child(show(
            move |read| read.get(shell.quick_switch_open),
            move |build| quick_switcher_overlay(build, quick_host.clone(), overview_state, shell),
        ))
        .child(settings_sheet(build, settings_host, shell))
}

fn bind_deep_links(build: &mut BuildCx<'_>, shell: ShellState) {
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
        shell.open_session(write, id);
        true
    });
}

fn auto_select_initial_session(
    build: &mut BuildCx<'_>,
    overview_state: ReadSignal<octoii_host::app::overview::OverviewState>,
    shell: ShellState,
) {
    build.watch(
        move |read| {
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

fn attach_shell_commands(el: El, shell: ShellState) -> El {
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
        }
        false
    })
}

use crate::commands::{
    CLOSE_PANE, NEW_TAB, QUICK_SWITCH, SETTINGS, SPLIT_HORIZONTAL, SPLIT_VERTICAL, TOGGLE_SIDEBAR,
    TOGGLE_ZOOM,
};
const WORKSPACE_ACTIONS: &[(&str, &str, &str)] = &[
    ("Quick Switcher…", QUICK_SWITCH, "mod+k"),
    ("New Tab", NEW_TAB, "mod+t"),
    ("Toggle Sidebar", TOGGLE_SIDEBAR, "mod+\\"),
    ("Settings…", SETTINGS, "mod+,"),
];

const PANE_ACTIONS: &[(&str, &str, &str)] = &[
    ("Split Right", SPLIT_HORIZONTAL, "mod+d"),
    ("Split Down", SPLIT_VERTICAL, "mod+shift+d"),
    ("Toggle Pane Zoom", TOGGLE_ZOOM, "mod+shift+enter"),
    ("Close Pane", CLOSE_PANE, "mod+w"),
];

pub(crate) fn register_shortcuts_and_menus(build: &mut BuildCx<'_>) {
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
