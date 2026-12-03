//! Domain 5 (Feedback, Dialogs & Empty States) + `Tooltip` / `Keycap`.
//!
//! Exports: `ToastBanner`, `ConfirmSheet`, `InlineBanner`, `QuietEmptyState`, `Tooltip`, `Keycap`.

use std::rc::Rc;

use octara::{model::style::Shadows, prelude::*};
use octara_kit::icons::PhosphorIcon;
use octara_kit::{DialogState, alert_dialog, empty_state, kbd, tooltip};

use crate::design::{
    PressHandler,
    gpu::apply_liquid_glass_pill,
    motion::haptic,
    primitives::{ActionButton, ActionTone, GhostTrigger},
    surfaces::FloatingSurface,
};

/// Semantic tone for `ToastBanner` and `InlineBanner`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FeedbackTone {
    #[default]
    Neutral,
    Success,
    Warning,
    Danger,
}

impl FeedbackTone {
    pub const fn color(self) -> ColorToken {
        match self {
            Self::Neutral => ColorToken::Accent,
            Self::Success => ColorToken::Success,
            Self::Warning => ColorToken::Warning,
            Self::Danger => ColorToken::Danger,
        }
    }
}

/// Borderless `Overlay` toast pill with semantic dot and optional ghost action (`MotionToken::Snappy`).
pub struct ToastBanner {
    tone: FeedbackTone,
    message: String,
    action_label: Option<String>,
    on_action: Option<PressHandler>,
    test_id: Option<String>,
}

impl ToastBanner {
    pub fn new(tone: FeedbackTone, message: impl Into<String>) -> Self {
        Self {
            tone,
            message: message.into(),
            action_label: None,
            on_action: None,
            test_id: None,
        }
    }

