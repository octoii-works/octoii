//! Settings, automations, and integrations surfaces for the Octoii UI.

pub mod automations;
mod integrations;
pub mod settings;

use octara::prelude::*;
use octoii_ui_core::design::primitives::ActionButton;

fn action_button(label: &'static str, click: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    ActionButton::subtle(label).on_press(click).build()
}
