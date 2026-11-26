use std::{
    cmp::Reverse,
    fmt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use octara::model::paint::IconShape;
use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, Size as KitSize, button_part, headless::PopoverState, icon_button,
};
use octoii_core::catalog::{ThreadStatus, ThreadSummary};
use octoii_runtime::reactive::PeerPath;

use crate::{
    App, Section,
    details::change_counts,
    theme::{DIFF_ADDED, DIFF_REMOVED, POPOVER, SELECTED, SIDEBAR},
};

pub(crate) fn sidebar(b: &mut BuildCx<'_>, app: App) -> El {
    let summaries = app.data.summaries.read_only();
    let active = summaries.filter(b, |thread| !thread.archived);
    let active = active.sort_by(b, |thread| {
        let standing = match thread.status {
            ThreadStatus::WaitingApproval => 0,
            ThreadStatus::Running => 1,
            ThreadStatus::Idle => 2,
            ThreadStatus::Dormant => 3,
        };
        (!thread.pinned, standing, Reverse(thread.updated_hlc))
    });
    let groups = active.group_by(b, |thread| ProjectKey(thread.workspace_id.clone()));
    let settled = summaries.filter(b, |thread| thread.archived);
    let settled = settled.sort_by(b, |thread| Reverse(thread.updated_hlc));
    let pending = b.memo(move |r| app.data.approvals(r).len());
    let settled_open = b.signal(false);
    let now = clock(b);

    col()
        .test_id("sidebar")
        .role(Role::Navigation)
        .label("Threads and navigation")
        .h(rel(1.0))
        .min_h(0.0)
        .min_w(0.0)
        .px(10.0)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, SIDEBAR))
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
        .child(brand(app))
        .child(navigation(app, pending))
        .child(
            col()
                .test_id("sidebar-threads")
                .min_h(0.0)
                .grow(1.0)
                .overflow_y(Overflow::Scroll)
                .pt(16.0)
                .gap(6.0)
                .child(show(
                    move |r| r.len(summaries) == 0,
                    move |_| quiet_text(app, "No threads yet").px(8.0).py(7.0),
                ))
                .child(each(groups.read_only(), move |b, key, _| {
                    project_group(b, app, active, key.0.clone(), now)
                }))
                .child(show(
                    move |r| r.len(settled) > 0,
                    move |_| settled_shelf(app, settled, settled_open, now),
                )),
        )
        .child(
            row()
                .test_id("sidebar-footer")
                .align(AlignItems::Center)
                .gap(4.0)
                .pt(7.0)
                .pb(8.0)
                .child(
                    icon_button(icons::SETTINGS, "Settings")
                        .test_id("sidebar-settings")
                        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                        .on_press(move |w| app.navigate(w, Section::Settings)),
                )
                .child(peers(b, app)),
        )
}

#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct ProjectKey(Option<String>);

impl fmt::Display for ProjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(id) => write!(f, "workspace-{id}"),
            None => f.write_str("no-workspace"),
        }
    }
}

fn brand(app: App) -> El {
    row()
        .h(48.0)
        .shrink(0.0)
        .pl(8.0)
        .align(AlignItems::Center)
        .gap(7.0)
        .child(icon(brand_mark()).size(21.0).a11y_hidden())
        .child(
            text("Octoii")
                .test_id("sidebar-brand")
                .text_size(17.0)
                .text_weight(650)
                .grow(1.0),
        )
        .child(
            icon_button(icons::PANEL_LEFT_CLOSE, "Hide sidebar")
                .test_id("sidebar-collapse")
                .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                .on_press(move |w| w.set(app.sidebar_open, false)),
        )
}

