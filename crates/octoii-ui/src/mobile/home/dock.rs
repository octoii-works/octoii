//! Compact Home bottom 3-piece Liquid Glass thumb dock (`[⚙]` `[🔍|≡]` `[👁]`) and filter bar.

use octara::prelude::*;
use octara_native::search_field;

use crate::design::{
    primitives::{GlassSurface, glass_circle_button},
    symbols,
    theme::tokens,
};

use crate::overview::OverviewControls;

/// Optional native `SearchField` bar (0ms local filter; hidden by default to keep chrome quiet).
#[ui]
pub(crate) fn native_filter_bar(
    build: &mut BuildCx<'_>,
    controls: OverviewControls,
    input_id: &'static str,
) -> El {
    let binding = build.binding(
        move |read| read.get(controls.filter_text),
        move |write, next| write.set(controls.filter_text, next),
    );
    hstack()
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(4.0)),
            Some(Length::Px(12.0)),
            Some(Length::Px(6.0)),
            Some(Length::Px(12.0)),
        ]))
        .child(
            search_field(binding)
                .test_id(input_id)
                .placeholder("Filter sessions…")
                .label("Filter sessions")
                .build(build)
                .fill_width(),
        )
}

/// Compact Home bottom thumb zone: three floating Liquid Glass controls (`[⚙]` `[🔍|≡]` `[👁]`).
#[ui]
pub(crate) fn compact_bottom_dock(
    _build: &mut BuildCx<'_>,
    controls: OverviewControls,
    vibrant: ReadSignal<bool>,
    horizontal_pad: f32,
    insets: ReadSignal<crate::design::metrics::SafeInsets>,
    on_open_settings: impl Fn(&mut WriteCx<'_>) + 'static,
    on_toggle_filter_menu: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let focused_active = move |read: &mut ReadCx<'_>| read.get(controls.focused_only);
    let filter_open = move |read: &mut ReadCx<'_>| read.get(controls.show_filter_bar);
    let glass = GlassSurface::new(vibrant, 1);

    hstack()
        .test_id("compact-home-dock")
        .fill_width()
        .shrink(0.0)
        .style_with(move |read, style| {
            let safe = read.get(insets);
            style.padding(Edges::from([
                Some(Length::Px(8.0)),
                Some(Length::Px(horizontal_pad + safe.right)),
                Some(Length::Px(safe.bottom_clearance().max(14.0))),
                Some(Length::Px(horizontal_pad + safe.left)),
            ]))
        })
        .align(Align::Center)
        .distribute(Distribute::Between)
        .child(glass_circle_button(
            symbols::gear(),
            "Settings",
            "compact-settings-button",
            44.0,
            18.0,
            glass,
            on_open_settings,
        ))
        .child(
            hstack()
                .spacing(10.0)
                .align(Align::Center)
                .child(
                    hstack()
                        .height(44.0)
                        .corner_radius(22.0)
                        .padding(Edges::horizontal(6.0))
                        .spacing(4.0)
                        .style_with(move |read, style| glass.apply(read, style))
                        .align(Align::Center)
                        .child(
                            hstack()
                                .test_id("compact-search-toggle")
                                .semantic_role(SemanticRole::Button)
                                .label("Filter sessions")
                                .width(34.0)
                                .height(34.0)
                                .corner_radius(17.0)
                                .align(Align::Center)
                                .distribute(Distribute::Center)
                                .cursor(CursorStyle::PointingHand)
                                .style_with(move |read, style| {
                                    if filter_open(read) {
                                        style.background(tokens::GLASS_CHIP)
                                    } else {
                                        style
                                    }
                                })
                                .on_tap(move |write| {
                                    let open = !write.get(controls.show_filter_bar);
                                    write.set(controls.show_filter_bar, open);
                                    if !open {
                                        write.set(controls.filter_text, String::new());
                                    }
                                })
                                .child(
                                    icon(symbols::search())
                                        .size(16.0)
                                        .foreground(ColorToken::Label)
                                        .decorative(),
                                ),
                        )
                        .child(
                            hstack()
                                .width(1.0)
                                .height(18.0)
                                .background(ColorToken::Separator)
                                .decorative(),
                        )
                        .child(
                            hstack()
                                .test_id("compact-group-toggle")
                                .semantic_role(SemanticRole::Button)
                                .label("Grouping and filters")
                                .width(34.0)
                                .height(34.0)
                                .corner_radius(17.0)
                                .align(Align::Center)
                                .distribute(Distribute::Center)
                                .cursor(CursorStyle::PointingHand)
                                .on_tap(on_toggle_filter_menu)
                                .child(
                                    icon(symbols::filter_lines())
                                        .size(16.0)
                                        .foreground(ColorToken::Label)
                                        .decorative(),
                                ),
                        ),
                )
                .child(
                    hstack()
                        .test_id("compact-focus-toggle")
                        .semantic_role(SemanticRole::Button)
                        .label("Focused sessions")
                        .selected(focused_active)
                        .width(44.0)
                        .height(44.0)
                        .corner_radius(22.0)
                        .align(Align::Center)
                        .distribute(Distribute::Center)
                        .cursor(CursorStyle::PointingHand)
                        .style_with(move |read, style| {
                            if focused_active(read) {
                                style
                                    .background(ColorToken::Accent)
                                    .border(0.5)
                                    .border_color(ColorToken::Accent)
                            } else {
                                glass.apply(read, style)
                            }
                        })
                        .on_tap(move |write| {
                            let next = !write.get(controls.focused_only);
                            write.set(controls.focused_only, next);
                        })
                        .child(
                            icon(symbols::eye())
                                .size(18.0)
                                .style_with(move |read, style| {
                                    if focused_active(read) {
                                        style.foreground(ColorToken::OnAccent)
                                    } else {
                                        style.foreground(ColorToken::Label)
                                    }
                                })
                                .decorative(),
                        ),
                ),
        )
}
