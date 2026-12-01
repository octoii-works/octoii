//! Thread conversation page: header, virtualized transcript, floating details card, and dock.

use crate::cards;
use octoii_ui_views::panel::PanelState;
mod inbox;
mod message;
mod viewport;
mod work;

pub(crate) use viewport::ViewportMemory;

use std::sync::Arc;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    PopoverState, PopupOptions, button, headless::DisclosureState, icon_button, popover,
};
use octoii_client::workspace::{DiffScope, WorkspaceDiff};
use octoii_core::agent::AgentPhase;

use crate::{
    App, WorkspaceDestination, WorkspaceRoute,
    bridge::{Attention, SharedThread},
    composer,
    design::{
        controls::status_pill,
        disclosure::disclosure_branch,
        keyed_by,
        navigation::history_controls,
        tokens::{HEADER_HEIGHT, READING_MAX_WIDTH, SPACE_2, SPACE_3, SPACE_6},
        workbench::{ActionGlyph, StatusGlyph},
    },
    details, panel, views,
};

pub(crate) fn conversation(b: &mut BuildCx<'_>, app: App, width: ReadSignal<f32>) -> El {
    let panel = PanelState::from_context(b);
    let memory = b.context::<ViewportMemory>().expect("transcript cache");
    let wide = b.memo(move |r| r.get(width) >= 832.0);
    let selected = b.memo(move |r| r.with(app.layout.current, Option::is_some));
    let projection = b.memo(move |r| {
        SharedThread(
            r.get(app.layout.current)
                .and_then(|id| app.data.thread(r, &id)),
        )
    });
    let desktop_inspector = b.memo(move |r| !r.get(app.layout.compact) && app.has_workbench(r));
    let can_float =
        b.memo(move |r| r.get(desktop_inspector) && r.get(wide) && !r.get(app.layout.panel_open));
    let compact_details = b.signal(false);
    b.watch(
        move |r| {
            (
                r.get(app.layout.current),
                r.get(can_float),
                r.get(app.layout.panel_open),
            )
        },
        move |w, (thread, room, panel_open), previous| {
            if *room || *panel_open || previous.is_some_and(|(id, _, _)| id != thread) {
                w.set_if_changed(compact_details, false);
            }
        },
    );
    col()
        .test_id("conversation")
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .basis(0.0)
        .h(rel(1.0))
        .child(header(
            app,
            wide,
            projection,
            can_float,
            compact_details,
            selected,
            panel,
        ))
        .child(show(
            move |r| !r.get(selected),
            move |b| composer::new_thread(b, app),
        ))
        .child(show(
            move |r| r.get(selected),
            move |b| thread_body(b, app, projection, desktop_inspector, can_float, memory),
        ))
}

fn thread_body(
    b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
    desktop_inspector: ReadSignal<bool>,
    can_float: ReadSignal<bool>,
    memory: ViewportMemory,
) -> El {
    crate::approval::provide_fold(b);
    row()
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .child(
            col()
                .grow(1.0)
                .basis(0.0)
                .min_h(0.0)
                .min_w(0.0)
                .child(keyed(
                    move |r| r.get(app.layout.current).unwrap_or_default(),
                    move |b, id| active_transcript(b, app, id, memory),
                ))
                .child(composer::dock(b, app, projection)),
        )
        .child(show(
            move |r| r.get(desktop_inspector),
            move |b| {
                details::float(b, app, projection, app.layout.details_float).style_with(
                    move |r, style| {
                        if r.get(can_float) && r.get(app.layout.details_float) {
                            style
                        } else {
                            style.display(Display::None)
                        }
                    },
                )
            },
        ))
}

fn header_bar(app: App, wide: ReadSignal<bool>) -> El {
    row()
        .test_id("thread-header")
        .window_drag_region(true)
        .min_w(0.0)
        .shrink(0.0)
        .style_with(move |r, style| {
            let chrome = r.get(app.layout.chrome_padding);
            let padding = if r.get(wide) { SPACE_6 } else { SPACE_3 };
            let left = if r.get(app.layout.compact) || !r.get(app.layout.sidebar_open) {
                chrome.left
            } else {
                0.0
            };
            let right = if r.get(app.layout.panel_open) {
                0.0
            } else {
                chrome.right
            };
            style
                .min_h(HEADER_HEIGHT.max(chrome.bottom))
                .pl(padding + left)
                .pr(padding + right)
        })
        .gap(SPACE_2)
        .align(AlignItems::Center)
        .child(show(
            move |r| r.get(app.layout.compact) || !r.get(app.layout.sidebar_open),
            move |_| {
                row().items_center().gap_1().child((
                    icon_button(icons::PANEL_LEFT)
                        .label("Show sidebar")
                        .test_id("show-sidebar")
                        .on_press(move |w| w.set(app.layout.sidebar_open, true)),
                    icon_button(icons::PLUS)
                        .label("New thread")
                        .on_press(|w| w.request_command("octoii.new")),
                ))
            },
        ))
        .child(show(
            move |r| app.layout.workspace.can_go_back(r) || app.layout.workspace.can_go_forward(r),
            move |_| {
                history_controls("navigation", app.layout.workspace, move |w, step| {
                    app.travel(w, step);
                })
            },
        ))
}

