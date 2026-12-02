use std::fmt;

use octara::{
    model::input::{GestureEvent, GesturePhase},
    prelude::*,
};
use octara_icons as icons;
use octara_kit::{
    headless::{Choice, MenuState, Sortable},
    theme::parts::popup_surface,
};
use octoii_core::catalog::ThreadSummary;

use crate::{
    App,
    design::{
        gpu::breathing_pulse_dot,
        keyed_by,
        menus::style_overlay_panel,
        primitives::PillRow,
        stream::{DiffStat, mono_meta},
        tokens::{PILL_ROW_MARGIN_X, PILL_ROW_PADDING_X},
    },
    sidebar::{
        SidebarState,
        filters::{Project, Projects, project_caption},
        thread_title,
    },
};

use super::{
    Navigation, RowKey, RunStatus, SECONDARY_HEIGHT, Section, SidebarRow, THREAD_ROW_HEIGHT,
    projection::Metadata,
};

const ROW_HOVER: &str = "sidebar-thread";
const AGE_WIDTH: f32 = 36.0;

pub(super) fn thread_row(
    id: &str,
    now: Signal<u64>,
    projected: RowSignal<SidebarRow>,
    navigation: Navigation,
    projects: ReadSignal<Projects>,
    sortable: Sortable<String>,
) -> El {
    let sort_key = id.to_owned();
    let sortable_row = move |r: &mut ReadCx<'_>| {
        r.try_with(projected, |row| {
            matches!(
                row,
                SidebarRow::Thread {
                    section: Section::Pinned,
                    ..
                }
            )
        })
        .unwrap_or_default()
    };
    col()
        .min_w(0.0)
        .child(keyed(sortable_row, move |b, enabled| {
            let row = thread_content(b, &sort_key, now, projected, navigation, projects);
            if *enabled {
                // Keep Enter and Space on the thread button. The enclosing row owns drag.
                sortable
                    .item(b, col().min_w(0.0).child(row), &sort_key)
                    .tab_index(-1)
            } else {
                row
            }
        }))
}

fn thread_content(
    b: &mut BuildCx<'_>,
    id: &str,
    now: Signal<u64>,
    projected: RowSignal<SidebarRow>,
    navigation: Navigation,
    projects: ReadSignal<Projects>,
) -> El {
    let app = navigation.app;
    let summary = b.row_signal(app.data.summaries, id.to_owned());
    let key = RowKey::Thread(id.to_owned());
    let press = id.to_owned();
    let unread_id = id.to_owned();
    let unread = b.memo(move |r| app.is_unread(r, &unread_id));
    let status = b.memo(move |r| {
        r.try_with(projected, |row| match row {
            SidebarRow::Thread { status, .. } => *status,
            _ => RunStatus::Quiet,
        })
        .unwrap_or_default()
    });
    let metadata = b.memo(move |r| {
        r.try_with(projected, |row| match row {
            SidebarRow::Thread { metadata, .. } => metadata.clone(),
            _ => Metadata::default(),
        })
        .unwrap_or_default()
    });
    let is_fork = b.memo(move |r| {
        r.try_with(projected, |row| match row {
            SidebarRow::Thread { is_fork, .. } => *is_fork,
            _ => false,
        })
        .unwrap_or(false)
    });
    let anchor = b.signal(None);
    let preferences = b.system_preferences();
    let accent_color = b.memo(move |r| {
        crate::theme::native_theme(r.get(preferences).color_scheme).get(ColorToken::Accent)
    });
    let trigger = col()
        .position(Position::Relative)
        .role(Role::Button)
        .focusable()
        .group(ROW_HOVER)
        .test_id(key.test_id())
        .mx(PILL_ROW_MARGIN_X)
        .min_w(0.0)
        .shrink(0.0)
        .rounded_lg()
        .border(0.0)
        .select_none()
        .cursor(CursorStyle::PointingHand)
        .focus_visible(|style| style.ring(1.0).ring_color(ColorToken::Focus))
        .bg(Color::TRANSPARENT)
        .when(State::HOVER, |style| {
            style.bg(ColorToken::SurfaceHover.alpha(0.38))
        })
        .when(State::PRESSED, |style| {
            style.bg(ColorToken::SurfacePressed.alpha(0.55))
        })
        .when(State::SELECTED, |style| {
            style.bg(ColorToken::SurfaceSelected.alpha(0.82))
        })
        .label(move |r: &mut ReadCx<'_>| {
            let phase = r.get(status);
            let unread = r.get(unread);
            r.try_with(summary, |thread| {
                let title = thread_title(Some(thread));
                let state = if thread.archived && !phase.working() {
                    "Archived"
                } else {
                    phase.label()
                };
                if unread {
                    format!("{title}, Unread, {state}")
                } else {
                    format!("{title}, {state}")
                }
            })
            .unwrap_or_else(|| thread_title(None))
        })
        .selected({
            let selected = id.to_owned();
            move |r: &mut ReadCx<'_>| selected_thread(r, app, &selected)
        })
        .on_press(move |w| {
            navigation.cancel_preview(w);
            app.select(w, &press);
        })
        .child(
            row()
                .shrink(0.0)
                .min_w(0.0)
                .px(PILL_ROW_PADDING_X)
                .gap(6.0)
                .align(AlignItems::Center)
                .style_with(move |r, style| {
                    if r.with(metadata, Metadata::visible) {
                        style.h(26.0).pt(4.0)
                    } else {
                        style.h(THREAD_ROW_HEIGHT)
                    }
                })
                .child(leading_status_slot(status, unread, is_fork, accent_color))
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
                    .text_size(12.5)
                    .style_with({
                        let selected = id.to_owned();
                        move |r, style| {
                            let is_selected = selected_thread(r, app, &selected);
                            let is_unread = r.get(unread);
                            let weight = if is_unread {
                                600
                            } else if is_selected {
                                500
                            } else {
                                400
                            };
                            let color = if is_selected || is_unread {
                                ColorToken::Text.alpha(1.0)
                            } else {
                                ColorToken::Text.alpha(0.86)
                            };
                            style.text_weight(weight).text_color(color)
                        }
                    })
                    .text_overflow(TextOverflow::Ellipsis),
                )
                .child(age_slot(id, summary, status, now, anchor)),
        )
        .child(metadata_row(metadata, projects));
    let trigger = navigation.row(b, &key, trigger);
    thread_actions(b, navigation, id, summary, status, anchor, trigger)
}

