//! Thread automations backed by durable Siphon watches.

use std::{num::NonZeroU64, time::Duration};

use jiff::{
    Timestamp,
    civil::{DateTime, Time},
    tz::TimeZone,
};
use octara::prelude::*;
use octara_kit::{
    PopupOptions, combobox,
    headless::{Choice, ComboboxState, SelectionModel},
    text_area, text_field,
};
use octoii_client::ThreadWatches;
use octoii_core::agent::{
    AutomationRunOutcome, AutomationRunStatus, AutomationState, WatchControl, WatchDirective,
    WatchRecord, WatchTrigger,
};
use octoii_ui_core::{
    App,
    design::{
        inputs::SegmentedPill, keyed_by, menus::style_overlay_panel, navigation::history_controls,
        scaffolds::PaneScaffold,
    },
};

use crate::action_button;

#[derive(Clone, Eq, PartialEq)]
struct AutomationRow {
    thread: String,
    title: String,
    workspace: Option<String>,
    archived: bool,
    watch: WatchRecord,
}

pub fn automations(b: &mut BuildCx<'_>, app: App) -> El {
    let creating = b.signal(false);
    let inventory = b.signal(None::<Vec<ThreadWatches>>);
    let error = b.signal(None::<String>);
    let now = b.signal(now_ms());
    b.spawn("Read automations", move |task| async move {
        let Some(runtime) = task.write(|w| app.runtime(w)) else {
            return;
        };
        loop {
            let result = runtime.watched_threads().await;
            task.write(|w| match result {
                Ok(threads) => {
                    w.set_if_changed(inventory, Some(threads));
                    w.set_if_changed(error, None);
                }
                Err(err) => {
                    w.set_if_changed(error, Some(err.to_string()));
                }
            });
            task.sleep(Duration::from_secs(3)).await;
        }
    });
    b.spawn("Update automation countdowns", move |task| async move {
        loop {
            task.sleep(Duration::from_secs(1)).await;
            task.write(|w| w.set(now, now_ms()));
        }
    });
    let rows = b.derive_list(move |r| {
        let catalog = r.get(app.data.catalog);
        r.with(inventory, |value| {
            value
                .iter()
                .flatten()
                .flat_map(|thread| {
                    thread.watches.iter().map(|watch| {
                        let summary = &thread.thread;
                        (
                            format!("{}/{}", summary.id, watch.id),
                            AutomationRow {
                                thread: summary.id.clone(),
                                title: summary.title.clone(),
                                workspace: summary
                                    .workspace_id
                                    .as_ref()
                                    .and_then(|id| catalog.workspaces.get(id))
                                    .map(|workspace| workspace.name.clone()),
                                archived: summary.archived,
                                watch: watch.clone(),
                            },
                        )
                    })
                })
                .collect()
        })
    });

    let scroll_y = b.signal(0.0_f32);
    PaneScaffold::new(
        scroll_y.read_only(),
        col()
            .w(rel(1.0))
            .grow(1.0)
            .min_h(0.0)
            .min_w(0.0)
            .scroll_y()
            .child(
                col()
                    .w(rel(1.0))
                    .max_w(740.0)
                    .align_self(AlignItems::Center)
                    .px_4()
                    .py_4()
                    .gap_3()
                    .child(show(
                        move |r| !r.get(creating),
                        move |_| {
                            action_button("New automation", move |w| w.set(creating, true))
                                .test_id("new-automation")
                                .align_self(AlignItems::Start)
                        },
                    ))
                    .child(show(
                        move |r| r.get(creating),
                        move |b| creation_form(b, app, creating),
                    ))
                    .child(show(
                        move |r| r.get(error).is_some(),
                        move |_| muted(bind(move |r| r.get(error).unwrap_or_default())),
                    ))
                    .child(show(
                        move |r| {
                            r.with(inventory, |result| result.is_none()) && r.get(error).is_none()
                        },
                        move |_| muted("Loading automations…"),
                    ))
                    .child(show(
                        move |r| r.with(inventory, |result| result.is_some()) && r.len(rows) == 0,
                        move |_| muted("No automations yet"),
                    ))
                    .child(each(rows, move |b, _, entry| {
                        let record = b.memo(move |r| r.try_get(entry));
                        col().child(keyed_by(
                            "automation-row",
                            move |r| r.get(record),
                            move |_, entry| match entry {
                                Some(entry) => automation_row(app, entry, now),
                                None => col(),
                            },
                        ))
                    })),
            ),
    )
    .header_leading(
        row()
            .align(AlignItems::Center)
            .gap_3()
            .child(history_controls(
                "navigation",
                app.layout.workspace,
                move |w, step| app.travel(w, step),
            ))
            .child(
                text("Automations")
                    .id("workbench-route-focus")
                    .focusable()
                    .tab_index(-1)
                    .role(Role::Heading)
                    .level(1)
                    .text_base()
                    .text_weight(600),
            ),
    )
    .test_id("automations")
    .build()
}

