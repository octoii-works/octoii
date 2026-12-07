use super::*;
use octara_kit::{disclosure, text_area, text_field};
use octoii_core::{
    DriverKind, ProcKind, SpawnRequest,
    schedule::{
        ScheduleId, ScheduleKind, ScheduleNotice, ScheduleRunStatus, ScheduleSource, ScheduleSpec,
        ScheduleTarget, Trigger,
    },
};

type Key = (SessionId, ScheduleId);

#[derive(Clone, Default, PartialEq)]
pub(super) struct Schedules {
    pub(super) rows: Vec<ScheduleView>,
    loaded: bool,
    now_ms: u64,
    selected: Option<Key>,
    confirm_remove: bool,
    form: Option<Form>,
}

impl Schedules {
    pub(super) fn begin_form(&mut self, source: Option<(SessionId, Option<ProcInstance>)>) {
        self.form = Some(Form {
            source,
            ..Form::default()
        });
    }

    pub(super) fn disconnect(&mut self) {
        self.rows.clear();
        self.loaded = false;
        self.confirm_remove = false;
    }

    pub(super) fn replace(&mut self, rows: Vec<ScheduleView>, now_ms: u64) {
        self.loaded = true;
        self.rows = rows;
        self.now_ms = now_ms;
    }

    pub(super) fn update(&mut self, request: Option<ScheduleRequest>, reply: ScheduleReply) {
        match reply {
            ScheduleReply::List(rows) => self.replace(rows, self.now_ms),
            ScheduleReply::Item(view) => {
                let key = address(&view);
                if let Some(old) = self.rows.iter_mut().find(|row| address(row) == key) {
                    *old = *view;
                } else {
                    self.rows.push(*view);
                }
                if request.is_none() {
                    self.form = None;
                    self.selected = Some(key);
                }
            }
            ScheduleReply::Removed => {
                if let Some(ScheduleRequest::Remove { session, id }) = request {
                    self.rows.retain(|row| address(row) != (session, id));
                    self.selected = None;
                    self.confirm_remove = false;
                }
            }
        }
    }
}