fn leading_status_slot(
    status: ReadSignal<RunStatus>,
    unread: Memo<bool>,
    is_fork: Memo<bool>,
    accent_color: Memo<Color>,
) -> El {
    row()
        .w(14.0)
        .h(14.0)
        .shrink(0.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .a11y_hidden()
        .child(keyed_by(
            "sidebar-thread-status",
            move |r| (r.get(status), r.get(unread), r.get(is_fork)),
            move |b, (status, unread, is_fork)| match status {
                RunStatus::Waiting => el()
                    .size(6.5)
                    .rounded(Radius::Full)
                    .bg(ColorToken::Warning)
                    .test_id("sidebar-thread-needs-you"),
                RunStatus::Running => {
                    let accent = b.read(|r| r.get(accent_color));
                    breathing_pulse_dot(accent, 13.0, None).test_id("sidebar-thread-running")
                }
                RunStatus::Failed => el()
                    .size(6.5)
                    .rounded(Radius::Full)
                    .bg(ColorToken::Danger)
                    .test_id("sidebar-thread-failed"),
                RunStatus::Quiet if *unread => el()
                    .size(5.5)
                    .rounded(Radius::Full)
                    .bg(ColorToken::Accent.alpha(0.72))
                    .test_id("sidebar-thread-unread"),
                RunStatus::Quiet if *is_fork => icon(icons::GIT_FORK.into())
                    .size(11.5)
                    .text_color(ColorToken::TextSubtle)
                    .test_id("sidebar-thread-fork"),
                RunStatus::Quiet => el().size(0.0),
            },
        ))
}

fn age_slot(
    id: &str,
    summary: RowSignal<ThreadSummary>,
    status: ReadSignal<RunStatus>,
    now: Signal<u64>,
    anchor: Signal<Option<MenuAnchor>>,
) -> El {
    row()
        .w(AGE_WIDTH)
        .h(24.0)
        .shrink(0.0)
        .position(Position::Relative)
        .align(AlignItems::Center)
        .justify(JustifyContent::End)
        .child(
            mono_meta(move |r: &mut ReadCx<'_>| {
                let time = r.get(now);
                let attention = r.get(status);
                if attention == RunStatus::Waiting {
                    return "wait".into();
                }
                r.try_with(summary, |thread| {
                    let updated = thread.updated_hlc.physical_ms;
                    if updated == 0 {
                        String::new()
                    } else if attention == RunStatus::Running {
                        working_time(time, updated).to_string()
                    } else {
                        relative_time(time, updated).to_string()
                    }
                })
                .unwrap_or_default()
            })
            .text_size(11.0)
            .text_color(move |r: &mut ReadCx<'_>| {
                if r.get(status) == RunStatus::Waiting {
                    ColorToken::Warning
                } else {
                    ColorToken::TextMuted
                }
            })
            .when(When::GroupHover(ROW_HOVER), |style| {
                style.display(Display::None)
            }),
        )
        .child(
            row()
                .role(Role::Button)
                .label("Thread actions")
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .size(24.0)
                .rounded(RadiusToken::Sm)
                .text_color(ColorToken::TextMuted)
                .when(State::HOVER, |style| style.bg(ColorToken::SurfaceHover))
                .child(icon(icons::DOTS_THREE.into()).size(14.0).a11y_hidden())
                .test_id(format!("sidebar-thread-actions-{id}"))
                .absolute()
                .right(0.0)
                .top(0.0)
                .display(Display::None)
                .when(When::GroupHover(ROW_HOVER), |style| {
                    style.display(Display::Flex)
                })
                .preserve_focus_on_press()
                .on_press(move |w| {
                    w.set_if_changed(anchor, Some(MenuAnchor::Row));
                }),
        )
}