fn header_title(app: App, projection: ReadSignal<SharedThread>) -> El {
    text(move |r: &mut ReadCx<'_>| {
        let Some(id) = r.get(app.layout.current) else {
            return "New thread".to_owned();
        };
        r.with_row(app.data.summaries, &id, |row| row.map(|t| t.title.clone()))
            .or_else(|| {
                r.with(projection, |projection| {
                    Some(projection.0.as_ref()?.meta.as_ref()?.title.clone())
                })
            })
            .unwrap_or_else(|| "Thread".to_owned())
    })
    .test_id("thread-title")
    .id("workbench-route-focus")
    .focusable()
    .tab_index(-1)
    .role(Role::Heading)
    .level(1)
    .min_w(0.0)
    .max_lines(1)
    .text_overflow(TextOverflow::Ellipsis)
    .text_size(13.5)
    .text_weight(500)
}

fn header(
    app: App,
    wide: ReadSignal<bool>,
    projection: ReadSignal<SharedThread>,
    can_float: ReadSignal<bool>,
    compact_details: Signal<bool>,
    selected: ReadSignal<bool>,
    panel: PanelState,
) -> El {
    header_bar(app, wide)
        .child(
            row()
                .min_w(0.0)
                .grow(1.0)
                .basis(0.0)
                .gap(SPACE_2)
                .align(AlignItems::Center)
                .child(keyed_by(
                    "header-workspace",
                    move |r| {
                        let id = r.get(app.layout.current)?;
                        let workspace = app.data.workspace(r, &id)?;
                        let host = workspace
                            .checkout(app.local_device(r))
                            .is_none()
                            .then(|| details::host_name(r, app, &workspace));
                        Some((workspace.name, host))
                    },
                    move |_, workspace| {
                        workspace.as_ref().map_or_else(el, |(name, host)| {
                            let crumb = project_crumb(wide, name);
                            if let Some(host) = host {
                                crumb
                                    .child(icon(icons::MONITOR.into()).size(12.0).a11y_hidden())
                                    .child(
                                        text(host)
                                            .max_lines(1)
                                            .text_overflow(TextOverflow::Ellipsis)
                                            .max_w(90.0)
                                            .test_id("thread-remote-host")
                                            .tooltip(host.clone()),
                                    )
                            } else {
                                crumb
                            }
                        })
                    },
                ))
                .child(header_title(app, projection))
                .child(show(
                    move |r| r.get(selected),
                    move |_| thread_attention(app),
                ))
                .child(show(
                    move |r| {
                        r.get(app.activity.resolved_approval).is_some_and(|id| {
                            r.with(app.layout.current, |current| {
                                current.as_deref() == Some(&id)
                            }) && app
                                .data
                                .pending_approvals(r)
                                .iter()
                                .any(|waiting| waiting != &id)
                                && r.with(projection, |p| {
                                    p.0.as_ref().is_some_and(|t| t.pending_approval.is_none())
                                })
                        })
                    },
                    move |_| {
                        button("Next waiting")
                            .sm()
                            .ghost()
                            .test_id("thread-next-approval")
                            .text_color(ColorToken::Warning)
                            .on_press(move |w| app.next_approval(w))
                    },
                )),
        )
        .child(show(
            move |r| r.get(selected),
            move |_| header_controls(app, projection, can_float, compact_details, panel),
        ))
}