fn address(row: &ScheduleView) -> Key {
    (row.schedule.session, row.schedule.id)
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Frequency {
    #[default]
    Once,
    Daily,
    Weekdays,
    Interval,
    Cron,
}

#[derive(Clone, PartialEq)]
struct Form {
    source: Option<(SessionId, Option<ProcInstance>)>,
    kind: ScheduleKind,
    frequency: Frequency,
    minutes: String,
    time: String,
    cron: String,
    timezone: String,
    title: String,
    content: String,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            source: None,
            kind: ScheduleKind::Notify,
            frequency: Frequency::Once,
            minutes: "15".into(),
            time: "09:00".into(),
            cron: "0 9 * * *".into(),
            timezone: "UTC".into(),
            title: String::new(),
            content: String::new(),
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Create {
    session: SessionId,
    title: String,
    timing: Timing,
    target: ScheduleTarget,
}

#[derive(Clone, PartialEq)]
enum Timing {
    After(u64),
    Trigger(Trigger),
}

impl Create {
    pub(super) fn request(self, now_ms: u64) -> ScheduleRequest {
        ScheduleRequest::Create {
            schedule: ScheduleSpec {
                session: self.session,
                title: self.title,
                host: None,
                trigger: match self.timing {
                    Timing::After(delay) => Trigger::Once {
                        at_ms: now_ms.saturating_add(delay),
                    },
                    Timing::Trigger(trigger) => trigger,
                },
                target: self.target,
                policy: Default::default(),
            },
        }
    }
}

impl Form {
    fn creation(&self) -> Result<Create, &'static str> {
        let (session, proc) = self
            .source
            .ok_or("Select a session and reopen the schedule form.")?;
        let title = self.title.trim();
        if title.is_empty() {
            return Err("Enter a schedule title.");
        }
        let timing = match self.frequency {
            Frequency::Once | Frequency::Interval => {
                let ms = self
                    .minutes
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|&minutes| minutes > 0)
                    .and_then(|minutes| minutes.checked_mul(60_000))
                    .ok_or("Enter a positive number of minutes.")?;
                if self.frequency == Frequency::Once {
                    Timing::After(ms)
                } else {
                    Timing::Trigger(Trigger::Interval { every_ms: ms })
                }
            }
            Frequency::Daily | Frequency::Weekdays => {
                let (hour, minute) =
                    parse_time(&self.time).ok_or("Enter a time in HH:MM format.")?;
                let days = if self.frequency == Frequency::Weekdays {
                    "1-5"
                } else {
                    "*"
                };
                Timing::Trigger(Trigger::Calendar {
                    cron: format!("{minute} {hour} * * {days}"),
                    timezone: self.timezone.trim().into(),
                })
            }
            Frequency::Cron => Timing::Trigger(Trigger::Calendar {
                cron: self.cron.trim().into(),
                timezone: self.timezone.trim().into(),
            }),
        };
        let target = match self.kind {
            ScheduleKind::Notify => ScheduleTarget::Notify {
                title: title.into(),
                body: self.content.clone(),
            },
            ScheduleKind::Wake => ScheduleTarget::Wake {
                target: proc.ok_or("Focus the agent process you want to wake.")?,
                message: (!self.content.trim().is_empty()).then(|| self.content.clone()),
                fresh: true,
            },
            ScheduleKind::Spawn => ScheduleTarget::Spawn {
                spec: Box::new(SpawnRequest {
                    kind: ProcKind::Agent,
                    driver: DriverKind::Builtin,
                    initial_input: Some(self.content.clone()),
                    ..Default::default()
                }),
            },
            ScheduleKind::Script => ScheduleTarget::Script {
                source: self.content.clone(),
            },
        };
        Ok(Create {
            session,
            title: title.into(),
            timing,
            target,
        })
    }
}

fn parse_time(value: &str) -> Option<(u8, u8)> {
    let (hour, minute) = value.trim().split_once(':')?;
    let (hour, minute) = (hour.parse().ok()?, minute.parse().ok()?);
    (hour < 24 && minute < 60).then_some((hour, minute))
}

impl Shell {
    pub(super) fn schedules(self, _b: &mut BuildCx<'_>) -> View {
        tool_view(
            move |r| r.with(self.tools, |tools| tools.schedule.form.is_some()),
            move |b, editing| {
                if *editing {
                    self.schedule_form(b)
                } else {
                    self.schedule_list()
                }
            },
        )
    }

