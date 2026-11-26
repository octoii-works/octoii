//! Shared Octoii workspace and conversation UI.

mod ask;
mod bridge;
mod composer;
mod details;
mod palette;
mod panel;
mod settings;
mod shell;
mod sidebar;
mod syntax;
pub mod theme;
mod thread;
mod triage;
mod views;

use std::{path::Path, sync::Arc};

use octara::prelude::*;
use octoii_runtime::RuntimeHandle;

use theme::{ThemeSettings, ThemeVariant};

pub(crate) use shell::{App, LaunchAgentAction, Section};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceDestination {
    Folder,
    Editor,
    Terminal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserNavigation {
    Back,
    Forward,
    Reload,
}

pub type BrowserSnapshotCallback = Box<dyn FnOnce(Result<Vec<u8>, String>)>;

/// Services provided by a platform shell. The runtime still owns all product data.
pub trait PlatformBridge: Send + Sync + 'static {
    fn system_theme(&self) -> ThemeVariant {
        ThemeVariant::Light
    }

    fn load_theme(&self) -> Option<ThemeSettings> {
        None
    }

    fn save_theme(&self, _settings: &ThemeSettings) -> Result<(), String> {
        Ok(())
    }

    fn native_browser(&self) -> bool {
        false
    }

    fn browser_navigation(&self, _navigation: BrowserNavigation) -> Result<(), String> {
        Err("Native browser navigation is unavailable on this host".into())
    }

    fn browser_location(&self) -> Option<String> {
        None
    }

    fn snapshot_browser(&self, done: BrowserSnapshotCallback) {
        done(Err(
            "Native browser evidence is unavailable on this host".into()
        ));
    }

    fn open_workspace(
        &self,
        _path: &Path,
        _destination: WorkspaceDestination,
    ) -> Result<(), String> {
        Err("Opening a workspace externally is unavailable on this host".into())
    }

    fn open_url(&self, _url: &str) -> Result<(), String> {
        Err("Opening a URL externally is unavailable on this host".into())
    }

    fn launch_agent_installed(&self) -> Result<Option<bool>, String> {
        Ok(None)
    }

    fn install_launch_agent(&self) -> Result<(), String> {
        Err("LaunchAgent management is unavailable on this host".into())
    }

    fn uninstall_launch_agent(&self) -> Result<(), String> {
        Err("LaunchAgent management is unavailable on this host".into())
    }

    fn close_window(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Builds one native Octara window backed by the supplied runtime connection.
pub fn app(runtime: RuntimeHandle, platform: Arc<dyn PlatformBridge>) -> AppDefinition {
    let system = platform.system_theme();
    let settings = platform.load_theme().unwrap_or_default();
    let mut window = WindowOptions {
        title: "Octoii".into(),
        theme: settings.theme(system),
        ..WindowOptions::default()
    };
    window.viewport.size = Size::new(1280.0, 800.0);
    AppDefinition::new().window(WindowDefinition::new(window, move |b| {
        shell::root(b, runtime, platform, settings, system)
    }))
}