fn header_controls(
    app: App,
    projection: ReadSignal<SharedThread>,
    can_float: ReadSignal<bool>,
    compact_details: Signal<bool>,
    panel: PanelState,
) -> El {
    row()
        .role(Role::Group)
        .label("View controls")
        .shrink(0.0)
        .gap(4.0)
        .align(AlignItems::Center)
        .child(show(
            move |r| {
                app.has_workbench(r)
                    && !r.get(app.layout.compact)
                    && r.get(app.layout.current)
                        .is_some_and(|id| details::local_workspace_path(r, app, &id).is_some())
            },
            move |b| open_menu(b, app),
        ))
        .child(show(
            move |r| app.has_workbench(r),
            move |_| changes_button(app, panel),
        ))
        .child(keyed_by(
            "thread-details-control",
            move |r| (r.get(app.layout.compact), r.get(can_float)),
            move |b, (compact, room)| {
                let trigger = icon_button(icons::SQUARE_MENU)
                    .label("Thread details")
                    .build();
                if *compact {
                    trigger.test_id("thread-details").on_press(move |w| {
                        app.navigate(w, WorkspaceRoute::ThreadDetails);
                        w.request_command_after_commit("workbench.focus-route");
                    })
                } else if *room {
                    trigger
                        .test_id("thread-details")
                        .expanded_state(move |r: &mut ReadCx<'_>| {
                            Some(r.get(app.layout.details_float))
                        })
                        .style_with(move |r, style| {
                            if r.get(app.layout.details_float) {
                                style.bg(ColorToken::SurfaceSelected)
                            } else {
                                style.bg(Color::TRANSPARENT)
                            }
                        })
                        .on_press(move |w| {
                            w.update(app.layout.details_float, |open| *open = !*open)
                        })
                } else {
                    popover(PopoverState::controlled(compact_details.into()))
                        .test_id("thread-details")
                        .placement(Placement::BELOW.fit(true))
                        .trigger(trigger)
                        .style_panel(|style| {
                            style.material(MaterialToken::Elevated).rounded_concentric()
                        })
                        .content(move |b| details::content(b, app, projection, compact_details))
                        .build(b)
                }
            },
        ))
        .child(
            icon_button(icons::PANEL_RIGHT)
                .label("Toggle right panel")
                .build()
                .test_id("thread-panel-toggle")
                .expanded_state(move |r: &mut ReadCx<'_>| Some(r.get(app.layout.panel_open)))
                .on_press(move |w| {
                    let open = !w.get(app.layout.panel_open);
                    w.set(app.layout.panel_open, open);
                    if !open {
                        w.set(app.layout.panel_filled, false);
                    }
                }),
        )
}

fn project_crumb(wide: ReadSignal<bool>, name: &str) -> El {
    let name = name.to_owned();
    row()
        .test_id("thread-workspace")
        .role(Role::Group)
        .label(name.clone())
        .min_w(0.0)
        .gap(SPACE_2)
        .align(AlignItems::Center)
        .child(show(
            move |r| r.get(wide),
            move |_| {
                row()
                    .min_w(0.0)
                    .gap(SPACE_2)
                    .align(AlignItems::Center)
                    .text_size(13.0)
                    .text_color(ColorToken::TextMuted)
                    .child(
                        text(&name)
                            .max_w(160.0)
                            .min_w(0.0)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .child(text("/").a11y_hidden())
            },
        ))
}

fn thread_attention(app: App) -> El {
    let attention = move |r: &mut ReadCx<'_>| {
        r.get(app.layout.current)
            .map_or(Attention::Settled, |id| app.data.attention(r, &id))
    };
    row()
        .shrink(0.0)
        .test_id("thread-attention")
        .role(Role::Status)
        .live(Live::Polite)
        .label(move |r: &mut ReadCx<'_>| attention(r).label())
        .child(keyed_by(
            "thread-attention",
            attention,
            move |_, state| match state {
                Attention::Running => {
                    status_pill(ColorToken::Accent, StatusGlyph::Running.icon(), "Running")
                }
                Attention::NeedsYou => status_pill(
                    ColorToken::Warning,
                    StatusGlyph::NeedsYou.icon(),
                    "Needs You",
                )
                .test_id("thread-waiting"),
                Attention::Settled => status_pill(
                    ColorToken::TextMuted,
                    StatusGlyph::Settled.icon(),
                    "Settled",
                ),
            },
        ))
}

fn changes_button(app: App, panel: PanelState) -> El {
    button(move |r: &mut ReadCx<'_>| {
        if r.get(app.layout.compact) {
            return String::new();
        }
        let id = r.get(app.layout.current);
        r.with(app.workspace_info, |workspaces| {
            id.as_ref()
                .and_then(|id| workspaces.get(id))
                .filter(|diff| !diff.files.is_empty())
                .map_or_else(
                    || "Changes".to_owned(),
                    |diff| {
                        let (_, added, removed) = details::change_counts(diff);
                        format!("+{added} −{removed}")
                    },
                )
        })
    })
    .sm()
    .ghost()
    .leading(show(
        move |r| r.get(app.layout.compact),
        |_| icon(icons::FILE_DIFF.into()).size(14.0).a11y_hidden(),
    ))
    .test_id("thread-changes")
    .label("Changes")
    .on_press(move |w| toggle_changes(w, app, panel))
    .build()
}