    fn schedule_list(self) -> View {
        vstack()
            .fill()
            .min_height(0)
            .spacing(spacing_steps(2.))
            .test_id("schedule-list")
            .child(
                hstack()
                    .child(
                        button("New schedule")
                            .test_id("schedule-new")
                            .on_tap(move |w| self.run(w, Action::NewSchedule)),
                    )
                    .child(button("Refresh").ghost().on_tap(move |w| {
                        self.request_tool(
                            w,
                            Request::Schedule(ScheduleRequest::List { session: None }),
                        )
                    })),
            )
            .child(tool_view(
                move |r| {
                    r.with(self.tools, |tools| {
                        let state = &tools.schedule;
                        (
                            state.loaded,
                            state.rows.clone(),
                            state.selected,
                            state.confirm_remove,
                            state.now_ms,
                        )
                    })
                },
                move |_, (loaded, rows, selected, confirm, now)| {
                    let mut list = vstack()
                        .grow(1.)
                        .min_height(0)
                        .fill_width()
                        .spacing(spacing_steps(2.))
                        .scroll(Axis::Vertical)
                        .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_Y);
                    if rows.is_empty() {
                        list = list.child(caption(if *loaded {
                            "No schedules"
                        } else {
                            "Loading schedules…"
                        }));
                    }
                    for row in rows {
                        let key = address(row);
                        list = list.child(self.schedule_row(
                            row,
                            *selected == Some(key),
                            *confirm,
                            *now,
                        ));
                    }
                    list
                },
            ))
            .into_view()
    }

    fn schedule_row(self, row: &ScheduleView, selected: bool, confirm: bool, now_ms: u64) -> El {
        let schedule = &row.schedule;
        let (session, id) = address(row);
        let enabled = schedule.enabled;
        let name = schedule.title.clone();
        let meta = format!(
            "{} · {} · {}{}",
            kind_label(schedule.target.kind()),
            host_label(self.host, schedule.host),
            next_label(row.next_at_ms, enabled, now_ms),
            if matches!(schedule.source, ScheduleSource::Script { .. }) {
                " · Script"
            } else {
                ""
            }
        );
        let mut result =
            card()
                .fill_width()
                .test_id(format!("schedule-{id}"))
                .child(button(name).ghost().on_tap(move |w| {
                    self.update_schedule(w, |state| {
                        state.selected = (!selected).then_some((session, id));
                        state.confirm_remove = false;
                    })
                }))
                .child(caption(meta))
                .child(
                    hstack()
                        .child(
                            button(if enabled { "Pause" } else { "Resume" })
                                .ghost()
                                .control_size(ControlSize::Small)
                                .on_tap(move |w| {
                                    self.request_tool(
                                        w,
                                        Request::Schedule(ScheduleRequest::SetEnabled {
                                            session,
                                            id,
                                            enabled: !enabled,
                                        }),
                                    )
                                }),
                        )
                        .child(button("Run now").control_size(ControlSize::Small).on_tap(
                            move |w| {
                                self.request_tool(
                                    w,
                                    Request::Schedule(ScheduleRequest::Run { session, id }),
                                )
                            },
                        )),
                );
        if selected {
            for run in &row.recent {
                result = result.child(caption(format!(
                    "{} · {}",
                    status_label(run.status),
                    utc_clock(run.observed_ms)
                )));
            }
            result =
                result.child(if confirm {
                    hstack()
                        .child(button("Cancel").ghost().on_tap(move |w| {
                            self.update_schedule(w, |state| state.confirm_remove = false)
                        }))
                        .child(button("Remove schedule").on_tap(move |w| {
                            self.request_tool(
                                w,
                                Request::Schedule(ScheduleRequest::Remove { session, id }),
                            )
                        }))
                } else {
                    hstack().child(button("Remove…").ghost().on_tap(move |w| {
                        self.update_schedule(w, |state| state.confirm_remove = true)
                    }))
                });
        }
        result
    }

    fn schedule_form(self, b: &mut BuildCx<'_>) -> View {
        let title = self.form_field(
            b,
            |form| form.title.clone(),
            |form, value| form.title = value,
        );
        let content = self.form_field(
            b,
            |form| form.content.clone(),
            |form, value| form.content = value,
        );
        vstack()
            .fill()
            .min_height(0)
            .scroll(Axis::Vertical)
            .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_Y)
            .spacing(spacing_steps(2.))
            .test_id("schedule-form")
            .child(
                vstack().child(caption("Type")).child(
                    hstack()
                        .child(self.kind_choice(ScheduleKind::Notify))
                        .child(self.kind_choice(ScheduleKind::Wake))
                        .child(self.kind_choice(ScheduleKind::Spawn))
                        .child(self.kind_choice(ScheduleKind::Script)),
                ),
            )
            .child(
                vstack()
                    .child(caption("Frequency"))
                    .child(
                        hstack()
                            .child(self.frequency_choice(Frequency::Once, "Once"))
                            .child(self.frequency_choice(Frequency::Daily, "Daily"))
                            .child(self.frequency_choice(Frequency::Weekdays, "Weekdays"))
                            .child(self.frequency_choice(Frequency::Interval, "Interval")),
                    )
                    .child(tool_view(
                        move |r| {
                            r.with(self.tools, |tools| {
                                tools.schedule.form.as_ref().map(|form| form.frequency)
                            })
                        },
                        move |b, frequency| self.frequency_fields(b, *frequency),
                    ))
                    .child(
                        disclosure(false)
                            .header(caption("Cron"))
                            .content(move |_| {
                                self.frequency_choice(Frequency::Cron, "Use cron expression")
                            })
                            .build(b),
                    ),
            )
            .child(
                vstack()
                    .child(caption("Execution Host"))
                    .child(text("Automatic · This Host")),
            )
            .child(
                vstack()
                    .child(caption("Content"))
                    .child(text_field(title).placeholder("Title").fill_width())
                    .child(
                        text_area(content)
                            .placeholder("Reminder, message, or script source")
                            .rows(3, 8)
                            .fill_width(),
                    ),
            )
            .child(
                hstack()
                    .child(
                        button("Cancel")
                            .ghost()
                            .on_tap(move |w| self.update_schedule(w, |state| state.form = None)),
                    )
                    .child(button("Create schedule").on_tap(move |w| self.submit_schedule(w))),
            )
            .into_view()
    }

    fn kind_choice(self, kind: ScheduleKind) -> impl IntoView {
        button(kind_label(kind))
            .control_size(ControlSize::Small)
            .selected(move |r: &mut ReadCx<'_>| {
                r.with(self.tools, |tools| {
                    tools
                        .schedule
                        .form
                        .as_ref()
                        .is_some_and(|form| form.kind == kind)
                })
            })
            .on_tap(move |w| {
                self.update_schedule(w, |state| {
                    if let Some(form) = &mut state.form {
                        form.kind = kind;
                    }
                })
            })
    }

    fn frequency_choice(self, frequency: Frequency, label: &'static str) -> impl IntoView {
        button(label)
            .control_size(ControlSize::Small)
            .selected(move |r: &mut ReadCx<'_>| {
                r.with(self.tools, |tools| {
                    tools
                        .schedule
                        .form
                        .as_ref()
                        .is_some_and(|form| form.frequency == frequency)
                })
            })
            .on_tap(move |w| {
                self.update_schedule(w, |state| {
                    if let Some(form) = &mut state.form {
                        form.frequency = frequency;
                    }
                })
            })
    }

    fn frequency_fields(self, b: &mut BuildCx<'_>, frequency: Option<Frequency>) -> El {
        if matches!(
            frequency,
            Some(Frequency::Daily | Frequency::Weekdays | Frequency::Cron)
        ) {
            let timezone = self.form_field(
                b,
                |form| form.timezone.clone(),
                |form, value| form.timezone = value,
            );
            let expression = if frequency == Some(Frequency::Cron) {
                text_field(self.form_field(
                    b,
                    |form| form.cron.clone(),
                    |form, value| form.cron = value,
                ))
                .placeholder("Five-field cron")
            } else {
                text_field(self.form_field(
                    b,
                    |form| form.time.clone(),
                    |form, value| form.time = value,
                ))
                .placeholder("HH:MM")
            };
            hstack()
                .child(expression)
                .child(text_field(timezone).placeholder("Time zone"))
        } else {
            let minutes = self.form_field(
                b,
                |form| form.minutes.clone(),
                |form, value| form.minutes = value,
            );
            hstack()
                .child(text_field(minutes).placeholder("Minutes"))
                .child(caption(if frequency == Some(Frequency::Once) {
                    "Minutes from now"
                } else {
                    "Minutes between runs"
                }))
        }
    }

    fn form_field(
        self,
        b: &mut BuildCx<'_>,
        read: fn(&Form) -> String,
        write: fn(&mut Form, String),
    ) -> Binding<String> {
        b.binding(
            move |r| {
                r.with(self.tools, |tools| {
                    tools.schedule.form.as_ref().map(read).unwrap_or_default()
                })
            },
            move |w, value| {
                self.update_schedule(w, |state| {
                    if let Some(form) = &mut state.form {
                        write(form, value);
                    }
                })
            },
        )
    }

    fn submit_schedule(self, w: &mut WriteCx<'_>) {
        let mut tools = w.get(self.tools);
        let Some(form) = &tools.schedule.form else {
            return;
        };
        match form.creation() {
            Ok(create) => self.request_tool(w, Request::CreateSchedule(create)),
            Err(error) => {
                tools.error = Some(error.into());
                w.set_if_changed(self.tools, tools);
            }
        }
    }

    fn update_schedule(self, w: &mut WriteCx<'_>, update: impl FnOnce(&mut Schedules)) {
        let mut tools = w.get(self.tools);
        update(&mut tools.schedule);
        w.set_if_changed(self.tools, tools);
    }

    pub(crate) fn schedule_card(self, notice: &ScheduleNotice) -> El {
        let (session, id) = (notice.session, notice.id);
        let time = notice.at_ms.map(utc_clock);
        let when = match notice.status {
            Some(status) => time.map_or_else(
                || status_label(status).into(),
                |time| format!("{} · {time}", status_label(status)),
            ),
            None => time.unwrap_or_else(|| "Event trigger".into()),
        };
        let details = format!(
            "{} · {} · {}",
            kind_label(notice.kind),
            host_label(self.host, notice.host),
            when,
        );
        card()
            .test_id("entry-schedule-status")
            .child(text(notice.title.clone()))
            .child(caption(details))
            .child(
                notice
                    .body
                    .as_ref()
                    .map(|body| text(body.clone()).text_wrap(TextWrap::Words)),
            )
            .child(notice.status.is_none().then(|| {
                hstack()
                    .child(
                        button("Run now")
                            .control_size(ControlSize::Small)
                            .on_tap(move |w| {
                                self.request_tool(
                                    w,
                                    Request::Schedule(ScheduleRequest::Run { session, id }),
                                )
                            }),
                    )
                    .child(
                        button("Manage")
                            .control_size(ControlSize::Small)
                            .ghost()
                            .on_tap(move |w| {
                                self.run(w, Action::OpenSchedules);
                                if !w.with(self.security, Option::is_some) {
                                    self.update_schedule(w, |state| {
                                        state.form = None;
                                        state.selected = Some((session, id));
                                    });
                                }
                            }),
                    )
            }))
    }
}

