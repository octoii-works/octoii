//! Minimalist disclosure row and vertical guide-rail branch for tool calls,
//! reasoning traces, and compaction recaps.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Size, headless::DisclosureState, parts::button_part};

use crate::{
    App,
    design::{
        surface::themed_color,
        tokens::{RADIUS_SM, SPACE_1, SPACE_2, SPACE_3},
    },
};

/// A full-width disclosure container whose trigger sits flush on the reading
/// axis (`pl(0)`) with the semantic icon on the left and a quiet chevron on the
/// right of the label.
pub(crate) fn disclosure_row<V: IntoView + 'static>(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    open: Binding<bool>,
    header: impl IntoView,
    mut content: impl FnMut(&mut BuildCx<'_>) -> V + 'static,
) -> El {
    let disclosure = DisclosureState::new(b, open);
    let content_id = format!("{id}-content");
    let trigger = button_part(
        row()
            .test_id(format!("{id}-trigger"))
            .min_w(0.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::Start)
            .gap(SPACE_1 + 2.0)
            .child(header)
            .child(keyed(
                move |r| disclosure.is_open(r),
                move |_, expanded| {
                    let glyph = if *expanded {
                        icons::CHEVRON_DOWN
                    } else {
                        icons::CHEVRON_RIGHT
                    };
                    icon(glyph.into())
                        .size(11.0)
                        .shrink(0.0)
                        .text_color(move |r: &mut ReadCx<'_>| {
                            app.color(r, ColorToken::TextMuted).multiply_alpha(0.75)
                        })
                        .a11y_hidden()
                },
            )),
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .align_self(AlignItems::Start)
    .min_w(0.0)
    .max_w(rel(1.0))
    .min_h(26.0)
    .pl(0.0)
    .pr(SPACE_2)
    .py(2.0)
    .rounded(RADIUS_SM)
    .text_weight(450)
    .text_color(themed_color(app, ColorToken::TextMuted));

    col()
        .test_id(id.to_owned())
        .role(Role::Group)
        .w(rel(1.0))
        .min_w(0.0)
        .child(disclosure.button(trigger))
        .child(disclosure.panel(move |b| {
            col()
                .test_id(content_id.clone())
                .w(rel(1.0))
                .min_w(0.0)
                .child(content(b))
        }))
}

/// Indented vertical guide rail aligned optically under the 14px trigger icon.
pub(crate) fn disclosure_branch(app: App, content: impl IntoView) -> El {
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
                .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border).multiply_alpha(0.55))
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
