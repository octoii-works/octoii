//! Domain 2: Interactive Primitives (`Pill`, `IconAction`, `GhostTrigger`, `PillRow`, `ActionButton`).

use octara::{model::style::Shadows, prelude::*};
use octara_kit::icons::{IconWeight, PhosphorIcon};

use crate::design::{
    PressHandler,
    gpu::{TactileSheen, tactile_sheen_overlay},
    motion::{haptic, interactive_chrome, interactive_hand},
    tokens::{PILL_ROW_MARGIN_X, PILL_ROW_PADDING_X},
};

/// Visual tone for `Pill`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PillVariant {
    /// Translucent L2 chrome pill (header session pill, bottom floating pill, filter pill).
    Chrome,
    /// Calm neutral inline link pill (`file://`, `view://`, `thread://`) that shifts
    /// softly to `Accent.alpha(0.12)` + `Accent` text only on hover.
    InlineLink,
}

/// Compact borderless pill (`Chrome` or calm `InlineLink`).
pub struct Pill<T: IntoText = String> {
    variant: PillVariant,
    label: T,
    leading: Option<PhosphorIcon>,
    trailing: Option<PhosphorIcon>,
    test_id: Option<String>,
    on_press: Option<PressHandler>,
}

impl<T: IntoText> Pill<T> {
    pub fn chrome(label: T) -> Self {
        Self::new(PillVariant::Chrome, label)
    }

    pub fn inline_link(label: T) -> Self {
        Self::new(PillVariant::InlineLink, label)
    }

    pub fn new(variant: PillVariant, label: T) -> Self {
        Self {
            variant,
            label,
            leading: None,
            trailing: None,
            test_id: None,
            on_press: None,
        }
    }

    pub fn leading_icon(mut self, glyph: PhosphorIcon) -> Self {
        self.leading = Some(glyph);
        self
    }

    pub fn trailing_icon(mut self, glyph: PhosphorIcon) -> Self {
        self.trailing = Some(glyph);
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut pill = row()
            .shrink(0.0)
            .align(AlignItems::Center)
            .gap_1()
            .border(0.0)
            .select_none();

        pill = match self.variant {
            PillVariant::Chrome => pill
                .h(26.0)
                .px(10.0)
                .rounded(Radius::Full)
                .bg(ColorToken::SurfaceElevated)
                .text_color(ColorToken::Text)
                .text_xs()
                .cursor(CursorStyle::PointingHand)
                .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover)),
            PillVariant::InlineLink => pill
                .px(6.0)
                .py(2.0)
                .rounded_sm()
                .bg(ColorToken::SurfaceElevated)
                .text_color(ColorToken::Text)
                .text_xs()
                .cursor(CursorStyle::PointingHand)
                .when(State::HOVER, |s| {
                    s.bg(ColorToken::Accent.alpha(0.12))
                        .text_color(ColorToken::Accent)
                }),
        };

        if let Some(glyph) = self.leading {
            pill = pill.child(
                icon(glyph.into())
                    .size(12.0)
                    .text_color(ColorToken::TextMuted)
                    .a11y_hidden(),
            );
        }
        pill = pill.child(
            text(self.label)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis),
        );
        if let Some(glyph) = self.trailing {
            pill = pill.child(
                icon(glyph.into())
                    .size(12.0)
                    .text_color(ColorToken::TextMuted)
                    .a11y_hidden(),
            );
        }
        if let Some(id) = self.test_id {
            pill = pill.test_id(id);
        }
        if let Some(on_press) = self.on_press {
            pill = pill
                .role(Role::Button)
                .focusable()
                .on_press(move |w| on_press(w));
        }
        pill
    }
}