fn brand_mark() -> Icon {
    // The original Octoii mark, in its 24 × 22 coordinate system.
    let path = Path::new()
        .move_to(point(0.0, 20.67))
        .cubic_bezier_to(point(2.67, 9.33), point(2.67, 18.67), point(2.67, 14.67))
        .cubic_bezier_to(point(12.0, 0.0), point(2.67, 4.18), point(6.85, 0.0))
        .cubic_bezier_to(point(21.33, 9.33), point(17.15, 0.0), point(21.33, 4.18))
        .cubic_bezier_to(point(24.0, 20.67), point(21.33, 14.67), point(21.33, 18.67))
        .cubic_bezier_to(point(16.67, 18.67), point(21.33, 22.67), point(18.0, 21.33))
        .cubic_bezier_to(point(12.0, 22.0), point(15.33, 21.33), point(13.33, 22.0))
        .cubic_bezier_to(point(7.33, 18.67), point(10.67, 22.0), point(8.67, 21.33))
        .cubic_bezier_to(point(0.0, 20.67), point(6.0, 21.33), point(2.67, 22.67))
        .close()
        .append(&Path::circle(point(9.0, 10.0), 1.67))
        .append(&Path::circle(point(15.0, 10.0), 1.67));
    Icon::new(
        "octoii",
        Rect::new(0.0, 0.0, 24.0, 22.0),
        [IconShape {
            path,
            style: PathStyle::Fill(FillRule::EvenOdd),
        }],
    )
}

