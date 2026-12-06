//! The platform host supplies the observer and controller of the real VT.

use octara::prelude::*;
use octoii_client::rpc::MountedBlock;

pub(super) fn view(
    b: &mut BuildCx<'_>,
    mounted: Option<&MountedBlock>,
    host: Option<&crate::chrome::TerminalRenderer>,
) -> El {
    match (mounted, host) {
        (Some(block), Some(render)) => render(b, &block.pane),
        _ => text("Terminal is not attached"),
    }
}
