use octara::prelude::*;
use octara_kit::{
    KitLocale,
    headless::{DialogState, close::close_button},
    icon_button,
};

use super::theme_portal;

pub(crate) fn modal<V: IntoView + 'static>(
    id: &'static str,
    title: &'static str,
    state: DialogState,
    mut content: impl FnMut(&mut BuildCx<'_>) -> V + 'static,
) -> View {
    let owner = el().position(Position::Absolute).size(0.0).a11y_hidden();
    state
        .root(owner, move |b| {
            let viewport = b.viewport();
            let close_label = KitLocale::get(b).close;
            let panel = state.panel(
                col()
                    .test_id(id)
                    .w(rel(1.0))
                    .max_w(480)
                    .min_w(0)
                    .style_with(move |r, p| p.max_h((r.get(viewport).height - 32.0).max(0.0)))
                    .rounded(RadiusToken::Lg)
                    .border(1)
                    .border_color(ColorToken::Border)
                    .bg(ColorToken::SurfaceElevated)
                    .text_color(ColorToken::Text)
                    .shadow(ShadowToken::Xl)
                    .child(
                        row()
                            .w(rel(1.0))
                            .min_w(0)
                            .shrink(0.0)
                            .align(AlignItems::Center)
                            .gap(sp(3.0))
                            .p(sp(4.0))
                            .child(
                                state.title(
                                    text(title)
                                        .test_id(format!("{id}-title"))
                                        .level(2)
                                        .grow(1.0)
                                        .basis(0.0)
                                        .min_w(0.0)
                                        .text_weight(600),
                                ),
                            )
                            .child(
                                close_button(icon_button(octara_icons::X, close_label))
                                    .test_id(format!("{id}-close")),
                            ),
                    )
                    .child(
                        col()
                            .test_id(format!("{id}-body"))
                            .w(rel(1.0))
                            .min_w(0)
                            .shrink(1.0)
                            .overflow_y(Overflow::Scroll)
                            .gap(sp(3.0))
                            .px(sp(4.0))
                            .pb(sp(4.0))
                            .child(content(b)),
                    ),
            );
            theme_portal(
                b,
                col()
                    .position(Position::Absolute)
                    .inset(sp(0.0))
                    .size(rel(1.0))
                    .p(sp(4.0))
                    .align(AlignItems::Center)
                    .justify(JustifyContent::Center)
                    .child(
                        state.backdrop(
                            el().test_id(format!("{id}-scrim"))
                                .position(Position::Absolute)
                                .inset(sp(0.0))
                                .size(rel(1.0))
                                .bg(Color::BLACK.multiply_alpha(0.35)),
                        ),
                    )
                    .child(panel),
            )
        })
        .into_view()
}