fn navigation(app: App, pending: ReadSignal<usize>) -> El {
    col()
        .test_id("sidebar-actions")
        .gap(1.0)
        .child(
            action(app, icons::SQUARE_PEN, "New thread")
                .test_id("sidebar-new-thread")
                .tooltip("New thread  ⌘N")
                .child(show(
                    move |r| !r.get(app.compact),
                    move |_| quiet_text(app, "⌘N").a11y_hidden(),
                ))
                .on_press(|w| w.request_command("octoii.new")),
        )
        .child(show(
            move |r| r.get(pending) > 0,
            move |_| {
                quiet_button(
                    app,
                    row()
                        .gap(8.0)
                        .child(
                            row()
                                .w(15.0)
                                .shrink(0.0)
                                .align(AlignItems::Center)
                                .justify(JustifyContent::Center)
                                .child(dot(app, ColorToken::Warning)),
                        )
                        .child(text("Needs you").grow(1.0))
                        .child(quiet_text(app, move |r: &mut ReadCx<'_>| {
                            r.get(pending).to_string()
                        })),
                )
                .test_id("sidebar-needs-you")
                .label("Needs you")
                .a11y_value(move |r: &mut ReadCx<'_>| r.get(pending).to_string())
                .selected(move |r: &mut ReadCx<'_>| r.get(app.section) == Section::Triage)
                .bg(move |r: &mut ReadCx<'_>| section_fill(r, app, Section::Triage))
                .on_press(move |w| app.navigate(w, Section::Triage))
            },
        ))
        .child(
            action(app, icons::ALARM_CLOCK, "Automations")
                .test_id("sidebar-automations")
                .selected(move |r: &mut ReadCx<'_>| r.get(app.section) == Section::Automations)
                .bg(move |r: &mut ReadCx<'_>| section_fill(r, app, Section::Automations))
                .on_press(move |w| app.navigate(w, Section::Automations)),
        )
        .child(
            action(app, icons::PLUG, "Skills & MCP")
                .test_id("sidebar-integrations")
                .selected(move |r: &mut ReadCx<'_>| r.get(app.section) == Section::Integrations)
                .bg(move |r: &mut ReadCx<'_>| section_fill(r, app, Section::Integrations))
                .on_press(move |w| app.navigate(w, Section::Integrations)),
        )
}

fn section_fill(r: &mut ReadCx<'_>, app: App, section: Section) -> Color {
    if r.get(app.section) == section {
        app.color(r, SELECTED)
    } else {
        Color::TRANSPARENT
    }
}

fn action(app: App, glyph: icons::LucideIcon, label: &'static str) -> El {
    quiet_button(
        app,
        row()
            .gap(8.0)
            .child(
                icon(glyph.into())
                    .size(15.0)
                    .shrink(0.0)
                    .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                    .a11y_hidden(),
            )
            .child(text(label).grow(1.0)),
    )
    .label(label)
}

pub(crate) fn quiet_button(app: App, element: El) -> El {
    button_part(element, KitSize::Sm, ButtonVariant::Ghost)
        .justify(JustifyContent::Start)
        .px(8.0)
        .min_h(29.0)
        .text_size(13.0)
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
}

pub(crate) fn quiet_text(app: App, content: impl IntoText) -> El {
    text(content)
        .text_size(11.0)
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
}

fn project_group(
    b: &mut BuildCx<'_>,
    app: App,
    threads: ReadList<String, ThreadSummary>,
    key: Option<String>,
    now: Signal<u64>,
) -> El {
    let open = b.signal(true);
    let id = match &key {
        Some(key) => format!("sidebar-project-{key}"),
        None => "sidebar-unassigned".into(),
    };
    let membership = key.clone();
    let project = b.memo(move |r| project_context(r, app, key.as_deref()));
    let rows = threads.filter(b, move |thread| thread.workspace_id == membership);
    let rows_id = format!("{id}-rows");
    col()
        .test_id(id.clone())
        .child(
            disclosure(
                app,
                open,
                &format!("{id}-toggle"),
                move |r: &mut ReadCx<'_>| r.get(project).0,
            )
            .controls(rows_id.clone())
            .child(show(
                move |r| r.with(project, |project| project.1.is_some()),
                move |_| {
                    quiet_text(app, move |r: &mut ReadCx<'_>| {
                        r.get(project).1.unwrap_or_default()
                    })
                    .text_overflow(TextOverflow::Ellipsis)
                },
            )),
        )
        .child(thread_rows(app, rows, open, now).id(rows_id))
}

fn project_context(r: &mut ReadCx<'_>, app: App, id: Option<&str>) -> (String, Option<String>) {
    let local = app.local_device(r);
    r.with(app.data.catalog, |catalog| {
        let title = match id {
            Some(id) => catalog
                .workspaces
                .get(id)
                .map(|workspace| workspace.name.clone())
                .unwrap_or_else(|| "Workspace unavailable".into()),
            None => "No project".into(),
        };
        let host = id
            .and_then(|id| catalog.workspaces.get(id))
            .filter(|workspace| workspace.host_device_id != local)
            .map(|workspace| {
                let device = catalog
                    .devices
                    .iter()
                    .find(|(_, device)| device.id == workspace.host_device_id);
                match device {
                    Some((key, profile)) => match catalog.peer_paths.get(key) {
                        Some(path) => format!("{} · {}", profile.name, path_label(path)),
                        None => profile.name.clone(),
                    },
                    None => "Remote".into(),
                }
            });
        (title, host)
    })
}

fn settled_shelf(
    app: App,
    threads: ReadList<String, ThreadSummary>,
    open: Signal<bool>,
    now: Signal<u64>,
) -> El {
    col()
        .test_id("sidebar-settled")
        .child(
            disclosure(app, open, "sidebar-settled-toggle", "Settled")
                .controls("sidebar-settled-rows")
                .child(quiet_text(app, move |r: &mut ReadCx<'_>| {
                    r.len(threads).to_string()
                })),
        )
        .child(thread_rows(app, threads, open, now).id("sidebar-settled-rows"))
}

fn thread_rows(
    app: App,
    threads: ReadList<String, ThreadSummary>,
    open: Signal<bool>,
    now: Signal<u64>,
) -> El {
    col()
        .pl(8.0)
        .gap(1.0)
        .child(each(threads, move |_, id, row| {
            let selected = id.clone();
            let id = id.clone();
            col().child(show(
                move |r| {
                    r.get(open) || r.with(app.current, |active| active.as_ref() == Some(&selected))
                },
                move |b| thread_row(b, app, &id, row.clone(), now),
            ))
        }))
}

fn disclosure(app: App, open: Signal<bool>, id: &str, title: impl IntoText) -> El {
    quiet_button(
        app,
        row()
            .gap(5.0)
            .child(keyed(
                move |r| r.get(open),
                |_, open| {
                    let glyph = if *open {
                        icons::CHEVRON_DOWN
                    } else {
                        icons::CHEVRON_RIGHT
                    };
                    icon(glyph.into()).size(13.0).shrink(0.0).a11y_hidden()
                },
            ))
            .child(
                text(title)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_overflow(TextOverflow::Ellipsis),
            ),
    )
    .test_id(id.to_owned())
    .expanded(open)
    .text_size(12.0)
    .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
    .on_press(move |w| {
        let expanded = w.get(open);
        w.set(open, !expanded);
    })
}

fn thread_row(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    row_signal: RowSignal<String, ThreadSummary>,
    now: Signal<u64>,
) -> El {
    let press_id = id.to_owned();
    let selected_id = id.to_owned();
    let color_id = id.to_owned();
    let title = row_signal.clone();
    let pinned = row_signal.clone();
    let standing = row_signal.clone();
    let age = row_signal.clone();
    let label = row_signal.clone();
    let lineage = row_signal.clone();
    let id_for_changes = id.to_owned();
    let changes = b.memo(move |r| {
        r.with(app.workspace_info, |map| {
            let diff = map.get(&id_for_changes)?;
            (!diff.files.is_empty()).then(|| change_counts(diff))
        })
    });
    let open = quiet_button(
        app,
        row()
            .min_w(0.0)
            .gap(7.0)
            .child(show(
                move |r| {
                    lineage.with(r, |thread| {
                        thread.is_some_and(|thread| thread.parent_thread_id.is_some())
                    })
                },
                move |_| {
                    icon(icons::CORNER_DOWN_RIGHT.into())
                        .size(11.0)
                        .shrink(0.0)
                        .a11y_hidden()
                        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                },
            ))
            .child(el().size(6.0).shrink(0.0).rounded(3.0).a11y_hidden().bg(
                move |r: &mut ReadCx<'_>| {
                    let token = standing.with(r, |summary| summary.map(status_color));
                    token.map_or(Color::TRANSPARENT, |token| app.color(r, token))
                },
            ))
            .child(show(
                move |r| pinned.with(r, |thread| thread.is_some_and(|thread| thread.pinned)),
                move |_| {
                    icon(icons::PIN.into())
                        .size(11.0)
                        .shrink(0.0)
                        .a11y_hidden()
                        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                },
            ))
            .child(
                text(move |r: &mut ReadCx<'_>| title.with(r, thread_title))
                    .grow(1.0)
                    .min_w(0.0)
                    .text_overflow(TextOverflow::Ellipsis),
            )
            .child(show(
                move |r| r.with(changes, Option::is_some),
                move |_| {
                    row()
                        .gap(3.0)
                        .shrink(0.0)
                        .child(
                            text(move |r: &mut ReadCx<'_>| {
                                format!("+{}", r.get(changes).unwrap_or_default().1)
                            })
                            .text_size(11.0)
                            .text_color(move |r: &mut ReadCx<'_>| app.color(r, DIFF_ADDED)),
                        )
                        .child(
                            text(move |r: &mut ReadCx<'_>| {
                                format!("−{}", r.get(changes).unwrap_or_default().2)
                            })
                            .text_size(11.0)
                            .text_color(move |r: &mut ReadCx<'_>| app.color(r, DIFF_REMOVED)),
                        )
                },
            ))
            .child(show(
                move |r| r.with(changes, Option::is_none),
                move |_| {
                    let age = age.clone();
                    quiet_text(app, move |r: &mut ReadCx<'_>| {
                        let now = r.get(now);
                        age.with(r, |thread| {
                            thread.map_or_else(String::new, |thread| {
                                if !thread.archived && thread.status == ThreadStatus::Running {
                                    working_time(now, thread.updated_hlc.physical_ms)
                                } else {
                                    relative_time(now, thread.updated_hlc.physical_ms)
                                }
                            })
                        })
                    })
                },
            )),
    )
    .test_id(format!("sidebar-thread-{id}"))
    .label(move |r: &mut ReadCx<'_>| {
        label.with(r, |thread| {
            let name = thread_title(thread);
            let state = thread.map_or("", |thread| {
                if thread.archived {
                    "Settled"
                } else {
                    match thread.status {
                        ThreadStatus::Idle => "Idle",
                        ThreadStatus::Running => "Working",
                        ThreadStatus::WaitingApproval => "Needs you",
                        ThreadStatus::Dormant => "Dormant",
                    }
                }
            });
            format!("{name}, {state}")
        })
    })
    .selected(move |r: &mut ReadCx<'_>| selected_thread(r, app, &selected_id))
    .bg(move |r: &mut ReadCx<'_>| {
        if selected_thread(r, app, &color_id) {
            app.color(r, SELECTED)
        } else {
            Color::TRANSPARENT
        }
    })
    .on_press(move |w| app.select(w, &press_id))
    .grow(1.0)
    .min_w(0.0);

    let action = id.to_owned();
    row()
        .min_w(0.0)
        .align(AlignItems::Center)
        .child(open)
        .child(keyed(
            move |r| {
                row_signal.with(r, |summary| match summary {
                    Some(thread) if thread.archived => "restore",
                    Some(thread)
                        if matches!(thread.status, ThreadStatus::Idle | ThreadStatus::Dormant) =>
                    {
                        "settle"
                    }
                    _ => "",
                })
            },
            move |_, mode| match *mode {
                "restore" => {
                    let id = action.clone();
                    settlement_button(
                        app,
                        icons::UNDO_2,
                        "Restore thread",
                        format!("sidebar-restore-{}", id),
                    )
                    .on_press(move |w| app.set_archived(w, &id, false))
                }
                "settle" => {
                    let id = action.clone();
                    settlement_button(
                        app,
                        icons::CHECK,
                        "Settle thread",
                        format!("sidebar-settle-{}", id),
                    )
                    .on_press(move |w| app.set_archived(w, &id, true))
                }
                _ => el(),
            },
        ))
}

fn settlement_button(app: App, icon: icons::LucideIcon, title: &str, id: String) -> El {
    icon_button(icon, title)
        .size(22.0)
        .test_id(id)
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
}

fn selected_thread(r: &mut ReadCx<'_>, app: App, id: &str) -> bool {
    r.get(app.section) == Section::Thread
        && r.with(app.current, |current| current.as_deref() == Some(id))
}

pub(crate) fn thread_title(thread: Option<&ThreadSummary>) -> String {
    thread
        .map(|thread| thread.title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or("Untitled thread")
        .to_owned()
}

fn status_color(thread: &ThreadSummary) -> ColorToken {
    match thread.status {
        ThreadStatus::Running => ColorToken::Accent,
        ThreadStatus::WaitingApproval => ColorToken::Warning,
        ThreadStatus::Idle | ThreadStatus::Dormant => ColorToken::TextMuted,
    }
}

fn clock(b: &mut BuildCx<'_>) -> Signal<u64> {
    let base = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default();
    let now = b.signal(base);
    b.spawn("sidebar-clock", move |task| async move {
        let start = task.now();
        let mut ticks = task.interval(Duration::from_secs(10));
        loop {
            let elapsed = ticks.tick().await.saturating_sub(start).as_millis() as u64;
            if task
                .write(|w| w.set(now, base.saturating_add(elapsed)))
                .is_none()
            {
                break;
            }
        }
    });
    now
}

fn relative_time(now: u64, updated: u64) -> String {
    if updated == 0 {
        return String::new();
    }
    let minutes = now.saturating_sub(updated) / 60_000;
    match minutes {
        0 => "now".into(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1440),
    }
}

fn working_time(now: u64, began: u64) -> String {
    if began == 0 {
        return String::new();
    }
    let seconds = now.saturating_sub(began) / 1000;
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        relative_time(now, began)
    }
}

fn dot(app: App, token: ColorToken) -> El {
    el().size(6.0)
        .shrink(0.0)
        .rounded(3.0)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, token))
        .a11y_hidden()
}

