//! Octoii's native Session and Proc workbench and display Stage.

#[cfg(unix)]
pub mod approval;
#[cfg(unix)]
mod display_scene;
#[cfg(unix)]
mod entry_view;
#[cfg(unix)]
pub mod stage;
#[cfg(unix)]
pub mod workbench;
pub mod workbench_model;

/// Builds one native window for the daemon-backed display host.
#[cfg(unix)]
pub fn app_with_display(display: stage::DisplayMount) -> octara::AppDefinition {
    use octara::prelude::*;

    let options = WindowOptions {
        presentation: WindowPresentation {
            title: "Octoii".into(),
            ..WindowPresentation::default()
        },
        persistence_key: Some("octoii.main".into()),
        min_size: Some(Size::new(640.0, 400.0)),
        ..WindowOptions::default()
    };
    AppDefinition::new().window(WindowDefinition::new(options, move |b| {
        let stage = stage::StageView::bind(b, display.clone());
        let workbench = workbench::mount(b, display.workbench.clone());
        vstack()
            .fill()
            .child(show(
                move |r| !stage.visible(r),
                move |b| workbench.view(b, stage),
            ))
            .child(stage.view(display, workbench))
            .child(workbench.security_surface(b))
    }))
}
