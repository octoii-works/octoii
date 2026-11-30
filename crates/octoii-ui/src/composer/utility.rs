use std::time::Duration;

use octara::prelude::*;
use octara_kit::button;
use octoii_core::agent::ThreadEvent;
use octoii_ui_views::panel::{PanelState, open_changes};

use crate::{
    App,
    bridge::{SharedEvents, SharedThread},
    design::{
        tokens::{RADIUS_SM, SPACE_1},
        workbench::{Border, telemetry},
    },
    theme::{DIFF_ADDED, DIFF_REMOVED},
};

use super::controls::{environment, mode_picker};

pub(super) const BELT_HEIGHT: f32 = 22.0;
const RING_SIZE: f32 = 16.0;
const RING_DELAY: Duration = Duration::from_millis(150);

pub(super) fn belt(b: &mut BuildCx<'_>, app: App, projection: ReadSignal<SharedThread>) -> El {
    row()
        .test_id("composer-utility-belt")
        .align(AlignItems::Center)
        .min_w(0.0)
        .h(BELT_HEIGHT)
        .px(SPACE_1)
        .gap(SPACE_1)
        .child(environment(b, app).shrink(1.0))
        .child(spacer().grow(1.0).min_w(0.0))
        .child(context_ring(b, app, projection))
        .child(diff_capsule(b, app))
        .child(mode_picker(b, app.composer.mode))
}

pub(super) fn belt_control(trigger: El) -> El {
    trigger
        .h(BELT_HEIGHT)
        .when(When::Touch, |p| p.min_h(BELT_HEIGHT))
}

fn context_ring(b: &mut BuildCx<'_>, app: App, projection: ReadSignal<SharedThread>) -> View {
    let timeline = b.memo(move |r| {
        r.with(projection, |projection| {
            let thread = projection.0.as_deref()?;
            Some((SharedEvents::from(thread), thread.active_window_start))
        })
    });
    let used = b.memo(move |r| {
        r.with(timeline, |source| {
            let (events, start) = source.as_ref()?;
            let mut through = u64::MAX;
            events
                .events
                .range(*start..)
                .rev()
                .find_map(|(&seq, event)| {
                    if seq > through {
                        return None;
                    }
                    match event.as_ref() {
                        ThreadEvent::AssistantTurn(reply) => {
                            Some(reply.context_tokens.unwrap_or(reply.usage.input_tokens))
                        }
                        ThreadEvent::CheckpointReverted {
                            through: restored, ..
                        } => {
                            through = *restored;
                            None
                        }
                        _ => None,
                    }
                })
        })
    });
    let limit = b.memo(move |r| {
        let model = r.get(app.composer.model);
        r.with(app.composer.models, |models| {
            models
                .iter()
                .find(|entry| entry.id == model)?
                .context_length
                .filter(|&tokens| tokens > 0)
        })
    });
    let context = b.memo(move |r| r.get(used).zip(r.get(limit)));
    context_indicator(b, app.layout.current, context)
}

