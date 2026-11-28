use std::fmt;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, Size as KitSize,
    headless::{Choice, MenuState},
    parts::{button_part, popup_surface},
};
use octoii_core::{
    agent::AgentPhase,
    catalog::{ThreadStatus, ThreadSummary},
};

use crate::{
    App, Section,
    design::{
        controls::{nav_row, quiet_text},
        tokens::{CONTROL_SM, SPACE_1, SPACE_2, THREAD_ROW_HEIGHT},
    },
    details::change_counts,
    sidebar::{ProjectFilter, ProjectNames, dot, metadata_icon, project_badge, thread_title},
    theme::{DIFF_ADDED, DIFF_REMOVED},
};

const ROW_INSET: f32 = SPACE_2 + 2.0;
const TOUCH_ACTION_SIZE: f32 = 44.0;
const ROW_GROUP: &str = "sidebar-thread-row";

pub(super) fn thread_row(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    now: Signal<u64>,
    projects: ReadSignal<ProjectNames>,
    visible: ReadSignal<bool>,
) -> El {
    let summary = b.row_signal(app.data.summaries, id.to_owned());
    let press = id.to_owned();
    let selected = id.to_owned();
    let status_id = id.to_owned();
    let unread_id = id.to_owned();
    let visual_id = id.to_owned();
    let status = b.memo(move |r| {
        if r.try_with(summary, |thread| thread.archived)
            .unwrap_or_default()
        {
            return ThreadStatus::Idle;
        }
        let live = r.with_row(app.data.threads, &status_id, |thread| {
            thread.map(|thread| {
                if thread.pending_approval.is_some() {
                    return ThreadStatus::WaitingApproval;
                }
                match thread.phase {
                    AgentPhase::Idle => ThreadStatus::Idle,
                    AgentPhase::RunningLlm | AgentPhase::RunningTools => ThreadStatus::Running,
                    AgentPhase::WaitingApproval => ThreadStatus::WaitingApproval,
                    AgentPhase::Dormant => ThreadStatus::Dormant,
                }
            })
        });
        live.unwrap_or_else(|| {
            r.try_with(summary, |thread| thread.status)
                .unwrap_or(ThreadStatus::Idle)
        })
    });
    let trigger = button_part(col(), KitSize::Sm, ButtonVariant::Ghost)
        .test_id(format!("sidebar-thread-{id}"))
        .style_with(move |r, style| {
            let curve = if r.get(app.appearance.reduce_motion) {
                Curve::Instant
            } else {
                Spring::SNAP.into()
            };
            style.style(StyleProp::ColorMotion(curve))
        })
        .label(move |r: &mut ReadCx<'_>| {
            let phase = r.get(status);
            let unread = app.is_unread(r, &unread_id);
            r.try_with(summary, |thread| {
                let title = thread_title(Some(thread));
                let state = if thread.archived {
                    "Archived"
                } else {
                    match phase {
                        ThreadStatus::Idle => "Idle",
                        ThreadStatus::Running => "Working",
                        ThreadStatus::WaitingApproval => "Waiting for approval",
                        ThreadStatus::Dormant => "Dormant",
                    }
                };
                if unread {
                    format!("{title}, Unread, {state}")
                } else {
                    format!("{title}, {state}")
                }
            })
            .unwrap_or_else(|| thread_title(None))
        })
        .selected(move |r: &mut ReadCx<'_>| selected_thread(r, app, &selected))
        .on_press(move |w| app.select(w, &press))
        .w(rel(1.0))
        .h(THREAD_ROW_HEIGHT)
        .min_w(0.0)
        .align(AlignItems::Stretch)
        .justify(JustifyContent::Center)
        .gap(SPACE_1)
        .pl(ROW_INSET)
        .pr(ROW_INSET + CONTROL_SM)
        .py(SPACE_2)
        .when(When::Touch, |style| {
            style.pr(ROW_INSET + TOUCH_ACTION_SIZE).py(SPACE_2)
        })
        .text_size(13.0)
        .text_weight(400)
        .text_color(ColorToken::TextMuted)
        .child(show(
            move |r| r.get(visible),
            move |b| thread_content(b, app, &visual_id, summary, status, now, projects),
        ));
    thread_actions(b, app, id, summary, trigger, visible)
}

