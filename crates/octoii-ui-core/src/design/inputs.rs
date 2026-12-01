//! Domain 3 (Forms): `ToggleSwitch`, `SegmentedPill`, `FramelessInput`, `InlineStepper`, `FormRow`, `FormSection`.

use octara::{model::style::Shadows, prelude::*};
use octara_icons as icons;
use octara_kit::{headless::Choice, segmented, switch};

use crate::design::{
    PressHandler,
    motion::{haptic, interactive_chrome, text_cursor},
    primitives::IconAction,
};

/// Borderless Rex-proportioned capsule switch (`34 × 20 px`, `SurfaceSelected` off /
/// `Accent` on, crisp white circular thumb, `MotionToken::Tactile`, `HapticToken::ImpactLight`).
pub struct ToggleSwitch {
    value: Binding<bool>,
    label: String,
    test_id: Option<String>,
}

impl ToggleSwitch {
    pub fn new(value: Binding<bool>, label: impl Into<String>) -> Self {
        Self {
            value,
            label: label.into(),
            test_id: None,
        }
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut control = switch(self.value)
            .label(self.label)
            .haptic(HapticToken::ImpactLight)
            .style_track(|s| {
                s.rounded(Radius::Full)
                    .border(0.0)
                    .shadow(Shadows::None)
                    .bg(ColorToken::SurfaceSelected)
            })
            .style_thumb(|s| s.rounded(Radius::Full).shadow_sm())
            .build()
            .select_none()
            .cursor(CursorStyle::Arrow);
        if let Some(id) = self.test_id {
            control = control.test_id(id);
        }
        control
    }
}

impl IntoView for ToggleSwitch {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Borderless `SurfaceElevated` track + `SurfaceSelected` active pill (`MotionToken::Tactile`,
/// `HapticToken::Selection`) wrapping `octara_kit::segmented`.
pub struct SegmentedPill<T: Copy + Eq + 'static, const N: usize> {
    group_id: &'static str,
    label: &'static str,
    value: Binding<T>,
    choices: [(T, &'static str, &'static str); N],
}

impl<T: Copy + Eq + 'static, const N: usize> SegmentedPill<T, N> {
    pub fn new(
        group_id: &'static str,
        label: &'static str,
        value: Binding<T>,
        choices: [(T, &'static str, &'static str); N],
    ) -> Self {
        Self {
            group_id,
            label,
            value,
            choices,
        }
    }

    #[ui]
    pub fn build(self, b: &mut BuildCx<'_>) -> El {
        let choices = self.choices;
        let value = self.value;
        let selected = b.binding(
            move |r| {
                let current = r.get(value);
                choices
                    .iter()
                    .find(|(choice, _, _)| *choice == current)
                    .map(|(_, _, id)| *id)
            },
            move |w, selected| {
                if let Some((choice, _, _)) =
                    choices.iter().find(|(_, _, id)| Some(*id) == selected)
                {
                    haptic(w, HapticToken::Selection);
                    w.set(value, *choice);
                }
            },
        );
        let options = b.list_from(choices.map(|(_, label, id)| (id, Choice::new(label))));
        row()
            .shrink(0.0)
            .rounded(Radius::Full)
            .border(0.0)
            .light(|s| s.bg(ColorToken::Background))
            .dark(|s| s.bg(ColorToken::Surface))
            .child(
                segmented(selected, options)
                    .id(self.group_id)
                    .sm()
                    .configure(move |group| {
                        group
                            .label(self.label)
                            .select_none()
                            .cursor(CursorStyle::Arrow)
                    })
                    .style_track(|style| {
                        style
                            .border(0.0)
                            .shadow(Shadows::None)
                            .bg(Color::TRANSPARENT)
                            .rounded(Radius::Full)
                            .p(2.0)
                            .gap(2.0)
                    })
                    .style_option(|style| {
                        style
                            .border(0.0)
                            .h(24.0)
                            .px(12.0)
                            .py(0.0)
                            .rounded(Radius::Full)
                            .text_xs()
                    })
                    .style_indicator(|style| {
                        style
                            .border(0.0)
                            .bg(ColorToken::Surface)
                            .rounded(Radius::Full)
                            .motion_tactile()
                    }),
            )
    }
}