fn metadata_row(metadata: Memo<Metadata>, projects: ReadSignal<Projects>) -> View {
    show(
        move |r| r.with(metadata, Metadata::visible),
        move |_| {
            row()
                .test_id("sidebar-thread-metadata")
                .h(SECONDARY_HEIGHT + 4.0)
                .pb(4.0)
                .shrink(0.0)
                .min_w(0.0)
                .pl(PILL_ROW_PADDING_X + 20.0)
                .pr(PILL_ROW_PADDING_X)
                .gap(7.0)
                .align(AlignItems::Center)
                .overflow_x(Overflow::Hidden)
                .text_color(ColorToken::TextMuted)
                .child(show(
                    move |r| r.with(metadata, |meta| meta.parent_title.is_some()),
                    move |_| {
                        row()
                            .min_w(0.0)
                            .align(AlignItems::Center)
                            .gap(3.0)
                            .test_id("sidebar-thread-parent")
                            .child(
                                icon(icons::ARROW_ELBOW_DOWN_RIGHT.into())
                                    .size(10.5)
                                    .text_color(ColorToken::TextMuted)
                                    .shrink(0.0)
                                    .a11y_hidden(),
                            )
                            .child(
                                mono_meta(move |r: &mut ReadCx<'_>| {
                                    r.with(metadata, |meta| {
                                        meta.parent_title.clone().unwrap_or_default()
                                    })
                                })
                                .text_size(11.0)
                                .min_w(0.0)
                                .max_lines(1)
                                .text_overflow(TextOverflow::Ellipsis),
                            )
                    },
                ))
                .child(show(
                    move |r| r.with(metadata, |meta| meta.workspace.is_some()),
                    move |_| {
                        project_caption(
                            move |r| {
                                let workspace = r
                                    .with(metadata, |meta| meta.workspace.clone())
                                    .unwrap_or_default();
                                r.with(projects, |projects| projects.get(&workspace).cloned())
                                    .unwrap_or_else(|| Project {
                                        name: workspace,
                                        ..Default::default()
                                    })
                            },
                            true,
                        )
                        .test_id("sidebar-thread-project")
                    },
                ))
                .child(show(
                    move |r| r.with(metadata, |meta| meta.personal_badge),
                    |_| {
                        row()
                            .shrink(0.0)
                            .gap(4.0)
                            .align(AlignItems::Center)
                            .test_id("sidebar-thread-personal")
                            .child(
                                icon(icons::USER_CIRCLE.into())
                                    .size(10.5)
                                    .text_color(ColorToken::TextSubtle)
                                    .a11y_hidden(),
                            )
                            .child(mono_meta("Personal").text_color(ColorToken::TextSubtle))
                    },
                ))
                .child(keyed_by(
                    "sidebar-thread-diff",
                    move |r| r.with(metadata, |meta| meta.diff),
                    |_, diff| match diff {
                        Some((added, removed)) => {
                            DiffStat::new(*added, *removed).build().opacity(0.76)
                        }
                        None => el(),
                    },
                ))
                .child(keyed_by(
                    "sidebar-thread-host",
                    move |r| r.with(metadata, |meta| meta.remote_host.clone()),
                    |_, host| match host {
                        Some((name, online)) => {
                            let label = if *online {
                                format!("@{name}")
                            } else {
                                format!("@{name} · off")
                            };
                            mono_meta(label)
                                .text_color(if *online {
                                    ColorToken::TextSubtle
                                } else {
                                    ColorToken::Warning
                                })
                                .shrink(0.0)
                        }
                        None => el(),
                    },
                ))
                .child(keyed_by(
                    "sidebar-thread-harness",
                    move |r| r.with(metadata, |meta| meta.external_harness.clone()),
                    |_, harness| match harness {
                        Some(name) => mono_meta(name.clone())
                            .text_color(ColorToken::TextSubtle)
                            .shrink(0.0),
                        None => el(),
                    },
                ))
        },
    )
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Settlement {
    Archive,
    Restore,
    InProgress,
}