impl<T: IntoText> IntoView for Pill<T> {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Visual shape for `IconAction`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconActionStyle {
    /// Transparent square icon button with soft `SurfaceHover`.
    Ghost,
    /// Circular button on L1 `Surface` (`SurfaceElevated` -> `SurfaceHover`).
    Circle,
    /// Circular floating button on L0 `Background` (`Surface` -> `SurfaceHover`).
    FloatingCircle,
}

/// Borderless icon-only action (`Ghost`, `Circle`, or `FloatingCircle`), with `.select_none()`,
/// `MotionToken::Color`, and configurable macOS cursor (`Arrow` or `PointingHand`).
pub struct IconAction {
    glyph: PhosphorIcon,
    weight: IconWeight,
    label: String,
    tooltip: Option<String>,
    style: IconActionStyle,
    size: f32,
    icon_size: f32,
    cursor: CursorStyle,
    test_id: Option<String>,
    on_press: Option<PressHandler>,
}

impl IconAction {
    pub fn ghost(glyph: PhosphorIcon, label: impl Into<String>) -> Self {
        Self {
            glyph,
            weight: IconWeight::Regular,
            label: label.into(),
            tooltip: None,
            style: IconActionStyle::Ghost,
            size: 28.0,
            icon_size: 14.0,
            cursor: CursorStyle::PointingHand,
            test_id: None,
            on_press: None,
        }
    }

    pub fn circle(glyph: PhosphorIcon, label: impl Into<String>) -> Self {
        Self {
            glyph,
            weight: IconWeight::Regular,
            label: label.into(),
            tooltip: None,
            style: IconActionStyle::Circle,
            size: 28.0,
            icon_size: 14.0,
            cursor: CursorStyle::PointingHand,
            test_id: None,
            on_press: None,
        }
    }

    pub fn floating_circle(glyph: PhosphorIcon, label: impl Into<String>) -> Self {
        Self {
            glyph,
            weight: IconWeight::Regular,
            label: label.into(),
            tooltip: None,
            style: IconActionStyle::FloatingCircle,
            size: 28.0,
            icon_size: 14.0,
            cursor: CursorStyle::PointingHand,
            test_id: None,
            on_press: None,
        }
    }

