//! Shared Octoii workspace and conversation UI.

mod approval;
mod composer;
mod palette;
mod selection;
mod shell;
mod sidebar;
mod thread;

use std::sync::Arc;

use octara::prelude::*;
use octoii_client::RuntimeHandle;

use theme::ThemeSettings;

pub use composer::EditorSelections;
pub use octoii_ui_core::{
    App, PlatformBridge, ThreadNotification, ThreadNotificationKind, WorkspaceDestination, theme,
};
use octoii_ui_core::{WorkspaceRoute, bridge, design, prose};
use octoii_ui_settings::{automations, settings};
use octoii_ui_views::{cards, panel, views};
pub use selection::{set_window_active, sync_reply_selection};

/// Builds one native Octara window backed by the supplied runtime connection.
pub fn app(runtime: RuntimeHandle, platform: Arc<dyn PlatformBridge>) -> AppDefinition {
    let settings = platform.load_theme().unwrap_or_default();
    let window = window_options(&settings);
    AppDefinition::new().window(WindowDefinition::new(window, move |b| {
        shell::root(b, runtime, platform, settings)
    }))
}

fn window_options(settings: &ThemeSettings) -> WindowOptions {
    let material = if settings.window_transparency {
        WindowMaterial::Vibrancy(VibrancyMaterial::UnderWindowBackground)
    } else {
        WindowMaterial::Opaque
    };
    let mut window = WindowOptions {
        presentation: WindowPresentation {
            title: "Octoii".into(),
            theme: settings.theme(settings.appearance.scheme(ColorScheme::Light)),
            material,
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
    fn window_configuration_is_opaque_in_every_scheme() {
        let mut settings = ThemeSettings::default();
        let default = window_options(&settings);
        assert_eq!(default.presentation.material, WindowMaterial::Opaque);
        assert_eq!(default.min_size, Some(Size::new(800.0, 560.0)));
        assert_eq!(default.persistence_key.as_deref(), Some("octoii.main"));
        assert_eq!(
            default.titlebar,
            TitlebarStyle::HiddenInset {
                traffic_light_offset: Some(point(16.0, 16.0)),
            }
        );

        settings.appearance = theme::AppearanceMode::Dark;
        let dark = window_options(&settings);
        assert_eq!(dark.presentation.material, WindowMaterial::Opaque);
        assert_eq!(dark.presentation.theme.scheme, ColorScheme::Dark);

        settings.window_transparency = true;
        let vibrant = window_options(&settings);
        assert_eq!(
            vibrant.presentation.material,
            WindowMaterial::Vibrancy(VibrancyMaterial::UnderWindowBackground)
        );
    }
}
