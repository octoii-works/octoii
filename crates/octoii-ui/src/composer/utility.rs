use std::time::Duration;

use octara::prelude::*;
use octara_kit::{PopupOptions, button, popover};
use octoii_core::{agent::AgentPhase, permissions::Mode};
use octoii_ui_views::panel::{PanelState, open_changes};

use crate::{
    App,
    bridge::{SharedThread, SpendingCache, token_count},
    design::{
        menus::style_overlay_panel, primitives::GhostTrigger, scaffolds::ReadingWidthContext,
        stream::mono_meta, tokens::STATUSLINE_HEIGHT,
    },
};

use super::controls::{
    branch_status, effort_caption, effort_picker, effort_selection, mode_picker, model_label,
    model_picker,
};

pub(super) const BELT_HEIGHT: f32 = STATUSLINE_HEIGHT;
const RING_DELAY: Duration = Duration::from_millis(150);

fn context_percent(used: u64, limit: u64) -> Option<u64> {
    if used == 0 || limit == 0 {
        return None;
    }
    let pct = (used as f64 / limit as f64 * 100.0).round() as u64;
    (pct > 0).then_some(pct)
}

pub(super) fn belt(b: &mut BuildCx<'_>, app: App, projection: ReadSignal<SharedThread>) -> El {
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
    let has_branch = move |r: &mut ReadCx<'_>| {
        r.get(app.layout.current)
            .and_then(|id| app.data.workspace(r, &id))
            .is_some()
    };
    let has_diff = move |r: &mut ReadCx<'_>| r.get(diff).is_some();

    let context_signals = context_stats(b, app, projection);
    let context = context_signals.ratio;
    let context_summary = context_signals.summary;
    let context_slot = context_popover(b, app, projection, context, context_summary);

    let width_ctx = b.context::<ReadingWidthContext>();
    let compact_belt = b.memo(move |r| {
        r.get(app.layout.compact) || width_ctx.is_some_and(|ctx| r.get(ctx.0).compact_statusline())
    });

    row()
        .test_id("composer-utility-belt")
        .align(AlignItems::Center)
        .min_w(0.0)
        .h(BELT_HEIGHT)
        .px_0()
        .gap(5.0)
        .text_xs()
        .text_family(FontFamilyToken::Mono)
        .text_color(ColorToken::TextMuted)
        .child(show(
            move |r| !r.get(compact_belt) || !has_diff(r),
            move |b| branch_status(b, app).shrink(1.0),
        ))
        .child(show(
            move |r| !r.get(compact_belt) && has_branch(r) && has_diff(r),
            |_| separator_dot(),
        ))
        .child(diff_capsule(diff, app, panel))
        .child(show(
            move |r| !r.get(compact_belt) && r.get(app.status.copied_notice),
            move |_| {
                row()
                    .align(AlignItems::Center)
                    .gap(5.0)
                    .child(show(
                        move |r| has_branch(r) || has_diff(r),
                        |_| separator_dot(),
                    ))
                    .child(mono_meta("Copied").test_id("utility-copied"))
            },
        ))
        .child(spacer().grow(1.0).min_w(0.0))
        .child(belt_settings(
            b,
            app,
            app.composer.model,
            app.composer.mode,
            Some(context_slot),
        ))
}

pub(super) fn belt_settings(
    b: &mut BuildCx<'_>,
    app: App,
    model: Signal<String>,
    mode: Signal<Mode>,
    context: Option<View>,
) -> El {
    let width_ctx = b.context::<ReadingWidthContext>();
    let compact_belt = b.memo(move |r| {
        r.get(app.layout.compact) || width_ctx.is_some_and(|ctx| r.get(ctx.0).compact_statusline())
    });
    let effort = effort_selection(b, app, model);
    let model_caption = model_label(b, model);
    let effort_caption = effort_caption(b, effort);
    row()
        .align(AlignItems::Center)
        .gap(5.0)
        .shrink(0.0)
        .child(model_picker(b, app, model, model_caption))
        .child(show(
            move |r| !r.get(compact_belt),
            move |b| {
                row()
                    .align(AlignItems::Center)
                    .gap(5.0)
                    .shrink(0.0)
                    .child(separator_dot())
                    .child(effort_picker(b, app, model, effort, effort_caption))
            },
        ))
        .children(context)
        .child(show(
            move |r| !r.get(compact_belt),
            move |b| {
                row()
                    .align(AlignItems::Center)
                    .gap(5.0)
                    .shrink(0.0)
                    .child(separator_dot())
                    .child(mode_picker(b, mode))
            },
        ))
}

