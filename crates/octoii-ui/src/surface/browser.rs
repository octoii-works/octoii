//! Native interaction and the independent, approved document capture projection.

use crate::chrome::{CONTENT, PANE, REGION, pane_test_id};
use octara::prelude::*;
use octoii_client::rpc::MountedBlock;

pub(super) fn view(
    mounted: Option<&MountedBlock>,
    browser: Option<&crate::chrome::BrowserRenderer>,
) -> El {
    let Some((block, document)) = mounted.and_then(|block| Some((block, block.text.as_deref()?)))
    else {
        return text("Preview unavailable");
    };
    // The renderer samples only this verified document layer. The separate
    // platform WebView is never sampled or read back by the screenshot path.
    vstack()
        .relative()
        .grow(1.)
        .min_height(0)
        .min_width(0)
        .child(
            vstack()
                .fill()
                .test_id(pane_test_id(PANE, &block.pane))
                .child(
                    vstack()
                        .fill()
                        .scroll(Axis::Vertical)
                        .test_id(pane_test_id(REGION, &block.pane))
                        .child(
                            text(document.to_owned())
                                .text_wrap(TextWrap::Words)
                                .test_id(pane_test_id(CONTENT, &block.pane)),
                        ),
                ),
        )
        .child(browser.map(|view| view(document).absolute().fill()))
}
