//! Octoii’s native Session and Proc interface.

#[cfg(unix)]
pub mod approval;
#[cfg(unix)]
pub mod chrome;
pub mod design;
pub mod directives;
pub mod model;
#[cfg(unix)]
mod picker;
pub mod settings;
#[cfg(unix)]
mod surface;

#[cfg(unix)]
pub use chrome::WindowMount;

#[cfg(unix)]
pub fn app(mount: WindowMount) -> octara::AppDefinition {
    desktop_app(
        mount,
        &design::appearance::ClientAppearancePrefs::default(),
        design::theme::ColorScheme::Light,
    )
}

#[cfg(unix)]
pub fn desktop_app(
    mount: WindowMount,
    appearance: &design::appearance::ClientAppearancePrefs,
    scheme: design::theme::ColorScheme,
) -> octara::AppDefinition {
    use octara::prelude::*;

    let options = WindowOptions {
        presentation: appearance.presentation(scheme, "Octoii"),
        titlebar: TitlebarStyle::HiddenInset {
            // The native 14-point buttons share the 42-point toolbar's center.
            traffic_light_offset: Some(Point::new(16., 14.)),
        },
        persistence_key: Some("octoii.main".into()),
        min_size: Some(Size::new(640., 400.)),
        viewport: WindowViewport::new(Size::new(1360., 896.), 1.),
        ..WindowOptions::default()
    };
    AppDefinition::new().window(WindowDefinition::new(options, move |b| {
        let root = chrome::mount(b, mount.clone());
        design::theme::window_backdrop(b, root)
    }))
}