fn toggle_changes(w: &mut WriteCx<'_>, app: App, panel: PanelState) {
    let active = w.read(|r| {
        let Some(thread) = r.get(app.layout.current) else {
            return false;
        };
        let path = panel.change_path(r, &thread);
        panel::active_context(r, &app, panel, &thread)
            .is_some_and(|context| context.view_id == crate::views::diff_id(path.as_deref()))
    });
    if active {
        w.set(app.layout.panel_open, false);
        w.set(app.layout.panel_filled, false);
    } else if let Some(thread) = w.get(app.layout.current) {
        panel.set_change_scope(w, &thread, DiffScope::Uncommitted);
        panel::open_changes(w, &app, panel, None);
    }
}

fn open_menu(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    b.watch(
        move |r| r.get(app.layout.current),
        move |w, _, _| {
            w.set_if_changed(open, false);
        },
    );
    popover(PopoverState::controlled(open.into()))
        .test_id("thread-open-workspace")
        .popup(PopupOptions::default().placement(Placement::BELOW.fit(true)))
        .style_panel(|style| style.material(MaterialToken::Elevated).rounded_concentric())
        .trigger(
            button("Open")
                .sm()
                .ghost()
                .trailing(icon(icons::CHEVRON_DOWN.into()).size(12.0).a11y_hidden())
                .build(),
        )
        .content(move |_| {
            col().children(
                [
                    ("Finder", "finder", WorkspaceDestination::Folder),
                    ("VS Code", "editor", WorkspaceDestination::Editor),
                    ("Terminal", "terminal", WorkspaceDestination::Terminal),
                ]
                .into_iter()
                .map(|(label, key, destination)| {
                    button(label)
                        .sm()
                        .ghost()
                        .test_id(format!("thread-open-{key}"))
                        .on_press(move |w| {
                            let path = w.read(|r| {
                                let id = r.get(app.layout.current)?;
                                details::local_workspace_path(r, app, &id)
                            });
                            if let Some(path) = path {
                                let platform = w.read(|r| app.platform(r));
                                if let Err(error) = platform.open_workspace(&path, destination) {
                                    app.report(w, error);
                                }
                            }
                            w.set(open, false);
                        })
                }),
            )
        })
        .build(b)
}

pub(crate) const TRANSCRIPT: &str = "thread-transcript";

fn active_transcript(b: &mut BuildCx<'_>, app: App, id: &str, memory: ViewportMemory) -> El {
    let thread = b.row_signal(app.data.threads, id.to_owned());
    let projection = b.memo(move |r| SharedThread(r.try_with(thread, Arc::clone)));
    let bookmark = b.read(|r| memory.bookmark(r, id, projection));
    let restoring = b.signal(bookmark);
    let loaded = b.memo(move |r| r.with(projection, |thread| thread.0.is_some()));
    let missing_page = b.memo(move |r| {
        let saved = r.get(restoring)?;
        r.with(projection, |state| {
            let thread = state.0.as_ref()?;
            (thread.events.first_key_value()?.0 > &saved)
                .then_some(thread.history_before)
                .flatten()
        })
    });
    let loading_thread = id.to_owned();
    b.watch(
        move |r| (r.get(missing_page), r.get(loaded)),
        move |w, &(before, ready), _| {
            if let Some(before) = before {
                let runtime = app.runtime(w);
                let id = loading_thread.clone();
                app.run(
                    w,
                    "Restore transcript anchor",
                    async move { runtime.load_older_history(&id, before).await },
                    |_, ()| {},
                );
            } else if ready {
                w.set_if_changed(restoring, None);
            }
        },
    );

    octoii_ui_views::provide_prose(b, app, id);
    let transcript_thread = id.to_owned();
    col()
        .grow(1.0)
        .basis(0.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(show(
            move |r| r.get(loaded) && r.get(missing_page).is_none(),
            move |b| viewport::build(b, app, &transcript_thread, projection, memory),
        ))
        .child(transcript_width(
            col().min_h(0.0).child(cards::inline_peek(b, app, id)),
        ))
}

fn bottom_pill(app: App, streaming: Memo<bool>, jump: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    row()
        .position(Position::Absolute)
        .bottom(11.0)
        .w(rel(1.0))
        .justify(JustifyContent::Center)
        .pointer_events_none()
        .child(
            button("Jump to latest")
                .sm()
                .secondary()
                .leading(
                    icon(ActionGlyph::Jump.icon().into())
                        .size(13.0)
                        .a11y_hidden(),
                )
                .trailing(show(move |r| r.get(streaming), move |b| pulse_dot(b, app)))
                .text_size(11.5)
                .build()
                .test_id("thread-back-to-bottom")
                .pointer_events(true)
                .preserve_focus_on_press()
                .rounded(Radius::Full)
                .on_press(jump),
        )
}

fn pulse_dot(b: &mut BuildCx<'_>, app: App) -> El {
    let pulse = b.signal(false);
    let mut animation = None;
    b.watch(
        move |r| r.get(app.appearance.reduce_motion),
        move |w, reduced, _| {
            if let Some(task) = animation.take() {
                w.cancel_task(task);
            }
            w.set(pulse, false);
            if !reduced {
                animation = Some(w.spawn("New response pulse", move |task| async move {
                    loop {
                        task.sleep(std::time::Duration::from_millis(520)).await;
                        if task
                            .write(|w| w.update(pulse, |phase| *phase = !*phase))
                            .is_none()
                        {
                            break;
                        }
                    }
                }));
            }
        },
    );
    el().size(5.0)
        .rounded(Radius::Full)
        .a11y_hidden()
        .motion_color()
        .bg(move |r: &mut ReadCx<'_>| {
            ColorToken::Accent.alpha(if r.get(pulse) { 0.44 } else { 0.9 })
        })
}

