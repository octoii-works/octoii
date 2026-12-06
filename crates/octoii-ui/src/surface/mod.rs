//! Shared rendering dispatch for Session panes and Peek.

use octara::prelude::*;
use octoii_client::rpc::MountedBlock;
use octoii_core::BlockKind;

use crate::{
    chrome::{Shell, WindowMount},
    model::PaneContent,
};

mod attachments;
mod browser;
mod directives;
pub(crate) mod doc;
mod model_menu;
mod scene;
mod vt;

pub(crate) fn render(
    b: &mut BuildCx<'_>,
    shell: Shell,
    pane: &PaneContent,
    mounted: Option<&MountedBlock>,
    host: &WindowMount,
    peek: bool,
) -> El {
    match pane.kind {
        BlockKind::Terminal(_) => vt::view(b, shell, mounted, host.terminal()),
        BlockKind::Agent(_) => match pane.instance {
            Some(instance) => {
                shell
                    .document()
                    .render(b, pane.block.session_id, instance, shell, peek)
            }
            None => text("Agent unavailable"),
        },
        BlockKind::Browser(_) => browser::view(b, shell, mounted, host.browser()),
        _ => mounted.map_or_else(
            || text("Block unavailable"),
            |block| doc::DocBlock::mounted(block, shell),
        ),
    }
}
