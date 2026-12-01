//! Minimalist disclosure row and vertical guide-rail branch for tool calls,
//! reasoning traces, and compaction recaps.

use octara::prelude::*;
use octara_kit::disclosure;

use crate::design::tokens::{SPACE_1, SPACE_2, SPACE_3};

/// A disclosure whose trigger sits flush on the transcript's reading axis.
pub fn disclosure_row<V: IntoView + 'static>(
    b: &mut BuildCx<'_>,
    id: &str,
    open: Binding<bool>,
    header: impl IntoView,
    content: impl FnMut(&mut BuildCx<'_>) -> V + 'static,
) -> El {
    disclosure(open)
        .id(id)
        .w(rel(1.0))
        .min_w(0.0)
        .header(header)
        .haptic(HapticToken::ImpactLight)
        .style_trigger(|style| {
            style
                .align_self(AlignItems::Start)
                .min_w(0.0)
                .max_w(rel(1.0))
                .justify(JustifyContent::Start)
                .pl(0.0)
        })
        .style_panel(|style| style.min_w(0.0))
        .content(content)
        .build(b)
}

/// Indented vertical guide rail aligned under the disclosure chevron.
pub fn disclosure_branch(content: impl IntoView) -> El {
    row()
        .w(rel(1.0))
        .min_w(0.0)
        .ml(6.5)
        .mt(SPACE_1)
        .pb(SPACE_1)
        .gap(SPACE_3)
        .child(
            el().w(1.0)
                .shrink(0.0)
                .bg(ColorToken::Border.alpha(0.55))
                .a11y_hidden(),
        )
        .child(
            col()
                .min_w(0.0)
                .grow(1.0)
                .gap(SPACE_2)
                .pb(SPACE_1)
                .child(content),
        )
}
