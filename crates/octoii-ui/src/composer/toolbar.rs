use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, button, icon_button, popover};
use octoii_core::llm::ReasoningEffort;
use octoii_ui_views::panel::PanelState;

use crate::{
    App,
    design::{
        keyed_by,
        tokens::{CONTROL_SM, SPACE_1},
        workbench::ActionGlyph,
    },
    theme::WELL,
};

use super::{
    Draft, EditorControls, SendAction,
    attachments::attach_button,
    controls::{
        MODEL_MAX_WIDTH, effort_caption, effort_picker, effort_selection, model_label, model_picker,
    },
};

const ICON_WIDTH: f32 = 26.0;
const HYSTERESIS: f32 = 12.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlSize {
    Label,
    Icon,
}

#[derive(Clone, Copy)]
enum OverflowItems {
    Pickers,
    All,
}

#[derive(Clone, Copy)]
enum ComposerControlItem {
    Attach,
    Model(ControlSize),
    Effort(ControlSize),
    Overflow(OverflowItems),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Compression {
    Full,
    EffortIcon,
    ModelIcon,
    PickersInOverflow,
    AllInOverflow,
}

impl Compression {
    const LEVELS: [Self; 5] = [
        Self::Full,
        Self::EffortIcon,
        Self::ModelIcon,
        Self::PickersInOverflow,
        Self::AllInOverflow,
    ];