fn thread_content(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    summary: RowSignal<ThreadSummary>,
    status: ReadSignal<ThreadStatus>,
    now: Signal<u64>,
    projects: ReadSignal<ProjectNames>,
) -> View {
    let project = b.memo(move |r| {
        let workspace = r
            .try_with(summary, |thread| thread.workspace_id.clone())
            .flatten();
        workspace.map_or_else(
            || "No project".into(),
            |id| ProjectFilter::Workspace(id).label(r, projects),
        )
    });
    let count = b.row_signal(app.data.child_counts, id.to_owned());
    let unread_id = id.to_owned();
    let unread = b.memo(move |r| app.is_unread(r, &unread_id));
    let model_id = id.to_owned();
    let model = b.memo(move |r| {
        r.with_row(app.data.threads, &model_id, |thread| {
            thread
                .and_then(|thread| thread.meta.as_ref())
                .map(|meta| meta.model.as_str())
                .filter(|model| !model.is_empty())
                .map(str::to_owned)
        })
    });

    let primary_row = row()
        .align(AlignItems::Center)
        .min_w(0.0)
        .gap(SPACE_2)
        .child(show(
            move |r| r.get(unread),
            move |_| dot(ColorToken::Accent).test_id("sidebar-thread-unread"),
        ))
        .child(show(
            move |r| {
                r.try_with(summary, |thread| thread.parent_thread_id.is_some())
                    .unwrap_or_default()
            },
            move |_| metadata_icon(icons::CORNER_DOWN_RIGHT),
        ))
        .child(
            text(move |r: &mut ReadCx<'_>| {
                r.try_with(summary, |thread| thread_title(Some(thread)))
                    .unwrap_or_else(|| thread_title(None))
            })
            .test_id(format!("sidebar-thread-title-{id}"))
            .grow(1.0)
            .basis(0.0)
            .min_w(0.0)
            .max_lines(1)
            .text_size(13.0)
            .style_with(move |r, style| style.text_weight(if r.get(unread) { 600 } else { 450 }))
            .text_color(ColorToken::Text)
            .text_overflow(TextOverflow::Ellipsis),
        )
        .child(thread_status(b, summary, status, now));

    let meta_row = row()
        .min_w(0.0)
        .align(AlignItems::Center)
        .gap(SPACE_1 + 2.0)
        .child(project_badge(project))
        .child(show(
            move |r| {
                r.try_with(summary, |thread| thread.pinned)
                    .unwrap_or_default()
            },
            move |_| metadata_icon(icons::PIN),
        ))
        .child(
            quiet_text(move |r: &mut ReadCx<'_>| r.get(project))
                .min_w(0.0)
                .grow(1.0)
                .basis(0.0)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis),
        )
        .child(child_count(count))
        .child(thread_changes(b, app, id, summary, status))
        .child(show(
            move |r| r.with(model, Option::is_some),
            move |_| model_label(model),
        ));

    View::fragment([primary_row, meta_row])
}

fn child_count(count: RowSignal<usize>) -> View {
    show(
        move |r| r.try_get(count).is_some_and(|count| count > 0),
        move |_| {
            row()
                .gap(3.0)
                .align(AlignItems::Center)
                .shrink(0.0)
                .child(metadata_icon(icons::BOT))
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        r.try_get(count).unwrap_or_default().to_string()
                    })
                    .text_size(11.0),
                )
        },
    )
}

fn thread_changes(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    summary: RowSignal<ThreadSummary>,
    status: ReadSignal<ThreadStatus>,
) -> View {
    let id = id.to_owned();
    let counts = b.memo(move |r| {
        if !matches!(r.get(status), ThreadStatus::Idle | ThreadStatus::Dormant)
            || !r
                .try_with(summary, |thread| !thread.archived)
                .unwrap_or_default()
        {
            return None;
        }
        r.with(app.workspace_info, |map| {
            let diff = map.get(&id)?;
            (!diff.files.is_empty()).then(|| change_counts(diff))
        })
    });
    show(
        move |r| r.with(counts, Option::is_some),
        move |_| {
            row()
                .gap(3.0)
                .shrink(0.0)
                .text_size(11.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        format!("+{}", r.get(counts).unwrap_or_default().1)
                    })
                    .text_color(DIFF_ADDED),
                )
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        format!("−{}", r.get(counts).unwrap_or_default().2)
                    })
                    .text_color(DIFF_REMOVED),
                )
        },
    )
}