    pub fn action(
        mut self,
        label: impl Into<String>,
        handler: impl Fn(&mut WriteCx<'_>) + 'static,
    ) -> Self {
        self.action_label = Some(label.into());
        self.on_action = Some(Box::new(handler));
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let dot = el()
            .size(6.0)
            .shrink(0.0)
            .rounded(Radius::Full)
            .bg(self.tone.color())
            .a11y_hidden();

        let mut content = row()
            .align(AlignItems::Center)
            .gap_2()
            .px_2()
            .py(4.0)
            .select_none()
            .child(dot)
            .child(
                text(self.message)
                    .text_xs()
                    .text_color(ColorToken::Text)
                    .max_lines(1),
            );

        if let (Some(label), Some(on_action)) = (self.action_label, self.on_action) {
            content = content.child(GhostTrigger::new(label).on_press(move |w| on_action(w)));
        }

        let mut surface = FloatingSurface::overlay().padding_steps(1.0).child(content);
        if let Some(id) = self.test_id {
            surface = surface.test_id(id);
        }
        apply_liquid_glass_pill(surface.build().rounded(Radius::Full))
    }
}

impl IntoView for ToastBanner {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Borderless confirmation sheet (`max-w: 380 px` desktop / adaptive Bottom Sheet on mobile,
/// `MotionToken::Smooth`, `HapticToken::Warning` on destructive confirmation).
pub struct ConfirmSheet {
    state: DialogState,
    title: String,
    description: String,
    confirm_label: String,
    cancel_label: String,
    destructive: bool,
    test_id: String,
    on_confirm: PressHandler,
}

impl ConfirmSheet {
    pub fn new(
        state: DialogState,
        title: impl Into<String>,
        description: impl Into<String>,
        confirm_label: impl Into<String>,
        on_confirm: impl Fn(&mut WriteCx<'_>) + 'static,
    ) -> Self {
        Self {
            state,
            title: title.into(),
            description: description.into(),
            confirm_label: confirm_label.into(),
            cancel_label: "Cancel".into(),
            destructive: true,
            test_id: "confirm-sheet".into(),
            on_confirm: Box::new(on_confirm),
        }
    }

    pub fn cancel_label(mut self, label: impl Into<String>) -> Self {
        self.cancel_label = label.into();
        self
    }

    pub fn destructive(mut self, destructive: bool) -> Self {
        self.destructive = destructive;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = id.into();
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let state = self.state;
        let cancel_label = self.cancel_label;
        let confirm_label = self.confirm_label;
        let destructive = self.destructive;
        let on_confirm = Rc::new(self.on_confirm);
        let id = self.test_id.clone();

        alert_dialog(state)
            .test_id(self.test_id)
            .title(self.title)
            .description(self.description)
            .adaptive_sheet(true)
            .style_panel(|s| {
                s.max_w(380.0)
                    .bg(ColorToken::Surface)
                    .border(0.0)
                    .rounded_xl()
                    .shadow_lg()
                    .motion_smooth()
            })
            .content(move |_| {
                let on_confirm = on_confirm.clone();
                let tone = if destructive {
                    ActionTone::Danger
                } else {
                    ActionTone::Primary
                };
                row()
                    .w(rel(1.0))
                    .justify(JustifyContent::End)
                    .gap_2()
                    .pt(8.0)
                    .child(
                        ActionButton::subtle(cancel_label.clone())
                            .test_id(format!("{id}-cancel"))
                            .on_press(move |w| state.set_open(w, false)),
                    )
                    .child(
                        ActionButton::new(confirm_label.clone(), tone)
                            .test_id(format!("{id}-confirm"))
                            .on_press(move |w| {
                                if destructive {
                                    haptic(w, HapticToken::Warning);
                                }
                                state.set_open(w, false);
                                on_confirm(w);
                            }),
                    )
            })
            .build()
    }
}

impl IntoView for ConfirmSheet {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Borderless inline banner for routine approval strips, queued follow-ups,
/// disconnect advisories, and `SecuritySurface` containers.
pub struct InlineBanner<T: IntoText = String> {
    tone: FeedbackTone,
    message: T,
    actions: Option<View>,
    test_id: Option<String>,
}

impl<T: IntoText> InlineBanner<T> {
    pub fn new(tone: FeedbackTone, message: T) -> Self {
        Self {
            tone,
            message,
            actions: None,
            test_id: None,
        }
    }

    pub fn actions(mut self, actions: impl IntoView) -> Self {
        self.actions = Some(actions.into_view());
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let dot = el()
            .size(6.0)
            .shrink(0.0)
            .rounded(Radius::Full)
            .bg(self.tone.color())
            .a11y_hidden();

        let mut bar = row()
            .w(rel(1.0))
            .min_w(0.0)
            .align(AlignItems::Center)
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .border(0.0)
            .bg(ColorToken::SurfaceElevated)
            .motion_smooth()
            .child(dot)
            .child(
                text(self.message)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_sm()
                    .text_color(ColorToken::Text),
            );

        if let Some(actions) = self.actions {
            bar = bar.child(
                row()
                    .shrink(0.0)
                    .align(AlignItems::Center)
                    .gap_1()
                    .child(actions),
            );
        }
        if let Some(id) = self.test_id {
            bar = bar.test_id(id);
        }
        bar
    }
}

impl<T: IntoText> IntoView for InlineBanner<T> {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Minimal empty state wrapping `octara_kit::empty_state` with a `20 px TextSubtle` icon
/// and `13 px TextMuted` label (zero mascot or promotional card).
pub struct QuietEmptyState {
    glyph: Option<PhosphorIcon>,
    label: String,
    description: Option<String>,
    test_id: Option<String>,
}

impl QuietEmptyState {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            glyph: None,
            label: label.into(),
            description: None,
            test_id: None,
        }
    }

    pub fn icon(mut self, glyph: PhosphorIcon) -> Self {
        self.glyph = Some(glyph);
        self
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
        let test_id = self.test_id;
        let mut empty = empty_state(self.label)
            .style_icon(|s| s.text_color(ColorToken::TextSubtle))
            .style_title(|s| {
                s.text_sm()
                    .text_weight(500)
                    .text_color(ColorToken::TextMuted)
            })
            .style_description(|s| s.text_xs().text_color(ColorToken::TextSubtle))
            .configure(move |el| {
                let el = el.gap(6.0).select_none();
                match test_id {
                    Some(id) => el.test_id(id),
                    None => el,
                }
            });
        if let Some(glyph) = self.glyph {
            empty = empty.icon(icon(glyph.into()).size(20.0));
        }
        if let Some(description) = self.description {
            empty = empty.description(description);
        }
        el().w_full().child(empty)
    }
}

impl IntoView for QuietEmptyState {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Borderless shortcut keycap wrapping `octara_kit::kbd` (sans + tabular numerals so macOS
/// symbols `⌘`, `⇧`, `⌥`, `⌃`, `⌫` render cleanly without tofu boxes).
#[ui]
pub fn keycap(shortcut: impl IntoText) -> El {
    row().shrink(0.0).child(
        kbd(shortcut)
            .px(6.0)
            .py(2.0)
            .rounded_sm()
            .border(0.0)
            .bg(ColorToken::SurfaceElevated)
            .text_xs()
            .text_color(ColorToken::TextMuted)
            .shadow(Shadows::None),
    )
}

/// Delayed (`450 ms` host default) tooltip wrapping `octara_kit::tooltip` with optional shortcut label.
pub struct Tooltip {
    trigger: El,
    label: String,
    shortcut: Option<String>,
    group: Option<&'static str>,
}

impl Tooltip {
    pub fn new(trigger: El, label: impl Into<String>) -> Self {
        Self {
            trigger,
            label: label.into(),
            shortcut: None,
            group: None,
        }
    }

    pub fn shortcut(mut self, shortcut: impl Into<String>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    pub fn group(mut self, group: &'static str) -> Self {
        self.group = Some(group);
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let caption = match self.shortcut {
            Some(shortcut) => format!("{}  {shortcut}", self.label),
            None => self.label,
        };
        let mut tip = tooltip(caption).trigger(self.trigger);
        if let Some(group) = self.group {
            tip = tip.group(group);
        }
        tip.build()
    }
}

impl IntoView for Tooltip {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
