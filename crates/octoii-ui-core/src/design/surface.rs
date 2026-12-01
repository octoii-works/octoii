//! Workbench separators, popovers and shared page chrome.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Separator, button, separator, theme::parts::popup_surface};

use crate::{
    App,
    design::navigation::history_controls,
    design::tokens::{HEADER_HEIGHT, SUB_TOOLBAR_HEIGHT},
    design::workbench::Border,
};

pub fn hairline_divider() -> Separator {
    separator().bg(ColorToken::BorderSubtle)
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
            .bg(ColorToken::Background),
    )
}

pub fn popover_frame() -> El {
    popup_surface(col()).contain_content().p(0.0).gap(0.0)
}

pub fn picker_trigger(leading: Option<El>, caption: impl IntoText, variant: ButtonVariant) -> El {
    let trigger = button(caption)
        .sm()
        .variant(variant)
        .style_label(|style| style.max_lines(1).text_overflow(TextOverflow::Ellipsis))
        .trailing(icon(icons::CHEVRON_DOWN.into()).size(12.0));
    match leading {
        Some(leading) => trigger.leading(leading).build(),
        None => trigger.build(),
    }
}

/// Frameless pure-text ghost trigger without caret icon chrome.
pub fn ghost_trigger(caption: impl IntoText) -> El {
    button(caption)
        .sm()
        .ghost()
        .style_label(|style| style.max_lines(1).text_overflow(TextOverflow::Ellipsis))
        .build()
        .border(0.0)
        .bg(Color::TRANSPARENT)
        .hover(|style| style.bg(Color::TRANSPARENT).text_color(ColorToken::Text))
        .when(State::PRESSED, |style| style.bg(Color::TRANSPARENT))
}

pub fn toolbar_bar() -> El {
    row()
        .align(AlignItems::Center)
        .shrink(0.0)
        .min_h(SUB_TOOLBAR_HEIGHT)
        .min_w(0.0)
        .gap_2()
        .px_3()
        .py(sp(1.5))
}

pub fn section_heading(title: &'static str) -> El {
    text(title)
        .role(Role::Heading)
        .level(3)
        .text_sm()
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
                .gap_3()
                .style_with(move |r, style| {
                    let chrome = r.get(app.layout.chrome_padding);
                    let docked_sidebar = !r.get(app.layout.compact)
                        && r.get(app.layout.sidebar_open)
                        && !r.get(app.layout.main_zoomed);
                    let left = if docked_sidebar { 0.0 } else { chrome.left };
                    style
                        .min_h(HEADER_HEIGHT.max(chrome.bottom))
                        .pl(24.0 + left)
                        .pr(24.0 + chrome.right)
                })
                .child(history_controls(
                    "navigation",
                    app.layout.workspace,
                    move |w, step| app.travel(w, step),
                ))
                .child(
                    text(title)
                        .id("workbench-route-focus")
                        .focusable()
                        .tab_index(-1)
                        .role(Role::Heading)
                        .level(1)
                        .text_base()
                        .text_weight(600),
                ),
        )
        .child(hairline_divider())
}
