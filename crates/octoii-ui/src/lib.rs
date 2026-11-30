//! Shared Octoii workspace and conversation UI.

mod approval;
mod composer;
mod details;
mod palette;
mod selection;
mod shell;
mod sidebar;
mod thread;

use std::sync::Arc;

use octara::prelude::*;
use octoii_client::RuntimeHandle;

use theme::{ThemeSettings, ThemeVariant};

pub use composer::DraftCarets;
pub use octoii_ui_core::{
    App, BrowserSnapshotCallback, PlatformBridge, ThreadNotification, ThreadNotificationKind,
    WorkspaceDestination, theme,
};
use octoii_ui_core::{Section, bridge, design, prose};
use octoii_ui_settings::{automations, settings};
use octoii_ui_views::{cards, panel, views};
pub use selection::{set_window_active, sync_reply_selection};

/// Builds one native Octara window backed by the supplied runtime connection.
pub fn app(runtime: RuntimeHandle, platform: Arc<dyn PlatformBridge>) -> AppDefinition {
    let settings = platform.load_theme().unwrap_or_default();
    let window = window_options(&settings, ThemeVariant::Light);
    let splitter_width = if window.touch { 44.0 } else { 7.0 };
    AppDefinition::new().window(WindowDefinition::new(window, move |b| {
        shell::root(b, runtime, platform, settings, splitter_width)
    }))
}

fn window_options(settings: &ThemeSettings, system: ThemeVariant) -> WindowOptions {
    let mut window = WindowOptions {
        presentation: WindowPresentation {
            title: "Octoii".into(),
            theme: settings.theme(system),
            material: theme::window_material(settings.active(system).palette.opaque_windows),
            ..WindowPresentation::default()
        },
        titlebar: TitlebarStyle::HiddenInset {
            traffic_light_offset: Some(point(16.0, 16.0)),
        },
        min_size: Some(Size::new(800.0, 560.0)),
        persistence_key: Some("octoii.main".into()),
        touch: cfg!(target_os = "ios"),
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
            vibrant.presentation.material,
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
            window_options(&settings, ThemeVariant::Dark)
                .presentation
                .material,
            WindowMaterial::Opaque
        );
        assert_eq!(
            window_options(&settings, ThemeVariant::Light)
                .presentation
                .material,
            WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)
        );
    }
}