fn turn_changes(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let panel = PanelState::from_context(b);
    let changes = b.signal(None::<Arc<WorkspaceDiff>>);
    let scope = b.scope();
    let id = thread.to_owned();
    let settled = b.memo(move |r| {
        r.with(projection, |projection| {
            let thread = projection.0.as_ref()?;
            thread.meta.as_ref()?.workspace_id.as_ref()?;
            if !matches!(thread.phase, AgentPhase::Idle | AgentPhase::Dormant) {
                return None;
            }
            thread.events.keys().next_back().copied()
        })
    });
    b.watch(
        move |r| r.get(settled),
        move |w, next, _| {
            w.set_if_changed(changes, None);
            let Some(seq) = *next else { return };
            let id = id.clone();
            let runtime = app.runtime(w);
            w.spawn_in(scope, "Last turn changes", move |task| async move {
                let Ok(diff) = runtime.workspace_diff(&id, DiffScope::LastTurn).await else {
                    return;
                };
                if diff.files.is_empty() {
                    return;
                }
                task.write(move |w| {
                    if w.get(settled) == Some(seq) {
                        w.set(changes, Some(Arc::new(diff)));
                    }
                });
            });
        },
    );
    let thread = thread.to_owned();
    col().min_w(0.0).child(keyed_by(
        "last-turn-changes",
        move |r| r.get(changes),
        move |b, diff| {
            let Some(diff) = diff else {
                return el();
            };
            let (files, added, removed) = details::change_counts(diff);
            let title = details::changed_files(files);
            let expanded = b.signal(false);
            let disclosure = DisclosureState::new(b, expanded);
            let trigger = disclosure.button(
                button(title.clone())
                    .sm()
                    .ghost()
                    .leading(icon(icons::FILE_DIFF.into()).size(13.0).a11y_hidden())
                    .trailing((
                        details::diff_counts(added, removed),
                        cards::disclosure_chevron(disclosure),
                    ))
                    .text_size(12.5)
                    .text_color(ColorToken::TextMuted)
                    .build()
                    .test_id("turn-change-summary")
                    .pl(0.0)
                    .pr(SPACE_2)
                    .label(format!(
                        "Review {title} from the last turn, +{added} −{removed}"
                    ))
                    .align_self(AlignItems::Start),
            );
            let diff = diff.clone();
            let inline_thread = thread.clone();
            col()
                .min_w(0.0)
                .child(trigger)
                .child(disclosure.panel(move |b| {
                    let panel_thread = inline_thread.clone();
                    let open = cards::panel_action(
                        "Review in panel",
                        "turn-change-open-panel",
                        move |w| {
                            panel.set_change_scope(w, &panel_thread, DiffScope::LastTurn);
                            panel::open_tab(w, app, panel, &panel_thread, panel::TabKey::Changes);
                        },
                    )
                    .align_self(AlignItems::Start);
                    let preview = views::inline_changes(b, app, &inline_thread, diff.clone());
                    disclosure_branch(col().min_w(0.0).child(open).child(preview))
                        .w(Length::Auto)
                        .test_id("turn-change-content")
                }))
        },
    ))
}

fn transcript_width(body: El) -> El {
    body.w(rel(1.0))
        .max_w(READING_MAX_WIDTH + 2.0 * SPACE_6)
        .align_self(AlignItems::Center)
        .px(SPACE_6)
}
