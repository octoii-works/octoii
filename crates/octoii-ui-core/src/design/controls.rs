//! Reusable minimal interactive primitives shared across the entire UI.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    button,
    headless::{Choice, RadioGroupState},
    slider, switch,
};

use crate::{
    App,
    design::{
        surface::hairline_divider,
        tokens::{NAV_ROW_HEIGHT, RADIUS_SM, SPACE_1, SPACE_2, SPACE_3, SPACE_4},
        workbench::telemetry,
    },
    theme::{DIFF_ADDED, DIFF_REMOVED},
};

pub fn surface_control<C>(control: El<C>) -> El<C> {
    control
        .bg(ColorToken::Surface)
        .border_color(ColorToken::Border)
        .text_color(ColorToken::Text)
}

/// Quiet navigation / menu row used in sidebar, settings nav, and popovers.
pub fn nav_row(content: El) -> El {
    button("")
        .sm()
        .ghost()
        .build()
        .child(content)
        .justify(JustifyContent::Start)
        .rounded(RADIUS_SM)
        .px(SPACE_2 + 2.0)
        .min_h(NAV_ROW_HEIGHT)
        .text_size(13.0)
        .text_weight(400)
        .text_color(ColorToken::Text)
}

/// Compact selectable list row used in panel file/diff lists and pickers.
pub fn list_row(content: El) -> El {
    button("")
        .sm()
        .ghost()
        .build()
        .child(content)
        .min_w(0.0)
        .justify(JustifyContent::Start)
        .text_weight(400)
}

/// Quiet secondary metadata caption.
pub fn muted_text(content: impl IntoText) -> El {
    text(content)
        .text_size(12.0)
        .text_color(ColorToken::TextMuted)
}

pub fn quiet_text(content: impl IntoText) -> El {
    muted_text(content).text_size(11.5)
}

pub fn thread_link(app: App, id: &str) -> El {
    let id = id.to_owned();
    let read_id = id.clone();
    button(move |r: &mut ReadCx<'_>| {
        r.with_row(app.data.summaries, &read_id, |thread| {
            thread
                .map(|thread| thread.title.clone())
                .unwrap_or_else(|| read_id.clone())
        })
    })
    .sm()
    .ghost()
    .build()
    .test_id(format!("thread-link-{id}"))
    .max_w(rel(1.0))
    .min_w(0.0)
    .max_lines(1)
    .text_overflow(TextOverflow::Ellipsis)
    .align_self(AlignItems::Start)
    .on_press(move |w| app.select(w, &id))
}

/// Frameless setting row with crisp proximity (title + muted subtitle tight on left,
/// control right-aligned) designed to stack over hairline dividers.
pub fn setting_row(label: &'static str, description: &'static str, control: impl IntoView) -> El {
    row()
        .align(AlignItems::Center)
        .wrap(FlexWrap::Wrap)
        .gap_x(SPACE_4)
        .gap_y(SPACE_2)
        .min_w(0.0)
        .py(11.0)
        .child(
            col()
                .grow(1.0)
                .basis(180.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(label).text_size(14.0).text_weight(500))
                .child(
                    text(description)
                        .text_size(12.5)
                        .text_color(ColorToken::TextMuted),
                ),
        )
        .child(
            row()
                .ml(Length::Auto)
                .align(AlignItems::Center)
                .max_w(rel(1.0))
                .child(control),
        )
}

/// Compact key-value setting row (e.g., keyboard shortcuts) without description.
pub fn compact_setting_row(label: impl IntoText, control: impl IntoView) -> El {
    row()
        .align(AlignItems::Center)
        .gap(SPACE_3)
        .min_w(0.0)
        .py(10.0)
        .child(text(label).text_size(13.5).grow(1.0).min_w(0.0))
        .child(control)
}

/// Clean frameless vertical list separated solely by subtle 1px hairlines.
pub fn setting_list(rows: impl IntoIterator<Item = El>) -> El {
    let mut list = col().min_w(0.0);
    for (index, entry) in rows.into_iter().enumerate() {
        if index > 0 {
            list = list.child(hairline_divider());
        }
        list = list.child(entry);
    }
    list
}

/// Canonical `+added −removed` diff counter shared by header, sidebar, details, and panel.
pub fn diff_badge(added: u64, removed: u64) -> El {
    row()
        .shrink(0.0)
        .gap(SPACE_1)
        .text_size(FontSizeToken::Xs)
        .children(
            (added > 0 || removed == 0)
                .then(|| telemetry(format!("+{added}")).text_color(DIFF_ADDED)),
        )
        .children((removed > 0).then(|| telemetry(format!("−{removed}")).text_color(DIFF_REMOVED)))
}

/// Quiet tinted status pill (e.g., "Waiting for you").
pub fn status_pill(tone: ColorToken, glyph: icons::LucideIcon, label: &'static str) -> El {
    row()
        .shrink(0.0)
        .h(22.0)
        .px(SPACE_2)
        .gap(SPACE_1)
        .align(AlignItems::Center)
        .rounded(Radius::Full)
        .bg(tone.alpha(0.14))
        .text_color(tone)
        .child(icon(glyph.into()).size(12.0).a11y_hidden())
        .child(text(label).text_size(11.5).text_weight(500).a11y_hidden())
}

/// Minimal pill switch matching native macOS aesthetics.
pub fn switch_control(app: App, label: &'static str, id: &'static str, value: Binding<bool>) -> El {
    switch(value)
        .test_id(id)
        .label(label)
        .build()
        .style_with(move |r, style| {
            if r.get(app.appearance.reduce_motion) {
                style.motion_instant()
            } else {
                style.motion_tactile()
            }
        })
}

/// Quiet segmented control (e.g., System | On | Off, Color | +/-).
pub fn segmented_control<T: Copy + Eq + 'static, const N: usize>(
    b: &mut BuildCx<'_>,
    label: &'static str,
    value: Binding<T>,
    choices: [(T, &'static str, &'static str); N],
) -> El {
    let selected = b.binding(
        move |r| {
            let value = r.get(value);
            choices
                .iter()
                .find(|(choice, _, _)| *choice == value)
                .map(|(_, _, id)| *id)
        },
        move |w, selected| {
            if let Some((choice, _, _)) = choices.iter().find(|(_, _, id)| Some(*id) == selected) {
                w.set(value, *choice);
            }
        },
    );
    let options = b.list_from(choices.map(|(_, label, id)| (id, Choice::new(label))));
    let state = RadioGroupState::new(b, options.read_only(), selected);
    state
        .group(row().gap(2.0).label(label))
        .child(View::fragment(choices.map(|(_, label, id)| {
            state
                .radio(
                    button(label)
                        .sm()
                        .ghost()
                        .build()
                        .test_id(id)
                        .rounded(Radius::Full)
                        .px(10.0)
                        .py(0.0)
                        .min_h(26.0)
                        .when(State::CHECKED, |style| {
                            style.bg(ColorToken::SurfaceSelected)
                        }),
                    id,
                )
                .into_view()
        })))
}

/// Clean continuous slider with subtle track and circular thumb.
pub fn slider_control(
    b: &mut BuildCx<'_>,
    id: &'static str,
    label: &'static str,
    value: Binding<f64>,
) -> El {
    slider(value)
        .range(0.0, 100.0)
        .step(1.0)
        .test_id(id)
        .label(label)
        .w(140.0)
        .build(b)
}