    /// Opt-in hover tooltip (off by default so obvious chrome icons stay calm).
    pub fn tooltip(mut self, text: impl Into<String>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    pub fn weight(mut self, weight: IconWeight) -> Self {
        self.weight = weight;
        self
    }

    pub fn filled(mut self, filled: bool) -> Self {
        self.weight = if filled {
            IconWeight::Fill
        } else {
            IconWeight::Regular
        };
        self
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    pub fn icon_size(mut self, size: f32) -> Self {
        self.icon_size = size;
        self
    }

    pub fn cursor(mut self, cursor: CursorStyle) -> Self {
        self.cursor = cursor;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut btn = row()
            .role(Role::Button)
            .focusable()
            .label(self.label)
            .size(self.size)
            .shrink(0.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::Center)
            .border(0.0)
            .shadow(Shadows::None)
            .select_none()
            .cursor(self.cursor)
            .focus_visible(|s| s.ring(1.0).ring_color(ColorToken::Focus))
            .disabled_style(|s| s.opacity(0.45))
            .child(
                icon(self.glyph.weight(self.weight))
                    .size(self.icon_size)
                    .a11y_hidden(),
            );

        btn = match self.style {
            IconActionStyle::Ghost => btn
                .rounded_md()
                .bg(Color::TRANSPARENT)
                .text_color(ColorToken::TextMuted)
                .when(State::HOVER, |s| {
                    s.bg(ColorToken::SurfaceHover.alpha(0.45))
                        .text_color(ColorToken::Text)
                })
                .when(State::PRESSED, |s| {
                    s.bg(ColorToken::SurfacePressed.alpha(0.65))
                }),
            IconActionStyle::Circle => btn
                .rounded(Radius::Full)
                .bg(ColorToken::SurfaceElevated)
                .text_color(ColorToken::TextMuted)
                .when(State::HOVER, |s| {
                    s.bg(ColorToken::SurfaceHover).text_color(ColorToken::Text)
                })
                .when(State::PRESSED, |s| s.bg(ColorToken::SurfacePressed)),
            IconActionStyle::FloatingCircle => btn
                .rounded(Radius::Full)
                .border(0.0)
                .shadow_sm()
                .light(|s| s.bg(ColorToken::Surface))
                .dark(|s| s.bg(ColorToken::SurfaceSelected))
                .text_color(ColorToken::TextMuted)
                .when(State::HOVER, |s| {
                    s.bg(ColorToken::SurfaceHover).text_color(ColorToken::Text)
                })
                .when(State::PRESSED, |s| s.bg(ColorToken::SurfacePressed)),
        };

        if let Some(tip) = self.tooltip {
            btn = btn.tooltip(tip);
        }
        if let Some(id) = self.test_id {
            btn = btn.test_id(id);
        }
        if let Some(on_press) = self.on_press {
            btn = btn.on_press(move |w| on_press(w));
        }
        btn
    }
}

impl IntoView for IconAction {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Borderless pure-text trigger (`TextMuted` -> `Text` on hover, `PointingHand`,
/// `.select_none()`, `MotionToken::Color`) for statusline items (`branch`, `model`, `effort`).
pub struct GhostTrigger<T: IntoText = String> {
    label: T,
    mono: bool,
    test_id: Option<String>,
    on_press: Option<PressHandler>,
}

impl<T: IntoText> GhostTrigger<T> {
    pub fn new(label: T) -> Self {
        Self {
            label,
            mono: false,
            test_id: None,
            on_press: None,
        }
    }

    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut label = text(self.label)
            .max_lines(1)
            .text_overflow(TextOverflow::Ellipsis)
            .select_none();
        if self.mono {
            label = label
                .text_family(FontFamilyToken::Mono)
                .tabular_nums(true)
                .text_xs();
        } else {
            label = label.text_xs();
        }
        let mut trigger = interactive_hand(
            row()
                .role(Role::Button)
                .focusable()
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .border(0.0)
                .px_1()
                .py_0()
                .min_h(20.0)
                .bg(Color::TRANSPARENT)
                .text_color(ColorToken::TextMuted)
                .when(State::HOVER, |s| {
                    s.bg(Color::TRANSPARENT).text_color(ColorToken::Text)
                })
                .when(State::PRESSED, |s| s.bg(Color::TRANSPARENT))
                .child(label),
        );
        if let Some(id) = self.test_id {
            trigger = trigger.test_id(id);
        }
        if let Some(on_press) = self.on_press {
            trigger = trigger.on_press(move |w| on_press(w));
        }
        trigger
    }
}

impl<T: IntoText> IntoView for GhostTrigger<T> {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Full-width rounded pill row with locked `mx: 8 px` + `px: 8 px` = `16 px` single plumb line,
/// `rounded_lg`, `SurfaceSelected` / `SurfaceHover`, `MotionToken::Color`, `HapticToken::Selection`.
pub struct PillRow {
    selected: bool,
    disabled: bool,
    inset_plumb: bool,
    leading: Option<View>,
    content: View,
    trailing: Option<View>,
    test_id: Option<String>,
    on_press: Option<PressHandler>,
}

impl PillRow {
    pub fn new(content: impl IntoView) -> Self {
        Self {
            selected: false,
            disabled: false,
            inset_plumb: true,
            leading: None,
            content: content.into_view(),
            trailing: None,
            test_id: None,
            on_press: None,
        }
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// When `true` (default), applies `mx: 8 px` + `px: 8 px` = `16 px` sidebar plumb line.
    /// Set to `false` inside compact popovers that already supply outer padding.
    pub fn inset_plumb(mut self, enabled: bool) -> Self {
        self.inset_plumb = enabled;
        self
    }

    pub fn leading(mut self, view: impl IntoView) -> Self {
        self.leading = Some(view.into_view());
        self
    }

    pub fn trailing(mut self, view: impl IntoView) -> Self {
        self.trailing = Some(view.into_view());
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut item = row()
            .min_w(0.0)
            .min_h(34.0)
            .py(6.0)
            .px(PILL_ROW_PADDING_X)
            .gap_2()
            .align(AlignItems::Center)
            .rounded(Radius::Full);
        item = if self.selected {
            item.position(Position::Relative)
                .border(0.0)
                .shadow_sm()
                .light(|s| s.bg(ColorToken::Surface))
                .dark(|s| s.bg(ColorToken::SurfaceSelected))
                .when(State::PRESSED, |s| s.bg(ColorToken::SurfacePressed))
                .child(tactile_sheen_overlay(
                    Radius::Full,
                    TactileSheen::SelectedPill,
                ))
        } else {
            item.border(0.0)
                .bg(Color::TRANSPARENT)
                .shadow(Shadows::None)
                .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.48)))
                .when(State::PRESSED, |s| s.bg(ColorToken::SurfacePressed))
        };
        let mut item = interactive_chrome(item);

        if self.inset_plumb {
            item = item.mx(PILL_ROW_MARGIN_X);
        }
        if let Some(leading) = self.leading {
            item = item.child(leading);
        }
        item = item.child(el().grow(1.0).min_w(0.0).child(self.content));
        if let Some(trailing) = self.trailing {
            item = item.child(trailing);
        }
        if let Some(id) = self.test_id {
            item = item.test_id(id);
        }
        if self.disabled {
            item = item.disabled(true).opacity(0.45);
        }
        if let Some(on_press) = self.on_press {
            item = item.role(Role::Button).focusable().on_press(move |w| {
                haptic(w, HapticToken::Selection);
                on_press(w);
            });
        }
        item
    }
}

impl IntoView for PillRow {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Emphasis variant for `ActionButton`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionTone {
    Primary,
    Subtle,
    Danger,
}

/// Zero-border action button (`Primary` / `Subtle` / `Danger`), `rounded_md`,
/// `MotionToken::Tactile`, and `HapticToken::ImpactLight` / `Warning`.
pub struct ActionButton {
    label: String,
    tone: ActionTone,
    test_id: Option<String>,
    on_press: Option<PressHandler>,
}

impl ActionButton {
    pub fn primary(label: impl Into<String>) -> Self {
        Self::new(label, ActionTone::Primary)
    }

    pub fn subtle(label: impl Into<String>) -> Self {
        Self::new(label, ActionTone::Subtle)
    }

    pub fn danger(label: impl Into<String>) -> Self {
        Self::new(label, ActionTone::Danger)
    }

    pub fn new(label: impl Into<String>, tone: ActionTone) -> Self {
        Self {
            label: label.into(),
            tone,
            test_id: None,
            on_press: None,
        }
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let feedback = match self.tone {
            ActionTone::Primary | ActionTone::Subtle => HapticToken::ImpactLight,
            ActionTone::Danger => HapticToken::Warning,
        };
        let mut btn = row()
            .role(Role::Button)
            .focusable()
            .h(28.0)
            .px(12.0)
            .shrink(0.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::Center)
            .border(0.0)
            .rounded(Radius::Full)
            .shadow(Shadows::None)
            .select_none()
            .cursor(CursorStyle::PointingHand)
            .focus_visible(|s| s.ring(1.0).ring_color(ColorToken::Focus))
            .disabled_style(|s| s.opacity(0.45))
            .child(text(self.label).text_xs().text_weight(500).select_none());

        btn = match self.tone {
            ActionTone::Primary => btn
                .position(Position::Relative)
                .bg(ColorToken::Accent)
                .shadow_sm()
                .text_color(ColorToken::AccentText)
                .when(State::HOVER, |s| s.bg(ColorToken::AccentHover))
                .when(State::PRESSED, |s| s.bg(ColorToken::AccentPressed))
                .child(tactile_sheen_overlay(
                    Radius::Full,
                    TactileSheen::PrimaryButton,
                )),
            ActionTone::Subtle => btn
                .bg(ColorToken::SurfaceHover)
                .text_color(ColorToken::Text)
                .when(State::HOVER, |s| s.bg(ColorToken::SurfaceSelected))
                .when(State::PRESSED, |s| s.bg(ColorToken::SurfacePressed)),
            ActionTone::Danger => btn
                .bg(ColorToken::Danger.alpha(0.08))
                .text_color(ColorToken::Danger)
                .when(State::HOVER, |s| s.bg(ColorToken::Danger.alpha(0.14)))
                .when(State::PRESSED, |s| s.bg(ColorToken::Danger.alpha(0.20))),
        };

        if let Some(id) = self.test_id {
            btn = btn.test_id(id);
        }
        if let Some(on_press) = self.on_press {
            btn = btn.on_press(move |w| {
                haptic(w, feedback);
                on_press(w);
            });
        }
        btn
    }
}

impl IntoView for ActionButton {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
