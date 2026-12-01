//! Extensions settings section (Skills & MCP).

use octara::prelude::*;
use octoii_ui_core::App;

use super::super::LeaveGuard;

pub(crate) fn skills(b: &mut BuildCx<'_>, app: App, guard: LeaveGuard) -> El {
    crate::integrations::skills(b, app, guard)
}

pub(crate) fn mcp(b: &mut BuildCx<'_>, app: App, guard: LeaveGuard) -> El {
    crate::integrations::mcp(b, app, guard)
}
