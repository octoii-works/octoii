//! Shared Octoii workspace and conversation UI.

mod approval;
mod automations;
mod bridge;
mod composer;
mod design;
mod details;
mod integrations;
mod palette;
mod panel;
mod prose;
mod settings;
mod shell;
mod sidebar;
mod syntax;
pub mod theme;
mod thread;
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

pub type BrowserSnapshotCallback = Box<dyn FnOnce(Result<Vec<u8>, String>)>;

/// Services provided by a platform shell. The runtime still owns all product data.
pub trait PlatformBridge: Send + Sync + 'static {
    fn system_theme(&self) -> ThemeVariant {
        ThemeVariant::Light
    }

    fn system_reduce_motion(&self) -> bool {
        false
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

    fn close_window(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Builds one native Octara window backed by the supplied runtime connection.
pub fn app(runtime: RuntimeHandle, platform: Arc<dyn PlatformBridge>) -> AppDefinition {
    let system = platform.system_theme();
    let settings = platform.load_theme().unwrap_or_default();
    let window = window_options(&settings, system);
    let material = window.material;
    AppDefinition::new().window(WindowDefinition::new(window, move |b| {
        shell::root(b, runtime, platform, settings, system, material)
    }))
}

fn window_options(settings: &ThemeSettings, system: ThemeVariant) -> WindowOptions {
    let mut window = WindowOptions {
        title: "Octoii".into(),
        theme: settings.theme(system),
        titlebar: TitlebarStyle::HiddenInset {
            traffic_light_offset: Some(point(16.0, 16.0)),
        },
        min_size: Some(Size::new(800.0, 560.0)),
        persistence_key: Some("octoii.main".into()),
        material: if settings.active(system).palette.opaque_windows {
            WindowMaterial::Opaque
        } else {
            WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)
        },
        ..WindowOptions::default()
    };
    window.viewport.size = Size::new(1280.0, 800.0);
    window
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_material_follows_the_active_theme() {
        let mut settings = ThemeSettings::default();
        let vibrant = window_options(&settings, ThemeVariant::Dark);
        assert_eq!(
            vibrant.material,
            WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)
        );
        assert_eq!(vibrant.min_size, Some(Size::new(800.0, 560.0)));
        assert_eq!(vibrant.persistence_key.as_deref(), Some("octoii.main"));
        assert_eq!(
            vibrant.titlebar,
            TitlebarStyle::HiddenInset {
                traffic_light_offset: Some(point(16.0, 16.0)),
            }
        );

        settings.dark.palette.opaque_windows = true;
        assert_eq!(
            window_options(&settings, ThemeVariant::Dark).material,
            WindowMaterial::Opaque
        );
        assert_eq!(
            window_options(&settings, ThemeVariant::Light).material,
            WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)
        );
    }
}
