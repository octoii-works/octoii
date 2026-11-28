//! Durable Skills and live MCP servers.

mod mcp;
mod skills;

use octara::prelude::*;
use octoii_ui_core::{
    App,
    design::{surface::hairline_divider, tokens::SPACE_4},
};

pub(super) fn integrations(b: &mut BuildCx<'_>, app: App) -> El {
    col()
        .min_w(0.0)
        .gap(SPACE_4)
        .child(skills::skills(b, app))
        .child(hairline_divider())
        .child(mcp::mcp(b, app))
}
