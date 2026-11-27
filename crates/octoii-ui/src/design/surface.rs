//! Minimal surface primitives: hairlines, floating cards, popovers, and page shells.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Size as ControlSize, parts::button_part, separator};

use crate::{
    App, Section,
    design::tokens::{
        HEADER_HEIGHT, RADIUS_LG, RADIUS_MD, SPACE_2, SPACE_3, SPACE_6, SUB_TOOLBAR_HEIGHT,
    },
    shell::chrome_padding,
    theme::POPOVER,
};

pub(crate) fn themed_color(app: App, token: ColorToken) -> impl FnMut(&mut ReadCx<'_>) -> Color {
    move |r| app.color(r, token)
}

pub(crate) fn hairline_divider(app: App) -> El {
    separator().bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border).multiply_alpha(0.65))
}

pub(crate) fn vertical_divider(app: App) -> El {
    el().w(1.0)
        .shrink(0.0)
        .a11y_hidden()
        .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border).multiply_alpha(0.65))
}

/// Elevated floating card shell (used by `DetailsFloat` and transient overlays).
pub(crate) fn floating_card(app: App, width: f32) -> El {
    col()
        .align_self(AlignItems::Start)
        .shrink(0.0)
        .w(width)
        .min_w(0.0)
        .rounded(RADIUS_LG)
        .shadow(ShadowToken::Lg)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| {
            app.color(r, ColorToken::Border).multiply_alpha(0.75)
        })
        .bg(themed_color(app, POPOVER))
}

pub(crate) fn popover_frame(app: App) -> El {
    col()
        .rounded(RADIUS_MD)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| {
            app.color(r, ColorToken::Border).multiply_alpha(0.8)
        })
        .bg(themed_color(app, POPOVER))
        .text_color(themed_color(app, ColorToken::Text))
        .shadow(ShadowToken::Lg)
}

pub(crate) fn toolbar_bar() -> El {
    row()
        .align(AlignItems::Center)
        .shrink(0.0)
        .min_h(SUB_TOOLBAR_HEIGHT)
        .min_w(0.0)
        .gap(SPACE_2)
        .px(SPACE_3)
        .py(SPACE_1_HALF)
}

const SPACE_1_HALF: f32 = 6.0;

pub(crate) fn section_heading(title: &'static str) -> El {
    text(title)
        .role(Role::Heading)
        .level(3)
        .text_size(13.0)
        .text_weight(600)
}

/// Calm top-level feature page shell (Automations, Skills & MCP) with native
/// titlebar clearance and generous whitespace.
pub(crate) fn feature_page(
    b: &mut BuildCx<'_>,
    app: App,
    title: &'static str,
    id: &'static str,
) -> El {
    let chrome = chrome_padding(b);
    col()
        .test_id(id)
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .overflow_y(Overflow::Scroll)
        .child(
            row()
                .window_drag_region(true)
                .shrink(0.0)
                .align(AlignItems::Center)
                .gap(SPACE_3)
                .style_with(move |r, style| {
                    let chrome = r.get(chrome);
                    let left = if r.get(app.layout.compact) || !r.get(app.layout.sidebar_open) {
                        chrome.left
                    } else {
                        0.0
                    };
                    style
                        .min_h(HEADER_HEIGHT.max(chrome.bottom))
                        .pl(SPACE_6 + left)
                        .pr(SPACE_6 + chrome.right)
                })
                .child(
                    button_part(
                        row()
                            .align(AlignItems::Center)
                            .gap(SPACE_2)
                            .child(icon(icons::ARROW_LEFT.into()).size(14.0).a11y_hidden())
                            .child(text("Back").text_size(13.0)),
                        ControlSize::Sm,
                        ButtonVariant::Ghost,
                    )
                    .text_color(themed_color(app, ColorToken::TextMuted))
                    .on_press(move |w| app.navigate(w, Section::Thread)),
                )
                .child(
                    text(title)
                        .role(Role::Heading)
                        .level(1)
                        .text_size(16.0)
                        .text_weight(600),
                ),
        )
        .child(hairline_divider(app))
}