/// Input mode for `FramelessInput`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InputMode {
    #[default]
    SingleLine,
    Multiline,
    Redacted,
}

/// Borderless `SurfaceElevated` single-line, multiline, or redacted text input
/// with `CursorStyle::IBeam`.
pub struct FramelessInput {
    value: Binding<String>,
    mode: InputMode,
    placeholder: Option<String>,
    label: Option<String>,
    test_id: Option<String>,
    autofocus: bool,
    on_submit: Option<PressHandler>,
}

impl FramelessInput {
    pub fn single_line(value: Binding<String>) -> Self {
        Self::new(value, InputMode::SingleLine)
    }

    pub fn multiline(value: Binding<String>) -> Self {
        Self::new(value, InputMode::Multiline)
    }

    pub fn redacted(value: Binding<String>) -> Self {
        Self::new(value, InputMode::Redacted)
    }

    pub fn new(value: Binding<String>, mode: InputMode) -> Self {
        Self {
            value,
            mode,
            placeholder: None,
            label: None,
            test_id: None,
            autofocus: false,
            on_submit: None,
        }
    }

    pub fn placeholder(mut self, text: impl Into<String>) -> Self {
        self.placeholder = Some(text.into());
        self
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn autofocus(mut self, enabled: bool) -> Self {
        self.autofocus = enabled;
        self
    }

    pub fn on_submit(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_submit = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> TextInput {
        let mut editor = match self.mode {
            InputMode::SingleLine => input().bind_value(self.value),
            InputMode::Multiline => textarea().bind_value(self.value),
            InputMode::Redacted => input().bind_value(self.value).secure(true),
        };
        if let Some(placeholder) = self.placeholder {
            editor = editor.placeholder(placeholder);
        }
        if let Some(label) = self.label {
            editor = editor.label(label);
        }
        if let Some(id) = self.test_id {
            editor = editor.test_id(id);
        }
        if self.autofocus {
            editor = editor.autofocus();
        }
        if let Some(on_submit) = self.on_submit {
            editor = editor.submit_on_enter().on_submit(move |w| on_submit(w));
        }

        text_cursor(
            editor
                .w(rel(1.0))
                .min_w(0.0)
                .px_3()
                .py(6.0)
                .border(0.0)
                .rounded_md()
                .bg(ColorToken::SurfaceElevated)
                .text_sm()
                .text_color(ColorToken::Text)
                .motion_color()
                .when(State::FOCUS_WITHIN, |s| s.bg(ColorToken::SurfaceSelected)),
        )
    }
}

impl IntoView for FramelessInput {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Compact borderless `− N +` stepper pill (`MotionToken::Tactile`, `HapticToken::ImpactLight`).
pub struct InlineStepper {
    value: Binding<i64>,
    min: i64,
    max: i64,
    step: i64,
    label: String,
    suffix: Option<&'static str>,
    test_id: Option<String>,
}

impl InlineStepper {
    pub fn new(value: Binding<i64>, min: i64, max: i64, label: impl Into<String>) -> Self {
        Self {
            value,
            min,
            max,
            step: 1,
            label: label.into(),
            suffix: None,
            test_id: None,
        }
    }

    pub fn step(mut self, step: i64) -> Self {
        self.step = step.max(1);
        self
    }

    pub fn suffix(mut self, suffix: &'static str) -> Self {
        self.suffix = Some(suffix);
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let value = self.value;
        let min = self.min;
        let max = self.max;
        let step = self.step;
        let suffix = self.suffix;
        let id_prefix = self.test_id.clone();

        let dec = IconAction::ghost(icons::MINUS, format!("Decrease {}", self.label))
            .size(24.0)
            .icon_size(12.0)
            .on_press(move |w| {
                let next = (w.get(value) - step).clamp(min, max);
                haptic(w, HapticToken::ImpactLight);
                w.set_if_changed(value, next);
            });
        let dec = match &id_prefix {
            Some(prefix) => dec.test_id(format!("{prefix}-dec")),
            None => dec,
        };

        let inc = IconAction::ghost(icons::PLUS, format!("Increase {}", self.label))
            .size(24.0)
            .icon_size(12.0)
            .on_press(move |w| {
                let next = (w.get(value) + step).clamp(min, max);
                haptic(w, HapticToken::ImpactLight);
                w.set_if_changed(value, next);
            });
        let inc = match &id_prefix {
            Some(prefix) => inc.test_id(format!("{prefix}-inc")),
            None => inc,
        };

        let readout = text(bind(move |r| {
            let current = r.get(value);
            match suffix {
                Some(unit) => format!("{current}{unit}"),
                None => current.to_string(),
            }
        }))
        .px_2()
        .text_xs()
        .text_family(FontFamilyToken::Mono)
        .tabular_nums(true)
        .text_color(ColorToken::Text)
        .select_none();

        let mut pill = interactive_chrome(
            row()
                .role(Role::Group)
                .label(self.label)
                .shrink(0.0)
                .align(AlignItems::Center)
                .p(2.0)
                .gap(2.0)
                .rounded(Radius::Full)
                .border(0.0)
                .light(|s| s.bg(ColorToken::Background))
                .dark(|s| s.bg(ColorToken::Surface))
                .motion_tactile(),
        )
        .child((dec, readout, inc));

        if let Some(id) = self.test_id {
            pill = pill.test_id(id);
        }
        pill
    }
}

impl IntoView for InlineStepper {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Zero-divider 2-column form row (title + optional muted description on left,
/// control right-aligned).
pub struct FormRow {
    label: String,
    description: Option<String>,
    control: View,
    test_id: Option<String>,
}

impl FormRow {
    pub fn new(label: impl Into<String>, control: impl IntoView) -> Self {
        Self {
            label: label.into(),
            description: None,
            control: control.into_view(),
            test_id: None,
        }
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut left = col().grow(1.0).basis(180.0).min_w(0.0).gap(2.0).child(
            text(self.label)
                .text_size(14.0)
                .text_weight(500)
                .select_none(),
        );
        if let Some(description) = self.description {
            left = left.child(
                text(description)
                    .text_size(12.5)
                    .text_color(ColorToken::TextMuted)
                    .select_none(),
            );
        }

        let mut line = row()
            .w(rel(1.0))
            .min_w(0.0)
            .align(AlignItems::Center)
            .wrap(FlexWrap::Wrap)
            .gap_x(16.0)
            .gap_y(8.0)
            .py(2.0)
            .child(left)
            .child(
                row()
                    .ml(Length::Auto)
                    .align(AlignItems::Center)
                    .max_w(rel(1.0))
                    .child(self.control),
            );
        if let Some(id) = self.test_id {
            line = line.test_id(id);
        }
        line
    }
}

impl IntoView for FormRow {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Zero-divider form section with `20 px` vertical spacing and `24 px` bottom scroll padding.
pub struct FormSection {
    title: Option<String>,
    rows: Vec<View>,
    test_id: Option<String>,
}

impl FormSection {
    pub fn new() -> Self {
        Self {
            title: None,
            rows: Vec::new(),
            test_id: None,
        }
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn row(mut self, row: impl IntoView) -> Self {
        self.rows.push(row.into_view());
        self
    }

    pub fn rows(mut self, rows: impl IntoIterator<Item = impl IntoView>) -> Self {
        self.rows.extend(rows.into_iter().map(IntoView::into_view));
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut section = col().w(rel(1.0)).min_w(0.0).gap(8.0).pb(20.0);
        if let Some(title) = self.title {
            section = section.child(
                text(title)
                    .role(Role::Heading)
                    .level(3)
                    .px(4.0)
                    .text_xs()
                    .text_weight(600)
                    .text_color(ColorToken::TextMuted)
                    .select_none(),
            );
        }
        let mut group = col()
            .w(rel(1.0))
            .min_w(0.0)
            .px(16.0)
            .py(6.0)
            .gap(4.0)
            .rounded_xl()
            .bg(ColorToken::SurfaceElevated)
            .border(0.0)
            .shadow(Shadows::Token(ShadowToken::Xs));
        for item in self.rows {
            group = group.child(el().w(rel(1.0)).min_w(0.0).py(8.0).child(item));
        }
        if let Some(id) = self.test_id {
            section = section.test_id(id);
        }
        section.child(group)
    }
}

impl Default for FormSection {
    fn default() -> Self {
        Self::new()
    }
}

impl IntoView for FormSection {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
