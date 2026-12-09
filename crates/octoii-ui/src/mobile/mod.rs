//! iOS navigation and fixed master-detail presentation.

mod home;
mod settings;
mod thread;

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
    overview::{GroupBy, OverviewQuery, SessionFilterKind, project_overview},
};

use crate::{
    bridge::watch_signal,
    commands,
    design::{
        metrics::SafeInsets,
        theme::{ThemeMode, apply_quiet_instrument_for_surface},
    },
    overview::{OverviewControls, first_session_in_group},
};

#[derive(Clone, Copy, PartialEq)]
enum MobileRoute {
    Home,
    Session(SessionId),
}

impl fmt::Display for MobileRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Home => f.write_str("home"),
            Self::Session(id) => write!(f, "session/{id}"),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MobileState {
    theme_mode: Signal<ThemeMode>,
    controls: OverviewControls,
    route: Signal<MobileRoute>,
    wide_route: Signal<MobileRoute>,
    settings_open: Signal<bool>,
}

impl MobileState {
    fn open_session(self, write: &mut WriteCx<'_>, id: SessionId) {
        write.set(self.route, MobileRoute::Session(id));
    }
}

fn uses_wide(viewport: &SurfaceViewport, horizontal: SizeClass, vertical: SizeClass) -> bool {
    viewport.size.width >= 760.0
        && !viewport
            .fold
            .is_some_and(|fold| fold.state == FoldState::Closed)
        && horizontal == SizeClass::Regular
        && vertical == SizeClass::Regular
}

#[ui]
pub(crate) fn root(build: &mut BuildCx<'_>, host: Arc<AppHost>, initial_theme: ThemeMode) -> El {
    let shell = MobileState {
        theme_mode: build.signal(initial_theme),
        controls: OverviewControls::new(build),
        route: build.signal(MobileRoute::Home),
        wide_route: build.signal(MobileRoute::Home),
        settings_open: build.signal(false),
    };
    let env = build.env();
    let viewport = build.viewport();
    let insets = build.memo(move |read| read.with(viewport, SafeInsets::from_viewport));
    let wide = build.memo(move |read| {
        let h = read.get(env.size_class);
        let v = read.get(env.vertical_size_class);
        read.with(viewport, |vp| uses_wide(vp, h, v))
    });
    let scheme = build.memo(move |read| {
        read.get(shell.theme_mode)
            .resolve(read.get(env.color_scheme))
    });
    let vibrant = build.memo(move |read| {
        read.get(env.host_capabilities).surface_materials && !read.get(env.reduce_transparency)
    });
    let state = watch_signal(build, host.overview().subscribe());
    let initial_session = build.memo(move |read| {
        read.with(state, |state| {
            project_overview(state, &OverviewQuery::default())
                .into_iter()
                .find_map(first_session_in_group)
        })
    });
    build.watch(
        move |read| (read.get(wide), read.get(initial_session)),
        move |write, &(wide, id), _| {
            if wide
                && let Some(id) = id
                && write.get(shell.wide_route) == MobileRoute::Home
            {
                write.set(shell.wide_route, MobileRoute::Session(id));
            }
        },
    );
    build.on_open_url(move |write, url| {
        let Some(id) = url
            .as_str()
            .strip_prefix("octoii://session/")
            .and_then(|rest| rest.split('/').next())
            .and_then(|id| id.parse().ok())
        else {
            return false;
        };
        shell.open_session(write, id);
        write.set(shell.wide_route, MobileRoute::Session(id));
        true
    });
    let settings_host = host.clone();
    zstack()
        .test_id("octoii-root")
        .relative()
        .fill()
        .theme_with(move |read, theme| {
            apply_quiet_instrument_for_surface(theme, read.get(scheme), HostSurfaceKind::Ios)
        })
        .foreground(ColorToken::Label)
        .on_command(commands::SETTINGS, move |write| {
            write.set(shell.settings_open, true)
        })
        .on_command(commands::NAVIGATION_BACK, move |write| {
            if write.get(shell.settings_open) {
                write.set(shell.settings_open, false);
            } else if !write.get(wide) {
                write.set(shell.route, MobileRoute::Home);
            }
        })
        .on_command(commands::OVERVIEW_GROUP_HOST, move |write| {
            write.set(shell.controls.group_by, GroupBy::Host)
        })
        .on_command(commands::OVERVIEW_GROUP_WORKSPACE, move |write| {
            write.set(shell.controls.group_by, GroupBy::Workspace)
        })
        .on_command(commands::OVERVIEW_STATUS_ALL, move |write| {
            write.set(shell.controls.status_filter, None)
        })
        .on_command(commands::OVERVIEW_STATUS_BLOCKED, move |write| {
            write.set(
                shell.controls.status_filter,
                Some(SessionFilterKind::Blocked),
            )
        })
        .on_command(commands::OVERVIEW_STATUS_RUNNING, move |write| {
            write.set(
                shell.controls.status_filter,
                Some(SessionFilterKind::Running),
            )
        })
        .on_command(commands::OVERVIEW_STATUS_CHANGES, move |write| {
            write.set(
                shell.controls.status_filter,
                Some(SessionFilterKind::HasChanges),
            )
        })
        .child(keyed(
            move |read| read.get(wide),
            move |build, &wide| {
                if wide {
                    home::wide_home(build, host.clone(), state, shell, vibrant, insets)
                } else {
                    home::phone_stack(build, host.clone(), state, shell, scheme, insets, vibrant)
                }
            },
        ))
        .child(settings::settings_sheet(build, settings_host, shell))
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::model::scene::geometry::DisplayFold;

    #[test]
    fn wide_is_reserved_for_unfolded_regular_by_regular_viewports() {
        let mut duo = SurfaceViewport::new(Size::new(951.0, 669.0), 3.0);
        assert!(uses_wide(&duo, SizeClass::Regular, SizeClass::Regular));
        assert!(!uses_wide(&duo, SizeClass::Regular, SizeClass::Compact));
        duo.fold = Some(DisplayFold {
            bounds: Rect::new(475.0, 0.0, 1.0, 669.0),
            margins: Default::default(),
            orientation: Orientation::Vertical,
            state: FoldState::Closed,
        });
        assert!(!uses_wide(&duo, SizeClass::Regular, SizeClass::Regular));
        let portrait = SurfaceViewport::new(Size::new(669.0, 951.0), 3.0);
        assert!(!uses_wide(
            &portrait,
            SizeClass::Regular,
            SizeClass::Regular
        ));
    }
}