fn thread_status(
    b: &mut BuildCx<'_>,
    summary: RowSignal<ThreadSummary>,
    status: ReadSignal<ThreadStatus>,
    now: Signal<u64>,
) -> El {
    let elapsed = b.memo(move |r| {
        let (archived, updated) = r.try_with(summary, |thread| {
            (thread.archived, thread.updated_hlc.physical_ms)
        })?;
        if updated == 0 {
            return None;
        }
        match (archived, r.get(status)) {
            (false, ThreadStatus::WaitingApproval) => None,
            (false, ThreadStatus::Running) => Some(working_time(r.get(now), updated)),
            _ => Some(relative_time(r.get(now), updated)),
        }
    });
    row()
        .align(AlignItems::Center)
        .shrink(0.0)
        .child(show(
            move |r| r.get(status) == ThreadStatus::WaitingApproval,
            move |_| {
                row()
                    .align(AlignItems::Center)
                    .gap(4.0)
                    .text_color(ColorToken::Warning)
                    .child(
                        icon(icons::SHIELD_QUESTION_MARK.into())
                            .size(12.0)
                            .a11y_hidden(),
                    )
                    .child(text("Waiting for you").text_size(11.0))
            },
        ))
        .child(
            text(move |r: &mut ReadCx<'_>| {
                r.get(elapsed)
                    .map_or_else(String::new, |age| age.to_string())
            })
            .text_size(11.0)
            .text_color(move |r: &mut ReadCx<'_>| {
                if r.get(status) == ThreadStatus::Running {
                    ColorToken::Accent
                } else {
                    ColorToken::TextMuted
                }
            }),
        )
}

