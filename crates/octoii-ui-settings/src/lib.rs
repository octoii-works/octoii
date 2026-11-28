//! Settings, automations, and integrations surfaces for the Octoii UI.

pub mod automations;
mod integrations;
pub mod settings;

use octara::prelude::*;
use octara_kit::{ButtonVariant, Size as ControlSize, button};
use octoii_ui_core::design::controls::surface_control;

fn action_button(label: &'static str, click: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    surface_control(button(label, ControlSize::Sm, ButtonVariant::Secondary)).on_press(click)
}