    fn items(self) -> &'static [ComposerControlItem] {
        use ComposerControlItem::{Attach, Effort, Model, Overflow};
        use ControlSize::{Icon, Label};
        match self {
            Self::Full => &[Attach, Model(Label), Effort(Label)],
            Self::EffortIcon => &[Attach, Model(Label), Effort(Icon)],
            Self::ModelIcon => &[Attach, Model(Icon), Effort(Icon)],
            Self::PickersInOverflow => &[Attach, Overflow(OverflowItems::Pickers)],
            Self::AllInOverflow => &[Overflow(OverflowItems::All)],
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Measurement {
    available: f32,
    model: f32,
    effort: f32,
    running: bool,
    touch: bool,
}

impl Measurement {
    fn minimum(self, level: Compression) -> f32 {
        let touch_minimum = if self.touch { 44.0 } else { 0.0 };
        let items = level.items();
        let items_width = items
            .iter()
            .map(|item| {
                let width = match item {
                    ComposerControlItem::Model(ControlSize::Label) => self.model,
                    ComposerControlItem::Effort(ControlSize::Label) => self.effort,
                    _ => ICON_WIDTH,
                };
                width.max(touch_minimum)
            })
            .sum::<f32>();
        let actions = if self.running { 2 } else { 1 };
        items_width
            + actions as f32 * CONTROL_SM.max(touch_minimum)
            + (items.len() + actions) as f32 * SPACE_1
    }

    fn level(self, previous: Compression) -> Compression {
        Compression::LEVELS
            .into_iter()
            .enumerate()
            .find_map(|(index, level)| {
                let expanding = index < previous as usize;
                let margin = if expanding { HYSTERESIS } else { 0.0 };
                (self.available >= self.minimum(level) + margin).then_some(level)
            })
            .unwrap_or(Compression::AllInOverflow)
    }
}

#[derive(Clone, Copy)]
struct Pickers {
    app: App,
    draft: Draft,
    model: Signal<String>,
    model_label: ReadSignal<String>,
    effort: ReadSignal<Option<ReasoningEffort>>,
    effort_label: ReadSignal<String>,
}

impl Pickers {
    fn render(self, b: &mut BuildCx<'_>, item: ComposerControlItem) -> View {
        match item {
            ComposerControlItem::Attach => attach_button(b, self.app, self.draft).into_view(),
            ComposerControlItem::Model(size) => {
                model_picker(b, self.app, self.model, self.model_label, size)
            }
            ComposerControlItem::Effort(size) => effort_picker(
                b,
                self.app,
                self.model,
                self.effort,
                self.effort_label,
                size,
            )
            .into_view(),
            ComposerControlItem::Overflow(items) => {
                let open = b.signal(false);
                popover(octara_kit::PopoverState::controlled(open.into()))
                    .test_id("composer-controls-overflow")
                    .popup(PopupOptions::default().placement(Placement::ABOVE.fit(true)))
                    .trigger(
                        icon_button(ActionGlyph::More.icon())
                            .label("More composer controls")
                            .build()
                            .size(ICON_WIDTH),
                    )
                    .content(move |b| {
                        let mut controls = col().p(SPACE_1);
                        if matches!(items, OverflowItems::All) {
                            controls = controls.child(self.render(b, ComposerControlItem::Attach));
                        }
                        controls
                            .child(self.render(b, ComposerControlItem::Model(ControlSize::Label)))
                            .child(self.render(b, ComposerControlItem::Effort(ControlSize::Label)))
                    })
                    .build(b)
                    .into_view()
            }
        }
    }
}

pub(super) fn toolbar(
    b: &mut BuildCx<'_>,
    app: App,
    draft: Draft,
    model: Signal<String>,
    controls: EditorControls,
    panel: PanelState,
) -> El {
    let effort = effort_selection(b, app, model);
    let pickers = Pickers {
        app,
        draft,
        model,
        model_label: model_label(b, model),
        effort,
        effort_label: effort_caption(b, effort),
    };
    let available = b.signal(None::<LayoutBox>);
    let model_width = b.signal(None::<LayoutBox>);
    let effort_width = b.signal(None::<LayoutBox>);
    let action_width = b.signal(None::<LayoutBox>);
    let level = b.signal(Compression::Full);
    b.watch(
        move |r| {
            Some(Measurement {
                available: r.get(available)?.rect.w,
                model: (r.get(model_width)?.rect.w + 26.0).min(MODEL_MAX_WIDTH),
                effort: r.get(effort_width)?.rect.w + 42.0,
                running: r.get(controls.running),
                touch: r.get(action_width)?.rect.w > CONTROL_SM,
            })
        },
        move |w, measurement, _| {
            if let Some(measurement) = measurement {
                let previous = w.get(level);
                w.set_if_changed(level, measurement.level(previous));
            }
        },
    );

    control_row()
        .test_id("composer-controls")
        .w(rel(1.0))
        .min_w(0.0)
        .mt(Length::Auto)
        .observe_geometry(available)
        .child(
            row()
                .position(Position::Absolute)
                .top(0.0)
                .left(0.0)
                .w(512.0)
                .opacity(0.0)
                .pointer_events_none()
                .a11y_hidden()
                .text_size(12.0)
                .text_weight(450)
                .child(
                    text(pickers.model_label)
                        .text_family(FontFamilyToken::Mono)
                        .shrink(0.0)
                        .observe_geometry(model_width),
                )
                .child(
                    text(pickers.effort_label)
                        .shrink(0.0)
                        .observe_geometry(effort_width),
                ),
        )
        .child(keyed_by(
            "composer-controls-projection",
            move |r| r.get(level),
            move |b, level| {
                control_row().shrink(0.0).children(
                    level
                        .items()
                        .iter()
                        .copied()
                        .map(|item| pickers.render(b, item)),
                )
            },
        ))
        .child(spacer().grow(1.0).min_w(0.0))
        .child(keyed(
            move |r| {
                if r.get(controls.running) {
                    r.get(app.layout.current).unwrap_or_default()
                } else {
                    String::new()
                }
            },
            move |_, thread| (!thread.is_empty()).then(|| stop_button(app, thread.clone())),
        ))
        .child(send_button(b, app, draft, controls, panel).observe_geometry(action_width))
}

#[ui]
fn control_row() -> El {
    row().align(AlignItems::Center).gap(SPACE_1)
}

fn stop_button(app: App, thread: String) -> El {
    let stopping_thread = thread.clone();
    let label_thread = thread.clone();
    icon_button(ActionGlyph::Stop.icon())
        .build()
        .test_id("composer-stop")
        .label(move |r: &mut ReadCx<'_>| {
            if r.with_row(app.composer.stopping, &label_thread, |row| row.is_some()) {
                "Stopping"
            } else {
                "Stop"
            }
        })
        .tooltip("Stop work (⌘.)")
        .size(CONTROL_SM)
        .rounded(Radius::Full)
        .bg(ColorToken::Text)
        .text_color(ColorToken::Surface)
        .disabled(move |r: &mut ReadCx<'_>| {
            r.with_row(app.composer.stopping, &stopping_thread, |row| row.is_some())
        })
        .preserve_focus_on_press()
        .on_press(move |w| {
            if w.get(app.layout.current).as_deref() == Some(&thread) {
                app.stop(w, &thread);
            }
        })
}

fn send_button(
    b: &mut BuildCx<'_>,
    app: App,
    draft: Draft,
    controls: EditorControls,
    panel: PanelState,
) -> El {
    let queue = b.memo(move |r| r.get(controls.running) && r.get(app.composer.primary_modifier));
    button("")
        .sm()
        .ghost()
        .build()
        .test_id("composer-send")
        .label(move |r: &mut ReadCx<'_>| if r.get(queue) { "Queue" } else { "Send" })
        .tooltip(move |r: &mut ReadCx<'_>| {
            if r.get(queue) {
                "Queue for the next turn"
            } else if r.get(controls.running) {
                "Steer this turn. Hold Command or Control to queue."
            } else {
                "Send message"
            }
        })
        .size(CONTROL_SM)
        .p(0.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .shrink(0.0)
        .rounded(Radius::Full)
        .style_with(move |r, p| {
            let motion = if r.get(app.appearance.reduce_motion) {
                Curve::Instant
            } else {
                Spring::SNAP.into()
            };
            p.style(StyleProp::ColorMotion(motion))
        })
        .preserve_focus_on_press()
        .bg(ColorToken::Accent)
        .text_color(ColorToken::AccentText)
        .disabled_style(|p| {
            p.bg(WELL.mix(ColorToken::Text, 0.055))
                .text_color(ColorToken::TextMuted.alpha(0.6))
        })
        .disabled(move |r: &mut ReadCx<'_>| !r.get(controls.can_send))
        .on_press(move |w| {
            if let Some(target) = draft.target(w, app) {
                w.set_if_changed(controls.recall, None);
                let action = if w.get(queue) {
                    SendAction::Queue
                } else {
                    SendAction::Send
                };
                target.send(w, app, panel, action);
            }
        })
        .child(keyed_by(
            "composer-send-glyph",
            move |r| r.get(queue),
            move |_, queue| {
                let glyph = if *queue {
                    icons::LIST_PLUS
                } else {
                    ActionGlyph::Send.icon()
                };
                icon(glyph.into()).size(15.0).a11y_hidden()
            },
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_choose_five_progressive_levels_and_allow_twelve_pixels_to_expand() {
        let mut measurement = Measurement {
            available: 0.0,
            model: 118.0,
            effort: 73.0,
            running: true,
            touch: false,
        };
        for [expanded, compact] in Compression::LEVELS
            .windows(2)
            .map(|pair| [pair[0], pair[1]])
        {
            let edge = measurement.minimum(expanded);
            assert!(edge > measurement.minimum(compact));
            measurement.available = edge - 1.0;
            assert!(measurement.level(expanded) == compact);
            measurement.available = edge + HYSTERESIS - 1.0;
            assert!(measurement.level(compact) == compact);
            measurement.available = edge + HYSTERESIS;
            assert!(measurement.level(compact) == expanded);
        }
    }
}
