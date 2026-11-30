//! Minimal surface primitives: hairlines, floating cards, popovers, and page shells.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Separator, button, separator, theme::parts::popup_surface};

use crate::{
    App, Section,
    design::tokens::{
        HEADER_HEIGHT, RADIUS_COMPOSER, RADIUS_LG, RADIUS_SM, SPACE_2, SPACE_3, SPACE_6,
        SUB_TOOLBAR_HEIGHT,
    },
    theme::WELL,
};

pub fn hairline_divider() -> Separator {
    separator().bg(ColorToken::Border.alpha(0.65))
}

pub fn vertical_divider() -> El {
    el().w(1.0)
        .shrink(0.0)
        .a11y_hidden()
        .bg(ColorToken::Border.alpha(0.65))
}

/// Elevated floating card shell (used by `DetailsFloat` and transient overlays).
pub fn floating_card(width: f32) -> El {
    col()
        .align_self(AlignItems::Start)
        .shrink(0.0)
        .w(width)
        .min_w(0.0)
        .rounded(RADIUS_LG)
        .shadow(ShadowToken::Lg)
        .border(1.0)
        .border_color(ColorToken::Border.alpha(0.75))
        .glass_regular()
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
        .glass_regular()
        .rounded_concentric()
        .border_color(ColorToken::Border.alpha(0.8))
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

/// Shared frame for the message composer and approval dock.
pub fn floating_dock_card() -> El {
    let light_shadow = BoxShadow::new(0.0, 2.0, Color::new([0.0, 0.0, 0.0, 0.05]))
        .blur_radius(12.0)
        .spread_radius(-2.0);
    let dark_shadow = BoxShadow::new(0.0, 4.0, Color::new([0.0, 0.0, 0.0, 0.22]))
        .blur_radius(18.0)
        .spread_radius(-4.0);
    col()
        .min_w(0.0)
        .rounded(RADIUS_COMPOSER)
        .border(1.0)
        .bg(ColorToken::Surface)
        .border_color(ColorToken::Border.alpha(0.72))
        .shadow([light_shadow])
        .when(When::Dark, |style| {
            style
                .bg(WELL)
                .border_color(ColorToken::Border.alpha(0.55))
                .shadow([dark_shadow])
        })
        .when(State::FOCUS_WITHIN, |style| {
            style.border_color(ColorToken::BorderStrong)
        })
}
