//! Reusable minimal interactive primitives shared across the entire UI.

use octara::{model::style::Shadows, prelude::*};
use octara_icons as icons;
use octara_kit::{Segmented, button, headless::Choice, segmented};

use crate::{
    App,
    design::{
        tokens::{NAV_ROW_HEIGHT, SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_5},
        workbench::telemetry,
    },
};

/// Quiet navigation / menu row used in sidebar, settings nav, and popovers.
pub fn nav_row(content: El) -> El {
    button("")
        .sm()
        .ghost()
        .build()
        .child(content)
        .justify(JustifyContent::Start)
        .min_h(NAV_ROW_HEIGHT)
}

/// Quiet secondary metadata caption.
pub fn quiet_text(content: impl IntoText) -> El {
    text(content)
        .text_size(11.5)
        .text_color(ColorToken::TextMuted)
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
/// control right-aligned) separated by clean vertical whitespace.
pub fn setting_row(label: &'static str, description: &'static str, control: impl IntoView) -> El {
    row()
        .align(AlignItems::Center)
        .wrap(FlexWrap::Wrap)
        .gap_x(SPACE_4)
        .gap_y(SPACE_2)
        .min_w(0.0)
        .py(2.0)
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
        .py(4.0)
        .child(text(label).text_size(13.5).grow(1.0).min_w(0.0))
        .child(control)
}

/// Clean frameless vertical list separated solely by generous whitespace (zero horizontal dividers).
pub fn setting_list(rows: impl IntoIterator<Item = impl IntoView>) -> El {
    col().min_w(0.0).gap(SPACE_5).children(rows)
}

/// Canonical `+added −removed` diff counter shared by header, sidebar, details, and panel.
pub fn diff_badge(added: u64, removed: u64) -> El {
    row()
        .shrink(0.0)
        .gap(SPACE_1)
        .text_size(FontSizeToken::Xs)
        .children(
            (added > 0 || removed == 0)
                .then(|| telemetry(format!("+{added}")).text_color(ColorToken::Success)),
        )
        .children(
            (removed > 0).then(|| telemetry(format!("−{removed}")).text_color(ColorToken::Danger)),
        )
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

/// Binds a typed product choice to a Kit segmented control.
pub fn segmented_control<T: Copy + Eq + 'static, const N: usize>(
    b: &mut BuildCx<'_>,
    group_id: &'static str,
    label: &'static str,
    value: Binding<T>,
    choices: [(T, &'static str, &'static str); N],
) -> Segmented<&'static str> {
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
    segmented(selected, options)
        .id(group_id)
        .sm()
        .configure(move |group| group.label(label))
        .style_track(|style| {
            style
                .border(0.0)
                .bg(ColorToken::Text.alpha(0.04))
                .rounded(RadiusToken::Md)
                .p(2.0)
                .gap(2.0)
        })
        .style_indicator(|style| {
            style
                .bg(ColorToken::Text.alpha(0.10))
                .shadow(Shadows::None)
                .rounded(RadiusToken::Sm)
        })
}

/// Applies a soft frameless 4% fill to single-line editors in Settings and pickers,
/// brightening subtly on focus with zero hard resting borders.
pub fn frameless_input<C>(editor: El<C>) -> El<C> {
    editor
        .border(0.0)
        .bg(ColorToken::Text.alpha(0.04))
        .rounded(RadiusToken::Md)
        .when(State::FOCUS_WITHIN, |style| {
            style
                .bg(ColorToken::Text.alpha(0.06))
                .ring(1.0)
                .ring_color(ColorToken::Text.alpha(0.14))
        })
}