fn model_label(model: ReadSignal<Option<String>>) -> El {
    row()
        .align(AlignItems::Center)
        .w(16.0)
        .shrink(0.0)
        .tooltip(move |r: &mut ReadCx<'_>| r.get(model).unwrap_or_default())
        .child(metadata_icon(icons::CPU))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Settlement {
    Archive,
    Restore,
    InProgress,
}

impl Settlement {
    fn read(r: &mut ReadCx<'_>, summary: RowSignal<ThreadSummary>) -> Self {
        r.try_with(summary, |thread| {
            if thread.archived {
                Self::Restore
            } else if matches!(thread.status, ThreadStatus::Idle | ThreadStatus::Dormant) {
                Self::Archive
            } else {
                Self::InProgress
            }
        })
        .unwrap_or(Self::InProgress)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Archive | Self::InProgress => "Archive thread",
            Self::Restore => "Restore thread",
        }
    }

    fn action_id(self, id: &str) -> String {
        match self {
            Self::Archive | Self::InProgress => format!("sidebar-settle-{id}"),
            Self::Restore => format!("sidebar-restore-{id}"),
        }
    }

    fn apply(self, w: &mut WriteCx<'_>, app: App, id: &str) {
        match self {
            Self::Archive => app.archive_thread(w, id),
            Self::Restore => app.set_archived(w, id, false),
            Self::InProgress => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum MenuAnchor {
    Row,
    Pointer(Point),
}

fn thread_actions(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    summary: RowSignal<ThreadSummary>,
    trigger: El,
    visible: ReadSignal<bool>,
) -> El {
    let actions_id = format!("sidebar-thread-actions-{id}");
    let trigger_id = format!("sidebar-thread-{id}");
    let panel_id = format!("sidebar-thread-menu-{id}");
    let menu_id = id.to_owned();
    let selected_id = id.to_owned();
    let anchor = b.signal(None);
    let focused = b.signal(false);
    let is_open = move |r: &mut ReadCx<'_>| r.with(anchor, Option::is_some);
    let trigger = trigger
        .id(trigger_id.clone())
        .expanded(is_open)
        .controls(panel_id.clone())
        .on_focus(move |w| {
            w.set_if_changed(focused, true);
        })
        .on_blur(move |w| {
            w.set_if_changed(focused, false);
        })
        .on_context_menu(move |w, event| {
            w.set_if_changed(
                anchor,
                Some(event.position.map_or(MenuAnchor::Row, MenuAnchor::Pointer)),
            );
            true
        })
        // The portal owns the menu's choices and focus state for the lifetime of the popup.
        .overlay_target(
            Placement::BELOW.align(Align::End).fit(true),
            move |r: &mut ReadCx<'_>| match r.get(anchor) {
                Some(MenuAnchor::Pointer(point)) => Some(AnchorTarget::Point(point)),
                _ => None,
            },
            is_open,
            move |b| thread_action_menu(b, app, &menu_id, summary, anchor, &trigger_id, &panel_id),
        );
    row()
        .group(ROW_GROUP)
        .position(Position::Relative)
        .w(rel(1.0))
        .h(THREAD_ROW_HEIGHT)
        .shrink(0.0)
        .rounded(RadiusToken::Md)
        .style_with(move |r, style| {
            if selected_thread(r, app, &selected_id) {
                style.bg(ColorToken::SurfaceSelected)
            } else {
                style
            }
        })
        .align(AlignItems::Center)
        .min_w(0.0)
        .child(trigger)
        .child(show(
            move |r| r.get(visible),
            move |_| thread_action_slot(actions_id.clone(), focused, anchor),
        ))
}

fn thread_action_slot(id: String, focused: Signal<bool>, anchor: Signal<Option<MenuAnchor>>) -> El {
    let label = "Thread actions";
    // Keep the fixed-size slot out of the title's layout and keep the row's focus ring unclipped.
    el().position(Position::Absolute)
        .right(0.0)
        .top((THREAD_ROW_HEIGHT - CONTROL_SM) / 2.0)
        .size(CONTROL_SM)
        .contain_strict()
        .pointer_events_none()
        .when(When::Touch, |style| {
            style
                .size(TOUCH_ACTION_SIZE)
                .top((THREAD_ROW_HEIGHT - TOUCH_ACTION_SIZE) / 2.0)
        })
        .child(
            el().test_id(id)
                .role(Role::Button)
                .label(label)
                .tooltip(label)
                .preserve_focus_on_press()
                .size(rel(1.0))
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .rounded(RadiusToken::Md)
                .border(1.0)
                .border_color(Color::TRANSPARENT)
                .style(StyleProp::ColorMotion(Spring::SNAP.into()))
                .text_color(ColorToken::TextMuted)
                .style_with(move |r, style| {
                    style.display(if r.get(focused) {
                        Display::Flex
                    } else {
                        Display::None
                    })
                })
                .when(When::GroupHover(ROW_GROUP), |style| {
                    style.display(Display::Flex)
                })
                .when(When::Touch, |style| style.display(Display::Flex))
                .when(State::HOVER, |style| {
                    style
                        .bg(ColorToken::SurfaceHover)
                        .text_color(ColorToken::Text)
                })
                .when(State::PRESSED, |style| style.bg(ColorToken::SurfacePressed))
                .child(icon(icons::ELLIPSIS.into()).a11y_hidden())
                .on_press(move |w| {
                    w.set_if_changed(anchor, Some(MenuAnchor::Row));
                }),
        )
}

fn thread_action_menu(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    summary: RowSignal<ThreadSummary>,
    anchor: Signal<Option<MenuAnchor>>,
    trigger_id: &str,
    panel_id: &str,
) -> El {
    const ITEM: &str = "settlement";
    const DELETE: &str = "delete";
    let settlement = b.memo(move |r| Settlement::read(r, summary));
    let choices = b.derive_list(move |r| {
        let action = r.get(settlement);
        vec![
            (
                ITEM,
                Choice::new(action.label()).disabled(action == Settlement::InProgress),
            ),
            (DELETE, Choice::new("Delete thread")),
        ]
    });
    let open = b.binding(
        move |r| r.with(anchor, Option::is_some),
        move |w, open| {
            if !open {
                w.set_if_changed(anchor, None);
            }
        },
    );
    let menu = MenuState::new(b, open, choices);
    b.provide_close(move |w| menu.set_open(w, false));
    let action_id = id.to_owned();
    let delete = id.to_owned();
    let id = id.to_owned();
    menu.items(
        popup_surface(col())
            .test_id(panel_id.to_owned())
            .min_w(144.0)
            .p(4.0)
            .child(
                menu.item(
                    nav_row(text(move |r: &mut ReadCx<'_>| r.get(settlement).label()))
                        .test_id(move |r: &mut ReadCx<'_>| r.get(settlement).action_id(&id))
                        .on_press(move |w| w.get(settlement).apply(w, app, &action_id)),
                    &ITEM,
                ),
            )
            .child(
                menu.item(
                    nav_row(text("Delete thread"))
                        .test_id(format!("sidebar-delete-{delete}"))
                        .text_color(ColorToken::Danger)
                        .on_press(move |w| app.remove_later(w, &delete)),
                    &DELETE,
                ),
            ),
    )
    .id(panel_id.to_owned())
    .labelled_by(trigger_id.to_owned())
}

fn selected_thread(r: &mut ReadCx<'_>, app: App, id: &str) -> bool {
    r.get(app.layout.section) == Section::Thread
        && r.with(app.layout.current, |current| current.as_deref() == Some(id))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThreadAge {
    Now,
    Seconds(u64),
    Minutes(u64),
    Hours(u64),
    Days(u64),
}

impl fmt::Display for ThreadAge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Now => f.write_str("now"),
            Self::Seconds(seconds) => write!(f, "{seconds}s"),
            Self::Minutes(minutes) => write!(f, "{minutes}m"),
            Self::Hours(hours) => write!(f, "{hours}h"),
            Self::Days(days) => write!(f, "{days}d"),
        }
    }
}

fn relative_time(now: u64, updated: u64) -> ThreadAge {
    let minutes = now.saturating_sub(updated) / 60_000;
    match minutes {
        0 => ThreadAge::Now,
        1..60 => ThreadAge::Minutes(minutes),
        60..1440 => ThreadAge::Hours(minutes / 60),
        _ => ThreadAge::Days(minutes / 1440),
    }
}

fn working_time(now: u64, began: u64) -> ThreadAge {
    let seconds = now.saturating_sub(began) / 1000;
    if seconds < 60 {
        ThreadAge::Seconds(seconds)
    } else {
        relative_time(now, began)
    }
}

#[cfg(test)]
mod tests {
    use octara_inspect::driver::HeadlessDriver;

    use super::*;

    #[test]
    fn touch_action_is_visible_and_hittable_without_hover() {
        const ROW_WIDTH: f32 = 160.0;
        let mut driver = HeadlessDriver::default();
        let options = WindowOptions {
            touch: true,
            ..Default::default()
        };
        let id = driver
            .app_mut()
            .open_window(options, |b| {
                row()
                    .position(Position::Relative)
                    .w(ROW_WIDTH)
                    .h(THREAD_ROW_HEIGHT)
                    .child(thread_action_slot(
                        "actions".into(),
                        b.signal(false),
                        b.signal(None),
                    ))
            })
            .unwrap();
        let window = driver.app().runtime().window(id).unwrap();
        let action = window.tree().test_ids("actions")[0];
        assert!(window.tree().is_shown(action));
        let bounds = window.geometry(action).unwrap().rect;
        assert_eq!((bounds.w, bounds.h), (TOUCH_ACTION_SIZE, TOUCH_ACTION_SIZE));
        let target = window
            .hit_test(point(
                ROW_WIDTH - TOUCH_ACTION_SIZE / 2.0,
                THREAD_ROW_HEIGHT / 2.0,
            ))
            .unwrap();
        assert_eq!(target.action.and_then(|guard| guard.node()), Some(action));
    }
}