pub(super) fn belt_control(trigger: El) -> El {
    trigger
        .h(BELT_HEIGHT)
        .min_h(0.0)
        .when(When::Touch, |p| p.min_h(BELT_HEIGHT))
}

fn separator_dot() -> El {
    mono_meta("·").a11y_hidden()
}

#[derive(Clone, PartialEq)]
struct ContextStats {
    used: u64,
    limit: u64,
    input: u64,
    output: u64,
    cached: u64,
    cost_nanodollars: Option<u64>,
}

struct ContextSignals {
    ratio: ReadSignal<Option<(u64, u64)>>,
    summary: ReadSignal<Option<ContextStats>>,
}

fn context_stats(
    b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
) -> ContextSignals {
    let mut cache = SpendingCache::default();
    let mut cached_thread = None;
    let summary = b.memo(move |r| {
        let thread = r.get(app.layout.current);
        if cached_thread != thread {
            cached_thread = thread;
            cache = SpendingCache::default();
        }
        let spending = r.with(projection, |projection| {
            let Some(thread) = &projection.0 else {
                cache = SpendingCache::default();
                return None;
            };
            cache.update(thread)
        })?;
        let model = r.get(app.composer.model);
        let limit = r.with(app.composer.models, |models| {
            models
                .iter()
                .find(|entry| entry.id == model)?
                .context_length
                .filter(|&tokens| tokens > 0)
        })?;
        let used = spending.context.unwrap_or(0);
        Some(ContextStats {
            used,
            limit,
            input: spending.usage.input_tokens,
            output: spending.usage.output_tokens,
            cached: spending.usage.cached_tokens,
            cost_nanodollars: spending.usage.cost_nanodollars,
        })
    });
    let pair = b.memo(move |r| r.get(summary).map(|stats| (stats.used, stats.limit)));
    ContextSignals {
        ratio: pair,
        summary,
    }
}

fn delayed_visibility(
    b: &mut BuildCx<'_>,
    thread: Signal<Option<String>>,
    context: ReadSignal<Option<(u64, u64)>>,
) -> Signal<bool> {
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
    visible
}

fn context_popover(
    b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
    context: ReadSignal<Option<(u64, u64)>>,
    summary: ReadSignal<Option<ContextStats>>,
) -> View {
    let open = b.signal(false);
    let visible = delayed_visibility(b, app.layout.current, context);
    b.watch(
        move |r| r.get(context).and(r.get(app.layout.current)),
        move |w, _, _| {
            w.set_if_changed(open, false);
        },
    );
    show(
        move |r| {
            !r.get(app.layout.compact)
                && r.get(visible)
                && r.get(context)
                    .and_then(|(used, limit)| context_percent(used, limit))
                    .is_some()
        },
        move |b| {
            let trigger = belt_control(
                GhostTrigger::new(move |r: &mut ReadCx<'_>| {
                    r.get(context)
                        .and_then(|(used, limit)| context_percent(used, limit))
                        .map_or_else(String::new, |pct| format!("{pct}%"))
                })
                .mono()
                .build(),
            )
            .test_id("composer-context-percent")
            .px_0()
            .text_color(move |r: &mut ReadCx<'_>| {
                let high = r
                    .get(context)
                    .is_some_and(|(used, limit)| limit > 0 && (used as f64 / limit as f64) >= 0.85);
                if high {
                    ColorToken::Warning
                } else {
                    ColorToken::TextMuted
                }
            })
            .label("Context window")
            .a11y_value(move |r: &mut ReadCx<'_>| context_label(r.get(context)))
            .tooltip(move |r: &mut ReadCx<'_>| context_label(r.get(context)))
            .preserve_focus_on_press();

            let pop = popover(octara_kit::PopoverState::controlled(open.into()))
                .test_id("composer-context")
                .popup(
                    PopupOptions::default()
                        .placement(Placement::ABOVE.align(Align::End).fit(true))
                        .width(236.0),
                )
                .style_panel(|style| style_overlay_panel(style).p(10.0))
                .trigger(trigger)
                .content(move |_| {
                    let can_compact = move |r: &mut ReadCx<'_>| {
                        r.with(projection, |p| {
                            p.0.as_ref().is_some_and(|t| {
                                matches!(t.phase, AgentPhase::Idle | AgentPhase::Dormant)
                            })
                        })
                    };
                    col()
                        .test_id("composer-context-popover")
                        .gap(6.0)
                        .child(stat_row("Context", move |r| {
                            r.get(summary).map_or_else(String::new, |s| {
                                let pct = (s.used as f64 / s.limit as f64 * 100.0).round() as u64;
                                format!(
                                    "{pct}% · {} / {}",
                                    token_count(s.used),
                                    token_count(s.limit)
                                )
                            })
                        }))
                        .child(stat_row("Tokens", move |r| {
                            r.get(summary).map_or_else(String::new, |s| {
                                if s.cached > 0 {
                                    format!(
                                        "{} in · {} out · {} cached",
                                        token_count(s.input),
                                        token_count(s.output),
                                        token_count(s.cached)
                                    )
                                } else {
                                    format!(
                                        "{} in · {} out",
                                        token_count(s.input),
                                        token_count(s.output)
                                    )
                                }
                            })
                        }))
                        .child(stat_row("Cost", move |r| {
                            r.get(summary).and_then(|s| s.cost_nanodollars).map_or_else(
                                || "—".to_owned(),
                                |cost| format!("${:.4}", cost as f64 / 1e9),
                            )
                        }))
                        .child(
                            button("Compact")
                                .sm()
                                .ghost()
                                .test_id("composer-context-compact")
                                .disabled(move |r: &mut ReadCx<'_>| !can_compact(r))
                                .on_press(move |w| {
                                    w.set(open, false);
                                    if let Some(thread) = w.get(app.layout.current) {
                                        app.compact(w, &thread);
                                    }
                                })
                                .build()
                                .mt(2.0)
                                .bg(ColorToken::Text.alpha(0.04))
                                .hover(|style| style.bg(ColorToken::Text.alpha(0.08)))
                                .align_self(AlignItems::Start),
                        )
                })
                .build(b);
            row()
                .align(AlignItems::Center)
                .gap(5.0)
                .shrink(0.0)
                .child(separator_dot())
                .child(pop)
        },
    )
}

