//! The platform host supplies the observer and controller of the real VT.

use octara::prelude::*;
use octoii_client::rpc::MountedBlock;

use crate::{
    chrome::{Shell, TerminalRenderer},
    design::appearance::TerminalAppearanceKey,
};

pub(super) fn view(
    b: &mut BuildCx<'_>,
    shell: Shell,
    mounted: Option<&MountedBlock>,
    host: Option<&TerminalRenderer>,
) -> El {
    match (mounted, host) {
        (Some(block), Some(render)) => {
            b.provide_env::<TerminalAppearanceKey>(shell.appearance.read_only());
            render(b, &block.pane)
        }
        _ => text("Terminal is not attached"),
    }
}