fn automation_row(app: App, entry: &AutomationRow, now: Signal<u64>) -> El {
    let watch = &entry.watch;
    let thread = entry.thread.clone();
    let context = match &entry.workspace {
        Some(workspace) => format!("{workspace} / {}", entry.title),
        None => entry.title.clone(),
    };
    let archived = entry.archived;
    let status = watch.state;
    let kind = match &watch.trigger {
        WatchTrigger::Timer { .. } => "Once".into(),
        WatchTrigger::Interval { every_ms, .. } => {
            format!("Every {} min", every_ms.get() / 60_000)
        }
        WatchTrigger::Daily {
            time, time_zone, ..
        } => {
            format!("Daily at {} ({time_zone})", time.strftime("%H:%M"))
        }
        WatchTrigger::ThreadSettled { target, .. } => {
            format!(
                "Thread {:02x}{:02x}{:02x}{:02x} settled",
                target.0[0], target.0[1], target.0[2], target.0[3]
            )
        }
        WatchTrigger::External { filter } => {
            if filter["type"] == "webhook" {
                "Webhook".into()
            } else {
                filter["type"]
                    .as_str()
                    .map(|kind| format!("External ({kind})"))
                    .unwrap_or_else(|| "External event".into())
            }
        }
    };
    let next = watch.trigger.deadline().map(|at| (at, local_time(at)));
    let last = watch
        .automation
        .as_ref()
        .and_then(|details| details.last_run);
    let actions = row()
        .min_w(0.0)
        .wrap(FlexWrap::Wrap)
        .gap_2()
        .child(action_button("Open thread", move |w| {
            app.select(w, &thread)
        }))
        .children(
            (!archived)
                .then(|| watch_action(app, entry, "run-now", "Run now", WatchControl::Trigger)),
        )
        .children(
            (!archived && status == AutomationState::Scheduled)
                .then(|| watch_action(app, entry, "pause", "Pause", WatchControl::Pause)),
        )
        .children(
            (!archived && status == AutomationState::Paused)
                .then(|| watch_action(app, entry, "resume", "Resume", WatchControl::Resume)),
        )
        .child(watch_action(app, entry, "delete", "Delete", |id| {
            WatchControl::Update(WatchDirective::Cancel(id))
        }));

    col()
        .gap_2()
        .pt(sp(2.0))
        .pb(sp(2.0))
        .child(text(watch.name().to_owned()).text_sm().text_weight(550))
        .child(muted(format!("{context}  ·  {kind}")))
        .child(
            text(bind(move |r| {
                if archived {
                    return "Thread archived".to_owned();
                }
                match (status, &next) {
                    (AutomationState::Paused, _) => "Paused".into(),
                    (AutomationState::Completed, _) => "Schedule ended".into(),
                    (AutomationState::Scheduled, None) => "Waiting for an event".into(),
                    (AutomationState::Scheduled, Some((next, label))) => {
                        let remaining = next.saturating_sub(r.get(now)).div_ceil(1_000);
                        let countdown = match remaining {
                            0 => "due now".to_owned(),
                            1..60 => format!("in {remaining}s"),
                            60..3600 => format!("in {}m {}s", remaining / 60, remaining % 60),
                            _ => format!("in {}h {}m", remaining / 3600, remaining / 60 % 60),
                        };
                        format!("Next {label} · {countdown}")
                    }
                }
            }))
            .text_sm()
            .text_color(ColorToken::TextMuted),
        )
        .children(last.map(|run| {
            let status = match run.status {
                AutomationRunStatus::Queued => "Queued",
                AutomationRunStatus::Running { .. } => "Running",
                AutomationRunStatus::Finished(AutomationRunOutcome::Succeeded) => "Succeeded",
                AutomationRunStatus::Finished(AutomationRunOutcome::Failed) => "Failed",
                AutomationRunStatus::Finished(AutomationRunOutcome::Interrupted) => "Interrupted",
                AutomationRunStatus::Finished(AutomationRunOutcome::Stopped) => "Stopped",
            };
            muted(format!(
                "Last run · {status} · {}",
                local_time(run.triggered_at)
            ))
            .test_id(format!("automation-{}-last-run", watch.id))
        }))
        .child(actions)
        .test_id(format!("automation-{}", watch.id))
}

