//! Shared application surfaces over the `octoii-host` application model.

#![forbid(unsafe_code)]

pub mod bridge;
mod commands;
pub mod design;
mod desktop;
mod mobile;
pub mod overview;
pub use desktop::workspace;

pub use design::{symbols, theme};

use std::sync::Arc;

use octara::prelude::*;
use octoii_host::{
    HostRuntime,
    app::{AppHost, FixtureBackend},
};
use theme::ThemeMode;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellPlatform {
    Auto,
    Desktop,
    Mobile,
}

pub struct AppShell {
    host: Arc<AppHost>,
    initial_theme: ThemeMode,
    viewport_size: Size,
    platform: ShellPlatform,
}

impl AppShell {
    pub fn new(host: Arc<AppHost>) -> Self {
        Self {
            host,
            initial_theme: ThemeMode::Auto,
            viewport_size: Size::new(1360.0, 880.0),
            platform: ShellPlatform::Auto,
        }
    }

    pub fn desktop(host: Arc<AppHost>) -> Self {
        Self::new(host).with_platform(ShellPlatform::Desktop)
    }

    pub fn mobile(host: Arc<AppHost>) -> Self {
        Self::new(host).with_platform(ShellPlatform::Mobile)
    }

    pub fn with_platform(mut self, platform: ShellPlatform) -> Self {
        self.platform = platform;
        self
    }

    pub fn with_theme(mut self, mode: ThemeMode) -> Self {
        self.initial_theme = mode;
        self
    }

    pub fn with_viewport(mut self, size: Size) -> Self {
        self.viewport_size = size;
        self
    }

    pub fn definition(self) -> AppDefinition {
        let mut options = SurfaceOptions::default();
        options.presentation.title = "Octoii".into();
        options.viewport.size = self.viewport_size;
        match self.initial_theme {
            ThemeMode::Light => options.presentation.theme = Theme::system(ColorScheme::Light),
            ThemeMode::Dark => options.presentation.theme = Theme::system(ColorScheme::Dark),
            ThemeMode::Auto => {}
        }
        #[cfg(target_os = "macos")]
        {
            options.titlebar = TitlebarStyle::HiddenInset {
                traffic_light_offset: Some(Point::new(14.0, 14.0)),
            };
        }
        let host = self.host;
        let initial_theme = self.initial_theme;
        AppDefinition::new().surface(SurfaceDefinition::new(options, move |build| {
            match self.platform {
                ShellPlatform::Desktop => desktop::root(build, host, initial_theme).into_view(),
                ShellPlatform::Mobile => mobile::root(build, host, initial_theme).into_view(),
                ShellPlatform::Auto => {
                    let env = build.env();
                    keyed(
                        move |read| {
                            auto_track(
                                read.get(env.host_capabilities).surface,
                                read.get(env.size_class),
                            )
                        },
                        move |build, &mobile_track| {
                            if mobile_track {
                                mobile::root(build, host.clone(), initial_theme)
                            } else {
                                desktop::root(build, host.clone(), initial_theme)
                            }
                        },
                    )
                }
            }
            .into_view()
        }))
    }

    pub fn fixture() -> octoii_host::Result<Self> {
        let runtime = Arc::new(HostRuntime::new()?);
        Ok(Self::new(Arc::new(AppHost::new(
            runtime,
            Arc::new(FixtureBackend::demo()),
        ))))
    }
}

/// Fixture-backed entry for the Octara CLI and inspector.
pub fn startup() -> AppDefinition {
    AppShell::fixture()
        .expect("start Octoii fixture runtime")
        .definition()
}

fn auto_track(
    surface: octara::model::surface::host::capabilities::HostSurfaceKind,
    horizontal: SizeClass,
) -> bool {
    surface == octara::model::surface::host::capabilities::HostSurfaceKind::Ios
        || horizontal == SizeClass::Compact
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::model::surface::host::capabilities::HostSurfaceKind;

    #[test]
    fn auto_uses_mobile_on_every_ios_size_class() {
        assert!(auto_track(HostSurfaceKind::Ios, SizeClass::Regular));
        assert!(auto_track(HostSurfaceKind::Ios, SizeClass::Compact));
        assert!(auto_track(HostSurfaceKind::Headless, SizeClass::Compact));
        assert!(!auto_track(HostSurfaceKind::MacOs, SizeClass::Regular));
    }
}
