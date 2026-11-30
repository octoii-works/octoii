//! Workbench separators, popovers and shared page chrome.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Separator, button, separator, theme::parts::popup_surface};

use crate::{
    App, Section,
    design::tokens::{HEADER_HEIGHT, RADIUS_SM, SPACE_2, SPACE_3, SPACE_6, SUB_TOOLBAR_HEIGHT},
    design::workbench::{Border, HAIRLINE},
};

pub fn hairline_divider() -> Separator {
    separator().bg(HAIRLINE)
}

pub fn vertical_divider() -> El {
    el().w(1.0).shrink(0.0).a11y_hidden().bg(HAIRLINE)
}

#[ui]
pub fn inspector_surface(width: f32) -> El {
    Border::Hairline.apply(
        col()
            .align_self(AlignItems::Start)
            .shrink(0.0)
            .w(width)
            .min_w(0.0)
            .rounded_concentric()
            .material(MaterialToken::Elevated),
    )
}

pub fn popover_frame() -> El {
    popup_surface(col())
        .style_patch(&popover_style())
        .p(0.0)
        .gap(0.0)
}

pub fn popover_style() -> StylePatch {
    StylePatch::default()
        .contain_content()
        .material(MaterialToken::Elevated)
        .rounded_concentric()
        .border_color(HAIRLINE)
}

pub fn picker_trigger(leading: Option<El>, caption: impl IntoText, variant: ButtonVariant) -> El {
    button("")
        .sm()
        .variant(variant)
        .build()
        .child(
            row()
                .align(AlignItems::Center)
                .gap(4.0)
                .children(leading)
                .child(
                    text(caption)
                        .min_w(0.0)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis),
                )
                .child(
                    icon(icons::CHEVRON_DOWN.into())
                        .size(10.0)
                        .shrink(0.0)
                        .text_color(ColorToken::TextMuted.alpha(0.55))
                        .a11y_hidden(),
                ),
        )
        .min_w(0.0)
        .h(26.0)
        .px(6.0)
        .rounded(RADIUS_SM)
        .text_weight(450)
        .text_size(12.0)
        .text_color(ColorToken::Text)
}

pub fn toolbar_bar() -> El {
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

pub fn section_heading(title: &'static str) -> El {
    text(title)
        .role(Role::Heading)
        .level(3)
        .text_size(13.0)
        .text_weight(600)
}

/// Calm top-level feature page shell (Automations, Skills & MCP) with native
/// titlebar clearance and generous whitespace.
pub fn feature_page(app: App, title: &'static str, id: &'static str) -> El {
    col()
        .test_id(id)
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .scroll_policy(ScrollPolicy {
            axes: ScrollAxes::Y,
            ..ScrollPolicy::default()
        })
        .child(
            row()
                .window_drag_region(true)
                .shrink(0.0)
                .align(AlignItems::Center)
                .gap(SPACE_3)
                .style_with(move |r, style| {
                    let chrome = r.get(app.layout.chrome_padding);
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
                    button("")
                        .sm()
                        .ghost()
                        .build()
                        .child(
                            row()
                                .align(AlignItems::Center)
                                .gap(SPACE_2)
                                .child(icon(icons::ARROW_LEFT.into()).size(14.0).a11y_hidden())
                                .child(text("Back").text_size(13.0)),
                        )
                        .text_color(ColorToken::TextMuted)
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
        .child(hairline_divider())
}