fn watch_action(
    app: App,
    entry: &AutomationRow,
    action_id: &str,
    label: &'static str,
    control: impl Fn(String) -> WatchControl + 'static,
) -> El {
    let thread = entry.thread.clone();
    let id = entry.watch.id.clone();
    let test_id = format!("automation-{id}-{action_id}");
    action_button(label, move |w| {
        let runtime = app.runtime(w);
        let thread = thread.clone();
        let control = control(id.clone());
        app.run(
            w,
            label,
            async move { runtime.control_watch(&thread, control).await },
            |_, _| {},
        );
    })
    .test_id(test_id)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Preset {
    Once,
    Interval,
    Daily,
    Webhook,
}

impl Preset {
    fn trigger(self, input: &str, now: u64) -> Result<WatchTrigger, String> {
        let input = input.trim();
        match self {
            Self::Once => {
                let local = DateTime::strptime("%Y-%m-%d %H:%M", input)
                    .map_err(|_| "Enter a local date and time as YYYY-MM-DD HH:MM")?;
                let zone = TimeZone::try_system().map_err(|e| e.to_string())?;
                let at = zone
                    .to_ambiguous_timestamp(local)
                    .unambiguous()
                    .map_err(|_| "That local time is ambiguous. Choose another time.")?;
                let at = u64::try_from(at.as_millisecond())
                    .ok()
                    .filter(|at| *at > now)
                    .ok_or("Choose a time in the future")?;
                Ok(WatchTrigger::Timer { at })
            }
            Self::Interval => {
                let every_ms = input
                    .parse::<u64>()
                    .ok()
                    .and_then(|minutes| minutes.checked_mul(60_000))
                    .and_then(NonZeroU64::new)
                    .ok_or("Enter a positive number of whole minutes")?;
                let at = now
                    .checked_add(every_ms.get())
                    .ok_or("Interval is out of range")?;
                Ok(WatchTrigger::Interval { at, every_ms })
            }
            Self::Daily => {
                let time =
                    Time::strptime("%H:%M", input).map_err(|_| "Enter a daily time as HH:MM")?;
                let zone = TimeZone::try_system().map_err(|e| e.to_string())?;
                let time_zone = zone
                    .iana_name()
                    .ok_or("The local time zone has no IANA name")?;
                WatchTrigger::daily(time, time_zone.into(), now)
                    .ok_or_else(|| "The local time zone cannot schedule this time".into())
            }
            Self::Webhook => {
                let filter =
                    serde_json::from_str(input).map_err(|_| "Enter a JSON object to match")?;
                WatchTrigger::webhook(filter).ok_or_else(|| "Enter a JSON object to match".into())
            }
        }
    }
}

fn creation_form(b: &mut BuildCx<'_>, app: App, creating: Signal<bool>) -> El {
    let catalog = b.sample(app.data.catalog);
    let current = b.sample(app.layout.current).filter(|id| {
        catalog
            .threads
            .get(id)
            .is_some_and(|thread| !thread.archived)
    });
    let target = b.signal(current);
    let name = b.signal(String::new());
    let instructions = b.signal(String::new());
    let input = b.signal(String::new());
    let preset = b.signal(Preset::Once);
    let creating_record = b.signal(false);
    let error = b.signal(None::<String>);
    let options = b.derive_list(move |r| {
        let catalog = r.get(app.data.catalog);
        catalog
            .threads
            .values()
            .filter(|thread| !thread.archived)
            .map(|thread| {
                let mut choice = Choice::new(&thread.title);
                if let Some(workspace) = thread
                    .workspace_id
                    .as_ref()
                    .and_then(|id| catalog.workspaces.get(id))
                {
                    choice = choice.description(&workspace.name);
                }
                (thread.id.clone(), choice)
            })
            .collect()
    });
    let selection = SelectionModel::single(b, target);
    let thread_picker = combobox(ComboboxState::new(b, options, selection))
        .test_id("automation-target")
        .label("Target thread")
        .options(options)
        .placeholder("Search threads…")
        .popup(PopupOptions::default().width(300.0))
        .style_panel(style_overlay_panel)
        .render(crate::settings::sections::choice_details(target.into()));
    let schedule = SegmentedPill::new(
        "automation-trigger",
        "Trigger",
        preset.into(),
        [
            (Preset::Once, "Once", "once"),
            (Preset::Interval, "Interval", "interval"),
            (Preset::Daily, "Daily", "daily"),
            (Preset::Webhook, "Webhook", "webhook"),
        ],
    )
    .build(b);

    col()
        .gap_3()
        .child(
            text("New automation")
                .role(Role::Heading)
                .level(3)
                .text_sm()
                .text_weight(600),
        )
        .child(thread_picker)
        .child(field(name, "automation-name", "Name", "Automation name"))
        .child(
            text_area(instructions.into())
                .build()
                .rows(2, 4)
                .label("Instructions")
                .test_id("automation-instructions")
                .placeholder("What should the thread do?"),
        )
        .child(schedule)
        .child(keyed_by(
            "automation-preset",
            move |r| r.get(preset),
            move |_, preset| match preset {
                Preset::Once => field(
                    input,
                    "automation-trigger-value",
                    "Local date and time",
                    "YYYY-MM-DD HH:MM",
                ),
                Preset::Interval => field(
                    input,
                    "automation-trigger-value",
                    "Repeat every (minutes)",
                    "Minutes",
                ),
                Preset::Daily => field(input, "automation-trigger-value", "Local time", "HH:MM"),
                Preset::Webhook => col()
                    .gap_2()
                    .child(field(
                        input,
                        "automation-trigger-value",
                        "Webhook filter",
                        r#"{"event":"ready"}"#,
                    ))
                    .child(muted(
                        "Matches events received by the daemon's webhook service.",
                    )),
            },
        ))
        .child(show(
            move |r| r.get(error).is_some(),
            move |_| muted(bind(move |r| r.get(error).unwrap_or_default())),
        ))
        .child(
            row()
                .gap_2()
                .child(
                    action_button("Create", move |w| {
                        let Some(thread) = w.get(target).filter(|id| {
                            w.read(|r| {
                                r.with(app.data.catalog, |catalog| {
                                    catalog
                                        .threads
                                        .get(id)
                                        .is_some_and(|thread| !thread.archived)
                                })
                            })
                        }) else {
                            w.set(error, Some("Select an active thread".into()));
                            return;
                        };
                        let trigger = match w.get(preset).trigger(&w.get(input), now_ms()) {
                            Ok(trigger) => trigger,
                            Err(message) => {
                                w.set(error, Some(message));
                                return;
                            }
                        };
                        let name = w.get(name);
                        let instructions = w.get(instructions);
                        w.set(error, None);
                        w.set(creating_record, true);
                        let runtime = app.runtime(w);
                        app.run(
                            w,
                            "Create automation",
                            async move {
                                Ok::<_, std::convert::Infallible>(
                                    runtime
                                        .schedule_automation(&thread, name, instructions, trigger)
                                        .await,
                                )
                            },
                            move |w, result| {
                                if w.try_get(creating_record).is_none() {
                                    return;
                                }
                                w.set(creating_record, false);
                                match result {
                                    Ok(_) => w.set(creating, false),
                                    Err(err) => w.set(error, Some(err.to_string())),
                                }
                            },
                        );
                    })
                    .disabled(move |r: &mut ReadCx<'_>| r.get(creating_record))
                    .test_id("create-automation"),
                )
                .child(
                    action_button("Cancel", move |w| w.set(creating, false))
                        .disabled(move |r: &mut ReadCx<'_>| r.get(creating_record)),
                ),
        )
}

fn field(
    signal: Signal<String>,
    id: &'static str,
    label: &'static str,
    placeholder: &'static str,
) -> El {
    col().child(
        text_field(signal.into())
            .build()
            .label(label)
            .placeholder(placeholder)
            .test_id(id),
    )
}

fn muted(value: impl IntoText) -> El {
    text(value).text_sm().text_color(ColorToken::TextMuted)
}

fn now_ms() -> u64 {
    Timestamp::now().as_millisecond() as u64
}

fn local_time(ms: u64) -> String {
    let Ok(timestamp) = Timestamp::from_millisecond(ms as i64) else {
        return "out of range".into();
    };
    timestamp
        .to_zoned(TimeZone::system())
        .strftime("%b %d, %H:%M")
        .to_string()
}
