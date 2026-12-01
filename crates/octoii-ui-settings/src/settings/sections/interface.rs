//! Interface & Appearance settings section.

use octara::prelude::*;
use octoii_ui_core::App;

use super::super::{appearance, registry::Setting};

pub(crate) fn interface_control(b: &mut BuildCx<'_>, app: App, setting: &Setting) -> El {
    appearance::control(b, app, setting)
}
