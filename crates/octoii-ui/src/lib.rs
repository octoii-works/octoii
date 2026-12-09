//! Shared application surfaces over the `octoii-host` application model.

#![forbid(unsafe_code)]

pub mod bridge;
mod overlays;
pub mod overview;
mod pane;
mod shell;
pub mod symbols;
pub mod theme;
pub mod workspace;

use std::sync::Arc;

use octara::prelude::*;
use octoii_host::{
    HostRuntime,
    app::{AppHost, FixtureBackend},
};
use theme::ThemeMode;

pub struct AppShell {
    host: Arc<AppHost>,
    initial_theme: ThemeMode,
    viewport_size: Size,
}

impl AppShell {
    pub fn new(host: Arc<AppHost>) -> Self {
        Self {
            host,
            initial_theme: ThemeMode::Auto,
            viewport_size: Size::new(1360.0, 880.0),
        }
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
        let host = self.host;
        let initial_theme = self.initial_theme;
        AppDefinition::new().surface(SurfaceDefinition::new(options, move |build| {
            shell::root(build, host, initial_theme)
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
