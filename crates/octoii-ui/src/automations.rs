//! Top-level Automations page (watches and scheduled timers).

use std::time::Duration;

use octara::prelude::*;
use octara_kit::{ButtonVariant, Size as ControlSize, button, text_field};
use octoii_core::agent::{WatchControl, WatchDirective, WatchTrigger};

use crate::{
    App,
    bridge::SharedWatches,
    design::{
        controls::themed_control,
        surface::{feature_page, hairline_divider, section_heading, themed_color},
        tokens::{SPACE_2, SPACE_3, SPACE_4},
    },
};

fn action_button(app: App, label: &'static str, click: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    themed_control(
        app,
        button(label, ControlSize::Sm, ButtonVariant::Secondary),
    )
    .on_press(click)
}

pub(crate) fn automations(b: &mut BuildCx<'_>, app: App) -> El {
    let minutes = b.signal(String::new());
    let reason = b.signal(String::new());
    let active = app
        .data
        .threads
        .read_only()
        .map(b, |thread| SharedWatches(thread.active_watches.clone()));
    let watches = b.derive_list(move |r| {
        let mut rows = Vec::new();
        for id in r.keys(active) {
            r.with_row(active, &id, |watches| {
                for watch in watches.into_iter().flat_map(|watches| watches.0.values()) {
                    let trigger = match watch.trigger {
                        WatchTrigger::Timer { .. } => "Timer",
                        WatchTrigger::External { .. } => "Watch",
                    };
                    rows.push((
                        format!("{id}/{}", watch.id),
                        (
                            id.clone(),
                            watch.id.clone(),
                            format!("{} · {trigger}", watch.reason),
                        ),
                    ));
                }
            });
        }
        rows
    });

    let body = col()
        .w(rel(1.0))
        .max_w(680.0)
        .align_self(AlignItems::Center)
        .px(SPACE_4)
        .py(SPACE_4)
        .gap(SPACE_4)
        .child(show(
            move |r| r.len(watches) == 0,
            move |_| {
                text("No watches or alarms are active")
                    .text_size(13.5)
                    .text_color(themed_color(app, ColorToken::TextMuted))
            },
        ))
        .child(each(watches, move |b, _, entry| {
            let watch = b.memo(move |r| entry.read(r));
            row()
                .gap(SPACE_2)
                .align(AlignItems::Center)
                .min_w(0.0)
                .py(SPACE_2)
                .child(
                    text(bind(move |r| {
                        r.get(watch)
                            .map(|(_, _, reason)| reason)
                            .unwrap_or_default()
                    }))
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(13.5)
                    .text_color(themed_color(app, ColorToken::TextMuted)),
                )
                .child(action_button(app, "Open thread", move |w| {
                    if let Some((id, _, _)) = w.get(watch) {
                        app.select(w, &id);
                    }
                }))
                .child(action_button(app, "Run now", move |w| {
                    if let Some((thread, id, _)) = w.get(watch) {
                        let runtime = app.runtime(w);
                        app.run(
                            w,
                            "Trigger watch",
                            async move {
                                runtime
                                    .control_watch(&thread, WatchControl::Trigger(id))
                                    .await
                            },
                            |_, _| {},
                        );
                    }
                }))
                .child(action_button(app, "Cancel", move |w| {
                    if let Some((thread, id, _)) = w.get(watch) {
                        let runtime = app.runtime(w);
                        app.run(
                            w,
                            "Cancel watch",
                            async move {
                                runtime
                                    .control_watch(
                                        &thread,
                                        WatchControl::Update(WatchDirective::Cancel(id)),
                                    )
                                    .await
                            },
                            |_, _| {},
                        );
                    }
                }))
        }))
        .child(show(
            move |r| r.get(app.layout.current).is_some(),
            move |_| {
                col()
                    .gap(SPACE_3)
                    .child(hairline_divider(app))
                    .child(section_heading("Schedule a timer for this thread"))
                    .child(
                        themed_control(app, text_field(minutes.into()))
                            .label("Delay in minutes")
                            .placeholder("Minutes"),
                    )
                    .child(
                        themed_control(app, text_field(reason.into()))
                            .label("Timer instructions")
                            .placeholder("What should the thread do?"),
                    )
                    .child(
                        action_button(app, "Schedule timer", move |w| {
                            let Some(thread) = w.get(app.layout.current) else {
                                return;
                            };
                            let Some(seconds) = w
                                .get(minutes)
                                .trim()
                                .parse::<u64>()
                                .ok()
                                .and_then(|value| value.checked_mul(60))
                                .filter(|value| *value > 0)
                            else {
                                app.report(w, "Enter a positive delay in minutes");
                                return;
                            };
                            let reason = w.get(reason);
                            let runtime = app.runtime(w);
                            app.run(
                                w,
                                "Schedule timer",
                                async move {
                                    runtime
                                        .schedule_watch(
                                            &thread,
                                            Duration::from_secs(seconds),
                                            reason,
                                        )
                                        .await
                                },
                                |_, _| {},
                            );
                        })
                        .align_self(AlignItems::Start),
                    )
            },
        ));

    feature_page(b, app, "Automations", "automations").child(body)
}
