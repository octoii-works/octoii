//! Workspace views, inline previews, and the right panel.

pub mod cards;
pub mod panel;
pub mod views;

use octara::prelude::BuildCx;
use octoii_ui_core::{App, prose};

pub fn provide_prose(b: &mut BuildCx<'_>, app: App, thread: &str) {
    let panel = panel::PanelState::from_context(b);
    prose::provide(
        b,
        app,
        thread,
        cards::inline_view_card,
        move |w, thread, target| {
            panel::open_peek(w, app, panel, thread, target);
        },
    );
}
