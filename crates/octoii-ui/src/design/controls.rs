//! Reusable minimal interactive primitives shared across the entire UI.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, Size as ControlSize, button,
    headless::{Choice, RadioGroupState, SliderState, checkbox, range::Range},
    parts::button_part,
};

use crate::{
    App,
    design::{
        surface::hairline_divider,
        tokens::{CONTROL_SM, NAV_ROW_HEIGHT, RADIUS_MD, SPACE_1, SPACE_2, SPACE_3, SPACE_4},
    },
    theme::{DIFF_ADDED, DIFF_REMOVED},
};

pub(crate) fn surface_control<C>(control: El<C>) -> El<C> {
    control
        .bg(ColorToken::Surface)
        .border_color(ColorToken::Border)
        .text_color(ColorToken::Text)
}

pub(crate) fn focus_ring(control: El) -> El {
    control
        .rounded(RADIUS_MD)
        .border(1.0)
        .border_color(Color::TRANSPARENT)
        .when(State::FOCUS_VISIBLE, |style| {
            style.border_color(ColorToken::Focus)
        })
}

/// Quiet navigation / menu row used in sidebar, settings nav, and popovers.
pub(crate) fn nav_row(content: El) -> El {
    button_part(content, ControlSize::Sm, ButtonVariant::Ghost)
        .justify(JustifyContent::Start)
        .rounded(8.0)
        .px(SPACE_2 + 2.0)
        .min_h(NAV_ROW_HEIGHT)
        .text_size(13.0)
        .text_weight(400)
        .text_color(ColorToken::Text)
}

/// Compact selectable list row used in panel file/diff lists and pickers.
pub(crate) fn list_row(content: El) -> El {
    button_part(content, ControlSize::Sm, ButtonVariant::Ghost)
        .min_w(0.0)
        .justify(JustifyContent::Start)
        .text_weight(400)
}

/// Quiet secondary metadata caption.
pub(crate) fn muted_text(content: impl IntoText) -> El {
    text(content)
        .text_size(12.0)
        .text_color(ColorToken::TextMuted)
}

pub(crate) fn quiet_text(content: impl IntoText) -> El {
    muted_text(content).text_size(11.5)
}

pub(crate) fn thread_link(app: App, id: &str) -> El {
    let id = id.to_owned();
    let read_id = id.clone();
    button(
        move |r: &mut ReadCx<'_>| {
            r.with_row(app.data.summaries, &read_id, |thread| {
                thread
                    .map(|thread| thread.title.clone())
                    .unwrap_or_else(|| read_id.clone())
            })
        },
        ControlSize::Sm,
        ButtonVariant::Ghost,
    )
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
pub(crate) fn setting_row(
    label: &'static str,
    description: &'static str,
    control: impl IntoView,
) -> El {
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
pub(crate) fn compact_setting_row(label: impl IntoText, control: impl IntoView) -> El {
    row()
        .align(AlignItems::Center)
        .gap(SPACE_3)
        .min_w(0.0)
        .py(10.0)
        .child(text(label).text_size(13.5).grow(1.0).min_w(0.0))
        .child(control)
}

/// Clean frameless vertical list separated solely by subtle 1px hairlines.
pub(crate) fn setting_list(rows: impl IntoIterator<Item = El>) -> El {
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
pub(crate) fn diff_badge(added: u64, removed: u64) -> El {
    row()
        .shrink(0.0)
        .gap(SPACE_1)
        .text_size(FontSizeToken::Xs)
        .children(
            (added > 0 || removed == 0).then(|| text(format!("+{added}")).text_color(DIFF_ADDED)),
        )
        .children((removed > 0).then(|| text(format!("−{removed}")).text_color(DIFF_REMOVED)))
}

/// Quiet tinted status pill (e.g., "Waiting for you").
pub(crate) fn status_pill(tone: ColorToken, glyph: icons::LucideIcon, label: &'static str) -> El {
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
pub(crate) fn switch_control(
    app: App,
    label: &'static str,
    id: &'static str,
    value: Binding<bool>,
) -> El {
    let thumb = el()
        .size(16.0)
        .rounded(Radius::Full)
        .style_with(move |r, style| {
            style.bg(if r.get(value) {
                ColorToken::AccentText
            } else {
                ColorToken::Surface
            })
        });
    let track = row()
        .w(34.0)
        .h(20.0)
        .p(2.0)
        .align(AlignItems::Center)
        .rounded(Radius::Full)
        .style_with(move |r, style| {
            let motion = if r.get(app.appearance.reduce_motion) {
                Curve::Instant
            } else {
                Spring::SNAP.into()
            };
            let style = style.style(StyleProp::ColorMotion(motion));
            if r.get(value) {
                style.bg(ColorToken::Accent).justify(JustifyContent::End)
            } else {
                style.bg(ColorToken::Border).justify(JustifyContent::Start)
            }
        })
        .child(thumb)
        .a11y_hidden();
    let control = el()
        .test_id(id)
        .label(label)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .min_w(38.0)
        .min_h(CONTROL_SM)
        .when(When::Touch, |style| style.min_w(44.0).min_h(44.0))
        .child(track);
    checkbox::switch(focus_ring(control), value)
}

/// Quiet segmented control (e.g., System | On | Off, Color | +/-).
pub(crate) fn segmented_control<T: Copy + Eq + 'static, const N: usize>(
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
                    button(label, ControlSize::Sm, ButtonVariant::Ghost)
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
pub(crate) fn slider_control(
    b: &mut BuildCx<'_>,
    id: &'static str,
    label: &'static str,
    value: Binding<f64>,
) -> El {
    const THUMB: f32 = 16.0;
    let state = SliderState::new(b, value, Range::new(0.0, 100.0, 1.0));
    let track = canvas(move |r, canvas| {
        let travel = (canvas.width() - THUMB).max(0.0);
        let filled = travel * (state.value(r) / 100.0) as f32;
        let x = THUMB / 2.0;
        let y = canvas.height() / 2.0;
        canvas.fill(
            &Path::rounded_rect(Rect::new(x, y - 1.5, travel, 3.0), 1.5),
            ColorToken::Border,
        );
        canvas.fill(
            &Path::rounded_rect(Rect::new(x, y - 1.5, filled, 3.0), 1.5),
            ColorToken::Accent,
        );
        canvas.fill(
            &Path::circle(point(x + filled, y), THUMB / 2.0),
            ColorToken::Text,
        );
    })
    .test_id(id)
    .label(label)
    .w(140.0)
    .h(CONTROL_SM)
    .when(When::Touch, |style| style.min_h(44.0));
    state.slider_with_thumb(focus_ring(track), THUMB)
}
