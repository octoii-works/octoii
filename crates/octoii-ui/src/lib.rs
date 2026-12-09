//! Shared application surfaces over the `octoii-host` application model.

#![forbid(unsafe_code)]

pub mod bridge;
mod shell;

use std::sync::Arc;

use octara::prelude::*;
use octoii_host::{
    HostRuntime,
    app::{AppHost, FixtureBackend},
};

pub struct AppShell {
    host: Arc<AppHost>,
}

impl AppShell {
    pub fn new(host: Arc<AppHost>) -> Self {
        Self { host }
    }

    pub fn definition(self) -> AppDefinition {
        let mut options = SurfaceOptions::default();
        options.presentation.title = "Octoii".into();
        AppDefinition::new().surface(SurfaceDefinition::new(options, move |build| {
            shell::root(build, self.host)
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