impl Settlement {
    fn read(
        r: &mut ReadCx<'_>,
        summary: RowSignal<ThreadSummary>,
        status: ReadSignal<RunStatus>,
    ) -> Self {
        let settled = !r.get(status).working();
        r.try_with(summary, |thread| {
            if thread.archived {
                Self::Restore
            } else if settled {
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
    navigation: Navigation,
    id: &str,
    summary: RowSignal<ThreadSummary>,
    status: ReadSignal<RunStatus>,
    anchor: Signal<Option<MenuAnchor>>,
    trigger: El,
) -> El {
    let trigger_id = format!("sidebar-thread-{id}");
    let panel_id = format!("sidebar-thread-menu-{id}");
    let menu_id = id.to_owned();
    let settlement = b.memo(move |r| Settlement::read(r, summary, status));
    let is_open = move |r: &mut ReadCx<'_>| r.with(anchor, Option::is_some);
    trigger
        .id(trigger_id.clone())
        .expanded(is_open)
        .controls(panel_id.clone())
        .on_context_menu(move |w, event| {
            w.set_if_changed(
                anchor,
                Some(event.position.map_or(MenuAnchor::Row, MenuAnchor::Pointer)),
            );
            true
        })
        .on_gesture(move |w, event| {
            let GestureEvent::LongPress {
                phase: GesturePhase::Started,
                ..
            } = event
            else {
                return false;
            };
            w.set_if_changed(anchor, Some(MenuAnchor::Row));
            true
        })
        .overlay_target(
            Placement::BELOW.align(Align::End).fit(true),
            move |r: &mut ReadCx<'_>| match r.get(anchor) {
                Some(MenuAnchor::Pointer(point)) => Some(AnchorTarget::Point(point)),
                _ => None,
            },
            is_open,
            move |b| {
                thread_action_menu(
                    b,
                    navigation.app,
                    navigation.state,
                    &menu_id,
                    settlement,
                    anchor,
                    (&trigger_id, &panel_id),
                )
            },
        )
}

fn thread_action_menu(
    b: &mut BuildCx<'_>,
    app: App,
    state: SidebarState,
    id: &str,
    settlement: ReadSignal<Settlement>,
    anchor: Signal<Option<MenuAnchor>>,
    ids: (&str, &str),
) -> El {
    const ITEM: &str = "settlement";
    const PIN: &str = "pin";
    const DELETE: &str = "delete";
    let (trigger_id, panel_id) = ids;
    let pin_key = id.to_owned();
    let pin_label = move |r: &mut ReadCx<'_>| {
        if r.with(state.pins, |pins| pins.contains(&pin_key)) {
            "Unpin thread"
        } else {
            "Pin thread"
        }
    };
    let label = pin_label.clone();
    let choices = b.derive_list(move |r| {
        let action = r.get(settlement);
        vec![
            (
                PIN,
                Choice::new(label(r)).disabled(action == Settlement::Restore),
            ),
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
    let pin_id = id.to_owned();
    let action_id = id.to_owned();
    let delete = id.to_owned();
    let id = id.to_owned();
    menu.items(
        style_overlay_panel(popup_surface(col()).test_id(panel_id.to_owned()))
            .min_w(144.0)
            .child(
                menu.item(
                    PillRow::new(text(pin_label).text_sm())
                        .inset_plumb(false)
                        .test_id(format!("sidebar-pin-{pin_id}"))
                        .on_press(move |w| state.toggle_pin(w, &pin_id))
                        .build(),
                    &PIN,
                ),
            )
            .child(
                menu.item(
                    PillRow::new(
                        text(move |r: &mut ReadCx<'_>| r.get(settlement).label()).text_sm(),
                    )
                    .inset_plumb(false)
                    .on_press(move |w| w.get(settlement).apply(w, app, &action_id))
                    .build()
                    .test_id(move |r: &mut ReadCx<'_>| r.get(settlement).action_id(&id)),
                    &ITEM,
                ),
            )
            .child(
                menu.item(
                    PillRow::new(
                        text("Delete thread")
                            .text_sm()
                            .text_color(ColorToken::Danger),
                    )
                    .inset_plumb(false)
                    .test_id(format!("sidebar-delete-{delete}"))
                    .on_press(move |w| app.remove_later(w, &delete))
                    .build(),
                    &DELETE,
                ),
            ),
    )
    .id(panel_id.to_owned())
    .labelled_by(trigger_id.to_owned())
}

fn selected_thread(r: &mut ReadCx<'_>, app: App, id: &str) -> bool {
    r.get(app.layout.section).has_thread()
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