fn peers(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    let state = PopoverState::controlled(open.into())
        .focus_trap(FocusTrapFeatures::INITIAL_FOCUS | FocusTrapFeatures::RESTORE_FOCUS);
    let trigger = state.button(
        quiet_button(
            app,
            row()
                .min_w(0.0)
                .gap(6.0)
                .child(el().size(6.0).shrink(0.0).rounded(3.0).a11y_hidden().bg(
                    move |r: &mut ReadCx<'_>| {
                        let token = if r.with(app.data.daemon, Option::is_some) {
                            ColorToken::Success
                        } else {
                            ColorToken::TextMuted
                        };
                        app.color(r, token)
                    },
                ))
                .child(
                    quiet_text(app, move |r: &mut ReadCx<'_>| {
                        let daemon = if r.with(app.data.daemon, Option::is_some) {
                            "Daemon"
                        } else {
                            "Runtime"
                        };
                        let peers = r.with(app.data.catalog, |catalog| catalog.peer_paths.len());
                        let noun = if peers == 1 { "peer" } else { "peers" };
                        format!("{daemon} · {peers} {noun}")
                    })
                    .text_overflow(TextOverflow::Ellipsis),
                ),
        )
        .min_w(0.0)
        .grow(1.0)
        .test_id("sidebar-peers")
        .label("Daemon and peers"),
    );
    state.overlay(
        trigger,
        Placement::ABOVE.align(Align::Start).fit(true),
        move |b| state.panel(peer_panel(b, app)),
    )
}