fn kind_label(kind: ScheduleKind) -> &'static str {
    match kind {
        ScheduleKind::Notify => "Reminder",
        ScheduleKind::Wake => "Wake",
        ScheduleKind::Spawn => "Spawn",
        ScheduleKind::Script => "Script",
    }
}

fn status_label(status: ScheduleRunStatus) -> &'static str {
    match status {
        ScheduleRunStatus::Queued => "Queued",
        ScheduleRunStatus::Running => "Running",
        ScheduleRunStatus::Done => "Done",
        ScheduleRunStatus::Skipped => "Skipped",
        ScheduleRunStatus::Failed => "Failed",
        ScheduleRunStatus::Blocked => "Blocked",
        ScheduleRunStatus::Unknown => "Unknown",
    }
}

fn host_label(local: HostId, host: HostId) -> String {
    if local == host {
        "This Host".into()
    } else {
        host.to_string().chars().take(12).collect()
    }
}

fn utc_clock(ms: u64) -> String {
    let minutes = ms / 60_000;
    format!("{:02}:{:02} UTC", (minutes / 60) % 24, minutes % 60)
}

fn next_label(next: Option<u64>, enabled: bool, now: u64) -> String {
    if !enabled {
        return "Paused".into();
    }
    let Some(next) = next else {
        return "Awaiting trigger".into();
    };
    let minutes = next.saturating_sub(now).div_ceil(60_000);
    if minutes == 0 {
        "Due now".into()
    } else if minutes < 60 {
        format!("In {minutes} min")
    } else {
        format!("In {} h {} min", minutes / 60, minutes % 60)
    }
}
