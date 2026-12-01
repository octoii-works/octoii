use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{button, icon_button};
use octoii_ui_views::panel::PanelState;

use crate::{
    App,
    design::{keyed_by, workbench::ActionGlyph},
};

use super::{Draft, EditorControls, SendAction};

const ACTION_SIZE: f32 = 26.0;

pub(super) fn inline_controls(
    b: &mut BuildCx<'_>,
    app: App,
    draft: Draft,
    controls: EditorControls,
    panel: PanelState,
) -> El {
    row()
        .test_id("composer-controls")
        .align(AlignItems::Center)
        .gap_1()
        .shrink(0.0)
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