fn peer_panel(b: &mut BuildCx<'_>, app: App) -> El {
    let peers = b.derive_list(move |r| {
        let local = app.local_device(r);
        r.with(app.data.catalog, |catalog| {
            let mut entries = catalog
                .devices
                .iter()
                .filter(|(_, device)| device.id != local)
                .map(|(key, device)| {
                    (
                        key.clone(),
                        (device.name.clone(), catalog.peer_paths.get(key).copied()),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>();
            for (key, path) in &catalog.peer_paths {
                entries.entry(key.clone()).or_insert_with(|| {
                    (
                        format!("Peer {}", key.chars().take(8).collect::<String>()),
                        Some(*path),
                    )
                });
            }
            entries.into_iter().collect()
        })
    });
    col()
        .test_id("sidebar-peers-popover")
        .w(255.0)
        .max_h(300.0)
        .overflow_y(Overflow::Scroll)
        .gap(8.0)
        .p(12.0)
        .rounded(12.0)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border))
        .bg(move |r: &mut ReadCx<'_>| app.color(r, POPOVER))
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
        .shadow(ShadowToken::Lg)
        .child(
            text("Daemon & peers")
                .role(Role::Heading)
                .text_size(13.0)
                .text_weight(600),
        )
        .child(
            quiet_text(app, move |r: &mut ReadCx<'_>| {
                r.with(app.data.daemon, |daemon| {
                    daemon.as_ref().map_or_else(
                        || "Resident daemon status unavailable".into(),
                        |status| format!("Local socket connected · PID {}", status.pid),
                    )
                })
            })
            .test_id("sidebar-daemon-status"),
        )
        .child(show(
            move |r| r.len(peers) == 0,
            move |_| quiet_text(app, "No other devices enrolled"),
        ))
        .child(each(peers, move |_, key, entry| {
            let name = entry.clone();
            row()
                .test_id(format!("sidebar-peer-{key}"))
                .gap(8.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        name.with(r, |peer| peer.map(|p| p.0.clone()).unwrap_or_default())
                    })
                    .text_size(12.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_overflow(TextOverflow::Ellipsis),
                )
                .child(quiet_text(app, move |r: &mut ReadCx<'_>| {
                    entry.with(r, |peer| {
                        peer.and_then(|peer| peer.1.as_ref())
                            .map_or_else(|| "No active path".into(), path_label)
                    })
                }))
        }))
        .child(show(
            move |r| r.with(app.last_sync, Option::is_some),
            move |_| {
                quiet_text(app, move |r: &mut ReadCx<'_>| {
                    r.get(app.last_sync).unwrap_or_default()
                })
            },
        ))
        .child(
            action(app, icons::REFRESH_CW, "Sync now")
                .test_id("sidebar-sync")
                .on_press(move |w| app.sync(w)),
        )
}

fn path_label(path: &PeerPath) -> String {
    let via = format!("{:?}", path.via);
    let via = if via == "Ice" { "ICE" } else { via.as_str() };
    format!("{via} {} ms", path.rtt_ms)
}
