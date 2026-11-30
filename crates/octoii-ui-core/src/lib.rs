//! Shared UI state, design primitives, and platform-neutral presentation.

mod actions;
pub mod activity;
pub mod bridge;
pub mod design;
pub mod live;
pub mod prose;
pub mod security;
pub mod state;
pub mod theme;

pub use state::{App, DraftFile, LaunchAgentAction, MessagePreview, Section, SettingsDestination};

use octara::prelude::{BuildCx, WriteCx};
use std::path::Path;
use theme::ThemeSettings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceDestination {
    Folder,
    Editor,
    Terminal,
}

pub type BrowserSnapshotCallback = Box<dyn FnOnce(Result<Vec<u8>, String>)>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadNotification {
    pub thread_id: String,
    pub title: String,
    pub kind: ThreadNotificationKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadNotificationKind {
    Completed,
    Approval,
}

/// Services provided by a platform shell. The runtime still owns all product data.
pub trait PlatformBridge: Send + Sync + 'static {
    fn bind_window(&self, _b: &mut BuildCx<'_>, _app: App) {}

    fn notify_thread(&self, _w: &mut WriteCx<'_>, _notification: ThreadNotification) {}

    fn primary_modifier_changes(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        None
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

    fn snapshot_browser(&self, _expected_url: &str, done: BrowserSnapshotCallback) {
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
}
