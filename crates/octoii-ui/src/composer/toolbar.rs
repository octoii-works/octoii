use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, button, icon_button, popover};
use octoii_core::llm::ReasoningEffort;
use octoii_ui_views::panel::PanelState;

use crate::{
    App,
    design::{
        keyed_by,
        tokens::SPACE_1,
        workbench::{ActionGlyph, HAIRLINE, telemetry},
    },
};

use super::{
    Draft, EditorControls, SendAction,
    controls::{
        MODEL_MAX_WIDTH, effort_caption, effort_picker, effort_selection, model_label, model_picker,
    },
};

const ICON_WIDTH: f32 = 24.0;
const HYSTERESIS: f32 = 12.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlSize {
    Label,
    Icon,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Compression {
    Full,
    Compact,
    Overflow,
}

impl Compression {
    const LEVELS: [Self; 3] = [Self::Full, Self::Compact, Self::Overflow];

    fn minimum(self, model_w: f32, effort_w: f32, running: bool) -> f32 {
        let actions = if running { 2 } else { 1 } as f32 * 30.0;
        match self {
            Self::Full => model_w + effort_w + 18.0 + actions,
            Self::Compact => ICON_WIDTH * 2.0 + 8.0 + actions,
            Self::Overflow => ICON_WIDTH + actions,
        }
    }

    fn resolve(available: f32, model_w: f32, effort_w: f32, running: bool, prev: Self) -> Self {
        Self::LEVELS
            .into_iter()
            .enumerate()
            .find_map(|(index, level)| {
                let expanding = index < prev as usize;
                let margin = if expanding { HYSTERESIS } else { 0.0 };
                (available >= level.minimum(model_w, effort_w, running) + margin).then_some(level)
            })
            .unwrap_or(Self::Overflow)
    }
}

#[derive(Clone, Copy)]
struct Pickers {
    app: App,
    model: Signal<String>,
    model_label: ReadSignal<String>,
    effort: ReadSignal<Option<ReasoningEffort>>,
    effort_label: ReadSignal<String>,
}

impl Pickers {
    fn render_full(self, b: &mut BuildCx<'_>) -> El {
        row()
            .align(AlignItems::Center)
            .gap(2.0)
            .shrink(0.0)
            .child(model_picker(
                b,
                self.app,
                self.model,
                self.model_label,
                ControlSize::Label,
            ))
            .child(
                telemetry("·")
                    .text_size(11.5)
                    .text_color(ColorToken::TextMuted)
                    .select_none()
                    .a11y_hidden(),
            )
            .child(effort_picker(
                b,
                self.app,
                self.model,
                self.effort,
                self.effort_label,
                ControlSize::Label,
            ))
    }

    fn render_compact(self, b: &mut BuildCx<'_>) -> El {
        row()
            .align(AlignItems::Center)
            .gap(2.0)
            .shrink(0.0)
            .child(model_picker(
                b,
                self.app,
                self.model,
                self.model_label,
                ControlSize::Icon,
            ))
            .child(effort_picker(
                b,
                self.app,
                self.model,
                self.effort,
                self.effort_label,
                ControlSize::Icon,
            ))
    }

    fn render_overflow(self, b: &mut BuildCx<'_>) -> El {
        let open = b.signal(false);
        popover(octara_kit::PopoverState::controlled(open.into()))
            .test_id("composer-controls-overflow")
            .popup(PopupOptions::default().placement(Placement::ABOVE.align(Align::End).fit(true)))
            .style_panel(|style| {
                style
                    .bg(ColorToken::SurfaceElevated)
                    .border(1.0)
                    .border_color(HAIRLINE)
                    .rounded(8.0)
                    .p(4.0)
            })
            .trigger(
                icon_button(ActionGlyph::More.icon())
                    .label("Model and reasoning controls")
                    .build()
                    .size(ICON_WIDTH)
                    .text_color(ColorToken::TextMuted),
            )
            .content(move |b| {
                col()
                    .gap(SPACE_1)
                    .child(model_picker(
                        b,
                        self.app,
                        self.model,
                        self.model_label,
                        ControlSize::Label,
                    ))
                    .child(effort_picker(
                        b,
                        self.app,
                        self.model,
                        self.effort,
                        self.effort_label,
                        ControlSize::Label,
                    ))
            })
            .build(b)
    }
}

pub(super) fn inline_controls(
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
        model,
        model_label: model_label(b, model),
        effort,
        effort_label: effort_caption(b, effort),
    };
    let model_width = b.signal(None::<LayoutBox>);
    let effort_width = b.signal(None::<LayoutBox>);
    let viewport = b.viewport();
    let level = b.signal(Compression::Full);
    b.watch(
        move |r| {
            let mw = r.get(model_width)?.rect.w.min(MODEL_MAX_WIDTH);
            let ew = r.get(effort_width)?.rect.w;
            let running = r.get(controls.running);
            let compact = r.get(app.layout.compact);
            let vw = r.get(viewport).size.width;
            Some((compact, vw, mw, ew, running))
        },
        move |w, state, _| {
            let Some((compact, vw, mw, ew, running)) = *state else {
                return;
            };
            let prev = w.get(level);
            let next = if compact {
                Compression::Overflow
            } else {
                // Allow inline controls when desktop conversation has standard room.
                let available = (vw * 0.45).max(160.0);
                Compression::resolve(available, mw, ew, running, prev)
            };
            w.set_if_changed(level, next);
        },
    );

    row()
        .test_id("composer-controls")
        .align(AlignItems::Center)
        .gap(SPACE_1)
        .shrink(0.0)
        .child(
            row()
                .position(Position::Absolute)
                .top(0.0)
                .left(0.0)
                .w(512.0)
                .opacity(0.0)
                .pointer_events_none()
                .a11y_hidden()
                .text_size(11.5)
                .child(
                    text(pickers.model_label)
                        .text_family(FontFamilyToken::Mono)
                        .shrink(0.0)
                        .observe_geometry(model_width),
                )
                .child(
                    text(pickers.effort_label)
                        .text_family(FontFamilyToken::Mono)
                        .shrink(0.0)
                        .observe_geometry(effort_width),
                ),
        )
        .child(keyed_by(
            "composer-controls-projection",
            move |r| r.get(level),
            move |b, level| match level {
                Compression::Full => pickers.render_full(b),
                Compression::Compact => pickers.render_compact(b),
                Compression::Overflow => pickers.render_overflow(b),
            },
        ))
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
        .child(send_button(b, app, draft, controls, panel))
}

const ACTION_SIZE: f32 = 26.0;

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
        .tooltip("Stop work")
        .size(ACTION_SIZE)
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
        .size(ACTION_SIZE)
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
        .bg(ColorToken::Text)
        .text_color(ColorToken::Background)
        .disabled_style(|p| {
            p.bg(Color::TRANSPARENT)
                .text_color(ColorToken::TextMuted.alpha(0.45))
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
                    icons::ARROW_UP
                };
                icon(glyph.into()).size(14.0).a11y_hidden()
            },
        ))
}
