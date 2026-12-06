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
#[cfg(unix)]
mod surface;

#[cfg(unix)]
pub use chrome::WindowMount;

#[cfg(unix)]
pub fn app(mount: WindowMount) -> octara::AppDefinition {
    use octara::prelude::*;

    let options = WindowOptions {
        presentation: WindowPresentation {
            title: "Octoii".into(),
            ..WindowPresentation::default()
        },
        titlebar: octara::model::window::TitlebarStyle::HiddenInset {
            traffic_light_offset: None,
        },
        persistence_key: Some("octoii.main".into()),
        min_size: Some(Size::new(640., 400.)),
        ..WindowOptions::default()
    };
    AppDefinition::new().window(WindowDefinition::new(options, move |b| {
        chrome::mount(b, mount.clone())
    }))
}
