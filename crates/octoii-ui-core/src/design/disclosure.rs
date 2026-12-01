//! Minimalist disclosure row and vertical guide-rail branch for tool calls,
//! reasoning traces, and compaction recaps.

use octara::prelude::*;
use octara_kit::disclosure;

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

/// Indented disclosure body aligned with 16 px pure indentation (zero vertical guide rail).
pub fn disclosure_branch(content: impl IntoView) -> El {
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .pl(16.0)
        .mt_1()
        .pb(sp(1.0))
        .gap_2()
        .child(content)
}
