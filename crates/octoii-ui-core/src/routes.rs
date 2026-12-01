//! Typed native destinations and the URL vocabulary shared with Octara.

use std::fmt;

use octara::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkspaceRoute {
    Thread,
    Automations,
    ThreadDetails,
    Workbench,
}

impl WorkspaceRoute {
    const ALL: [Self; 4] = [
        Self::Thread,
        Self::Automations,
        Self::ThreadDetails,
        Self::Workbench,
    ];

    fn path(self) -> &'static str {
        match self {
            Self::Thread => "/threads",
            Self::Automations => "/automations",
            Self::ThreadDetails => "/threads/details",
            Self::Workbench => "/threads/workbench",
        }
    }

    pub fn has_thread(self) -> bool {
        matches!(self, Self::Thread | Self::ThreadDetails | Self::Workbench)
    }

    pub(crate) fn router(b: &mut BuildCx<'_>) -> Router<Self> {
        with_root(b, Self::Thread, codec(Self::ALL, Self::path))
    }
}

impl fmt::Display for WorkspaceRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.path())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingsPage {
    General,
    Models,
    Accounts,
    Workspaces,
    Extensions,
    Secrets,
}

impl SettingsPage {
    fn path(self) -> &'static str {
        match self {
            Self::General => "/settings/general",
            Self::Models => "/settings/models",
            Self::Accounts => "/settings/accounts",
            Self::Workspaces => "/settings/workspaces",
            Self::Extensions => "/settings/extensions",
            Self::Secrets => "/settings/secrets",
        }
    }
}

impl fmt::Display for SettingsPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.path())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsRoute {
    Closed,
    Page(SettingsPage),
}

impl SettingsRoute {
    const ALL: [Self; 7] = [
        Self::Closed,
        Self::Page(SettingsPage::General),
        Self::Page(SettingsPage::Models),
        Self::Page(SettingsPage::Accounts),
        Self::Page(SettingsPage::Workspaces),
        Self::Page(SettingsPage::Extensions),
        Self::Page(SettingsPage::Secrets),
    ];

    fn path(self) -> &'static str {
        match self {
            Self::Closed => "/settings/closed",
            Self::Page(page) => page.path(),
        }
    }

    pub fn is_open(self) -> bool {
        matches!(self, Self::Page(_))
    }

    pub(crate) fn router(b: &mut BuildCx<'_>) -> Router<Self> {
        with_root(b, Self::Closed, codec(Self::ALL, Self::path))
    }
}

fn with_root<R: Copy + PartialEq + 'static>(
    b: &mut BuildCx<'_>,
    root: R,
    codec: RouteCodec<R>,
) -> Router<R> {
    let router = Router::new(b, root, codec);
    let nav = router.navigator();
    // A launch URL replaces the first location. Supply a parent for direct entry to a subpage.
    b.watch(
        move |r| {
            let route = nav.current(r);
            (route != root && !nav.can_go_back(r)).then_some(route)
        },
        move |w, route, _| {
            if let Some(route) = *route {
                nav.reset(w, [root, route]);
            }
        },
    );
    router
}

fn codec<R: Copy + 'static, const N: usize>(
    routes: [R; N],
    path: fn(R) -> &'static str,
) -> RouteCodec<R> {
    RouteCodec::new(
        move |route| path(*route).to_owned(),
        move |url| {
            let location = url.as_str().strip_prefix("octoii://app")?;
            routes.into_iter().find(|route| path(*route) == location)
        },
    )
}