fn stat_row(label: &'static str, value: impl Fn(&mut ReadCx<'_>) -> String + 'static) -> El {
    row()
        .align(AlignItems::Center)
        .gap_1()
        .min_w(0.0)
        .child(
            text(label)
                .text_xs()
                .text_color(ColorToken::TextMuted)
                .grow(1.0),
        )
        .child(mono_meta(value).text_color(ColorToken::Text))
}

fn context_label(context: Option<(u64, u64)>) -> String {
    context.map_or_else(String::new, |(used, limit)| {
        let percent = used as f64 / limit as f64 * 100.0;
        format!("{percent:.0}% context used · {used} / {limit} tokens")
    })
}

fn diff_capsule(diff: ReadSignal<Option<(u64, u64)>>, app: App, panel: PanelState) -> View {
    show(
        move |r| r.get(diff).is_some(),
        move |_| {
            belt_control(
                button("")
                    .sm()
                    .ghost()
                    .on_press(move |w| open_changes(w, &app, panel, None))
                    .build()
                    .border(0.0)
                    .bg(Color::TRANSPARENT)
                    .cursor(CursorStyle::PointingHand)
                    .hover(|style| style.bg(Color::TRANSPARENT)),
            )
            .test_id("composer-diff")
            .label("Open changes")
            .a11y_value(move |r: &mut ReadCx<'_>| {
                let (added, removed) = r.get(diff).unwrap_or_default();
                format!("{added} additions, {removed} deletions")
            })
            .shrink(0.0)
            .px_0()
            .gap_1()
            .align(AlignItems::Center)
            .child(
                mono_meta(move |r: &mut ReadCx<'_>| {
                    format!("+{}", r.get(diff).unwrap_or_default().0)
                })
                .text_color(ColorToken::Success),
            )
            .child(
                mono_meta(move |r: &mut ReadCx<'_>| {
                    format!("−{}", r.get(diff).unwrap_or_default().1)
                })
                .text_color(ColorToken::Danger),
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
                let visible = delayed_visibility(b, thread, context);
                col()
                    .child(input().test_id("editor").autofocus())
                    .child(show(
                        move |r| r.get(visible) && r.get(context).is_some(),
                        |_| mono_meta("50%").test_id("composer-context-percent"),
                    ))
            }));
        let window = driver.launch(fixture).unwrap()[0];
        let runtime = driver.app().runtime();
        let start = runtime.now();
        let tree = runtime.window(window).unwrap().tree();
        let focus = tree.focus();
        assert_eq!(focus, Some(tree.test_ids("editor")[0]));
        assert!(tree.test_ids("composer-context-percent").is_empty());
        driver
            .advance_to(start + Duration::from_millis(149))
            .unwrap();
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert!(tree.test_ids("composer-context-percent").is_empty());
        driver.advance_to(start + RING_DELAY).unwrap();
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert_eq!(tree.focus(), focus);
        assert_eq!(tree.test_ids("composer-context-percent").len(), 1);
    }
}