fn context_indicator(
    b: &mut BuildCx<'_>,
    thread: Signal<Option<String>>,
    context: ReadSignal<Option<(u64, u64)>>,
) -> View {
    let visible = b.signal(false);
    let generation = b.signal(0_u64);
    b.watch(
        move |r| r.get(context).and(r.get(thread)),
        move |w, thread, _| {
            w.set_if_changed(visible, false);
            let next = w.get(generation).wrapping_add(1);
            w.set(generation, next);
            if thread.is_some() {
                w.spawn_in(w.scope(), "Show context usage", move |task| async move {
                    task.sleep(RING_DELAY).await;
                    task.write(|w| {
                        if w.get(generation) == next {
                            w.set_if_changed(visible, true);
                        }
                    });
                });
            }
        },
    );
    show(
        move |r| r.get(visible) && r.get(context).is_some(),
        move |_| {
            canvas(move |r, area| {
                let Some((used, limit)) = r.get(context) else {
                    return;
                };
                let stroke = Stroke::new(1.5).cap(LineCap::Round);
                let circle = Path::circle((8.0, 8.0), 6.5);
                area.stroke(&circle, &stroke, ColorToken::TextMuted.alpha(0.25));
                let fraction = (used as f32 / limit as f32).min(1.0);
                if fraction == 1.0 {
                    area.stroke(&circle, &stroke, ColorToken::Warning);
                } else if fraction > 0.0 {
                    let angle = fraction * std::f32::consts::TAU;
                    let end = (8.0 + 6.5 * angle.sin(), 8.0 - 6.5 * angle.cos());
                    let arc = Path::new().move_to((8.0, 1.5)).arc_to(
                        (6.5, 6.5),
                        0.0,
                        fraction > 0.5,
                        true,
                        end,
                    );
                    let tone = if fraction >= 0.85 {
                        ColorToken::Warning
                    } else {
                        ColorToken::TextMuted
                    };
                    area.stroke(&arc, &stroke, tone);
                }
            })
            .test_id("composer-context-ring")
            .size(RING_SIZE)
            .shrink(0.0)
            .role(Role::ProgressIndicator)
            .label("Context window")
            .a11y_value(move |r: &mut ReadCx<'_>| context_label(r.get(context)))
            .tooltip(move |r: &mut ReadCx<'_>| context_label(r.get(context)))
        },
    )
}

fn context_label(context: Option<(u64, u64)>) -> String {
    context.map_or_else(String::new, |(used, limit)| {
        let percent = used as f64 / limit as f64 * 100.0;
        format!("{percent:.0}% context used · {used} / {limit} tokens")
    })
}

fn diff_capsule(b: &mut BuildCx<'_>, app: App) -> View {
    let panel = PanelState::from_context(b);
    let diff = b.memo(move |r| {
        let thread = r.get(app.layout.current)?;
        r.with(app.workspace_info, |workspaces| {
            let files = &workspaces.get(&thread)?.files;
            (!files.is_empty()).then(|| {
                files.iter().fold((0_u64, 0_u64), |(added, removed), file| {
                    (
                        added.saturating_add(file.added),
                        removed.saturating_add(file.removed),
                    )
                })
            })
        })
    });
    show(
        move |r| r.get(diff).is_some(),
        move |_| {
            belt_control(
                Border::Hairline.apply(
                    button("")
                        .sm()
                        .ghost()
                        .on_press(move |w| open_changes(w, &app, panel, None))
                        .build(),
                ),
            )
            .test_id("composer-diff")
            .label("Open changes")
            .a11y_value(move |r: &mut ReadCx<'_>| {
                let (added, removed) = r.get(diff).unwrap_or_default();
                format!("{added} additions, {removed} deletions")
            })
            .shrink(0.0)
            .rounded(RADIUS_SM)
            .px(SPACE_1)
            .gap(SPACE_1)
            .align(AlignItems::Center)
            .child(
                telemetry(move |r: &mut ReadCx<'_>| {
                    format!("+{}", r.get(diff).unwrap_or_default().0)
                })
                .text_color(DIFF_ADDED),
            )
            .child(
                telemetry(move |r: &mut ReadCx<'_>| {
                    format!("−{}", r.get(diff).unwrap_or_default().1)
                })
                .text_color(DIFF_REMOVED),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use octara::{AppDefinition, WindowDefinition};
    use octara_inspect::HeadlessDriver;

    use super::*;

    #[test]
    fn context_indicator_waits_150_milliseconds_and_keeps_editor_focus() {
        let mut driver = HeadlessDriver::default();
        let fixture =
            AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), |b| {
                let thread = b.signal(Some("test-thread".to_owned()));
                let context = b.memo(|_| Some((64, 128)));
                col()
                    .child(input().test_id("editor").autofocus())
                    .child(context_indicator(b, thread, context))
            }));
        let window = driver.launch(fixture).unwrap()[0];
        let runtime = driver.app().runtime();
        let start = runtime.now();
        let tree = runtime.window(window).unwrap().tree();
        let focus = tree.focus();
        assert_eq!(focus, Some(tree.test_ids("editor")[0]));
        assert!(tree.test_ids("composer-context-ring").is_empty());
        driver
            .advance_to(start + Duration::from_millis(149))
            .unwrap();
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert!(tree.test_ids("composer-context-ring").is_empty());
        driver.advance_to(start + RING_DELAY).unwrap();
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert_eq!(tree.focus(), focus);
        assert_eq!(tree.test_ids("composer-context-ring").len(), 1);
    }
}
