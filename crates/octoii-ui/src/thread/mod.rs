//! Thread conversation page: header, virtualized transcript, floating details card, and dock.

use crate::cards;
use octoii_ui_core::live;
use octoii_ui_views::panel::PanelState;
mod inbox;
mod message;
mod sessions;
mod work;

pub(crate) use sessions::{ThreadSessions, thread_selected};

use std::{cell::RefCell, rc::Rc, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, PopupOptions, Size, button, headless::DisclosureState, icon_button,
    parts::button_part, popover,
};
use octoii_client::workspace::{DiffScope, WorkspaceDiff};
use octoii_core::agent::AgentPhase;

use crate::{
    App, WorkspaceDestination,
    bridge::{SharedEvents, SharedThread},
    composer,
    design::{
        controls::status_pill,
        disclosure::disclosure_branch,
        keyed_by,
        tokens::{HEADER_HEIGHT, READING_MAX_WIDTH, SPACE_2, SPACE_3, SPACE_4, SPACE_6},
    },
    details, panel, views,
};

pub(crate) fn conversation(b: &mut BuildCx<'_>, app: App, width: ReadSignal<f32>) -> El {
    let panel = PanelState::from_context(b);
    let sessions = ThreadSessions::bind(b, app);
    let wide = b.memo(move |r| r.get(width) >= 832.0);
    let selected = b.memo(move |r| r.with(app.layout.current, Option::is_some));
    let projection = b.memo(move |r| {
        SharedThread(
            r.get(app.layout.current)
                .and_then(|id| app.data.thread(r, &id)),
        )
    });
    let can_float = b.memo(move |r| r.get(wide) && !r.get(app.layout.panel_open));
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
            move |r| r.len(sessions.threads) > 0,
            move |_| {
                thread_body(app, projection, can_float, sessions).style_with(move |r, style| {
                    style.display(if r.get(selected) {
                        Display::Flex
                    } else {
                        Display::None
                    })
                })
            },
        ))
}

fn thread_body(
    app: App,
    projection: ReadSignal<SharedThread>,
    can_float: ReadSignal<bool>,
    sessions: ThreadSessions,
) -> El {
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
                .child(each(sessions.threads, move |b, id, _| {
                    let selected = thread_selected(b, app, id);
                    let thread = b.row_signal(app.data.threads, id.clone());
                    let projection = b.memo(move |r| SharedThread(r.try_with(thread, Arc::clone)));
                    octoii_ui_views::provide_prose(b, app, id);
                    let peek_thread = id.clone();
                    col()
                        .grow(1.0)
                        .basis(0.0)
                        .min_w(0.0)
                        .min_h(0.0)
                        .style_with(move |r, style| {
                            style.display(if r.get(selected) {
                                Display::Flex
                            } else {
                                Display::None
                            })
                        })
                        .child(transcript(b, app, id, projection, selected, sessions))
                        .child(show(
                            move |r| r.get(selected),
                            move |b| {
                                transcript_width(
                                    col().min_h(0.0).child(cards::inline_peek(
                                        b,
                                        app,
                                        &peek_thread,
                                    )),
                                    app,
                                )
                            },
                        ))
                }))
                .child(composer::dock(app, projection, sessions)),
        )
        .child(show(
            move |r| r.get(can_float) && r.get(app.layout.details_float),
            move |b| details::float(b, app, projection, app.layout.details_float),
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
                icon_button(icons::PANEL_LEFT, "Show sidebar")
                    .test_id("show-sidebar")
                    .on_press(move |w| w.set(app.layout.sidebar_open, true))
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
                        let host = (workspace.host_device_id != app.local_device(r))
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
                    move |r| {
                        r.with(projection, |p| {
                            p.0.as_ref().is_some_and(|t| t.pending_approval.is_some())
                        })
                    },
                    move |_| waiting_pill(),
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
                        button("Next waiting", Size::Sm, ButtonVariant::Ghost)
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
                !r.get(app.layout.compact)
                    && r.get(app.layout.current)
                        .is_some_and(|id| details::local_workspace_path(r, app, &id).is_some())
            },
            move |b| open_menu(b, app),
        ))
        .child(
            button_part(
                row()
                    .align(AlignItems::Center)
                    .child(show(
                        move |r| r.get(app.layout.compact),
                        |_| icon(icons::FILE_DIFF.into()).size(14.0).a11y_hidden(),
                    ))
                    .child(show(
                        move |r| !r.get(app.layout.compact),
                        move |_| {
                            text(move |r: &mut ReadCx<'_>| {
                                let id = r.get(app.layout.current);
                                r.with(app.workspace_info, |workspaces| {
                                    id.as_ref()
                                        .and_then(|id| workspaces.get(id))
                                        .filter(|diff| !diff.files.is_empty())
                                        .map_or_else(
                                            || "Changes".to_owned(),
                                            |diff| {
                                                let (_, added, removed) =
                                                    details::change_counts(diff);
                                                format!("+{added} −{removed}")
                                            },
                                        )
                                })
                            })
                        },
                    )),
                Size::Sm,
                ButtonVariant::Ghost,
            )
            .test_id("thread-changes")
            .label("Changes")
            .on_press(move |w| toggle_changes(w, app, panel)),
        )
        .child(keyed(
            move |r| r.get(can_float),
            move |b, room| {
                let trigger = icon_button(icons::SQUARE_MENU, "Thread details");
                if *room {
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
                    popover(
                        b,
                        "thread-details",
                        compact_details.into(),
                        PopupOptions::default().placement(Placement::BELOW.fit(true)),
                        trigger,
                        move |b| details::content(b, app, projection, compact_details),
                    )
                }
            },
        ))
        .child(
            icon_button(icons::PANEL_RIGHT, "Toggle right panel")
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
        .child(crate::sidebar::project_mark(&name))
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

fn waiting_pill() -> El {
    status_pill(
        ColorToken::Warning,
        icons::SHIELD_QUESTION_MARK,
        "Waiting for you",
    )
    .test_id("thread-waiting")
    .role(Role::Status)
    .label("Waiting for you")
    .live(Live::Polite)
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
    popover(
        b,
        "thread-open-workspace",
        open.into(),
        PopupOptions::default().placement(Placement::BELOW.fit(true)),
        button_part(
            row()
                .align(AlignItems::Center)
                .gap(4.0)
                .child(text("Open"))
                .child(icon(icons::CHEVRON_DOWN.into()).size(12.0).a11y_hidden()),
            Size::Sm,
            ButtonVariant::Ghost,
        ),
        move |_| {
            col().children(
                [
                    ("Finder", "finder", WorkspaceDestination::Folder),
                    ("VS Code", "editor", WorkspaceDestination::Editor),
                    ("Terminal", "terminal", WorkspaceDestination::Terminal),
                ]
                .into_iter()
                .map(|(label, key, destination)| {
                    button(label, Size::Sm, ButtonVariant::Ghost)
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
        },
    )
}

pub(crate) const TRANSCRIPT: &str = "thread-transcript";

#[derive(Clone, Copy, PartialEq)]
enum ReadingPosition {
    Tail,
    NearTail,
    History,
}

fn transcript(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    projection: ReadSignal<SharedThread>,
    selected: ReadSignal<bool>,
    sessions: ThreadSessions,
) -> El {
    let list = b.list::<u64, work::TimelineRow>();
    let hidden = b.signal(0usize);
    let anchor = b.signal(None::<u64>);
    let history = Rc::new(RefCell::new(work::HistoryCache::default()));
    let cache = Rc::clone(&history);
    let live = b.context::<live::ThreadLiveHub>().expect("thread live hub");
    let selection = b
        .context::<crate::selection::Selection>()
        .expect("reply selection");
    let scroll = b.signal(Vec2::default());
    let viewport = b.signal(None::<LayoutBox>);
    let tail = b.signal(None::<LayoutBox>);
    let paged = b.signal(false);
    let position = b.memo(move |r| {
        if !r.get(selected) {
            return None;
        }
        let viewport = r.get(viewport)?;
        let tail = r.get(tail)?;
        let distance = tail.rect.bottom() - r.get(scroll).y - viewport.rect.h;
        Some(if distance > 32.0 {
            ReadingPosition::History
        } else if distance + SPACE_4 > 0.0 {
            ReadingPosition::NearTail
        } else {
            ReadingPosition::Tail
        })
    });
    let reading_thread = id.to_owned();
    b.watch(
        move |r| Some(r.get(position)? != ReadingPosition::Tail || r.get(paged)),
        move |w, keep, _| match keep {
            Some(true) => sessions.keep_reading(w, &reading_thread),
            Some(false) => sessions.release_reading(w, &reading_thread),
            None => {}
        },
    );
    selection.clear_on_scroll(b, id, selected, scroll);
    b.watch(
        move |r| {
            r.get(selected).then(|| {
                r.with(projection, |state| {
                    state.0.as_deref().map(SharedEvents::from)
                })
            })
        },
        move |w, state, _| {
            let Some(state) = state else { return };
            let mut history = cache.borrow_mut();
            let events = state.as_ref().map(|state| &state.events);
            let revision = state.as_ref().map_or(0, |state| state.revision);
            history.update(events, revision, |edit| edit.apply(w, list));
            w.set_if_changed(hidden, history.hidden_turns());
        },
    );
    let id = id.to_owned();
    let pending_id = id.clone();
    let inbox_id = id.clone();
    let live_id = id.clone();
    let reply_thread = id.clone();
    let streaming = b.memo(move |r| live.owns(r, &live_id) && r.get(live.has_live));
    let now = details::now(b, app, &id);
    let summary = turn_changes(b, app, &id, projection);
    let inbox = b.memo(move |r| inbox::HostInbox::read(r, app, &inbox_id, projection));
    let port: Arc<str> = format!("{TRANSCRIPT}/{id}").into();
    let inactive_test_id = Arc::clone(&port);
    let reveal_port = Arc::clone(&port);
    let reveal: Arc<str> = format!("transcript.reveal/{id}").into();
    let transcript = col()
        .test_id(move |r: &mut ReadCx<'_>| {
            if r.get(selected) {
                TRANSCRIPT.into()
            } else {
                Arc::clone(&inactive_test_id)
            }
        })
        .id(Arc::clone(&port))
        .label("Transcript")
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .pt(SPACE_2)
        .pb(SPACE_4)
        .overflow_y(Overflow::Scroll)
        .contain_content()
        .follow_tail()
        .maintain_scroll_anchor(true)
        .scroll_dismisses_keyboard(ScrollDismissesKeyboard::Interactively)
        .observe_scroll(scroll)
        .selectable(true)
        .on_command(Arc::clone(&reveal), move |w| {
            if let Some(key) = w.get(anchor) {
                w.set(anchor, None);
                w.reveal_row(&reveal_port, key);
            }
        })
        .child(show(
            move |r| r.get(hidden) > 0,
            move |_| {
                let history = Rc::clone(&history);
                let reveal = Arc::clone(&reveal);
                button_part(
                    row()
                        .gap(SPACE_2)
                        .align(AlignItems::Center)
                        .child(icon(icons::CHEVRON_UP.into()).size(12.0).a11y_hidden())
                        .child(text(bind(move |r| {
                            format!("Load earlier turns · {} earlier", r.get(hidden))
                        }))),
                    Size::Sm,
                    ButtonVariant::Ghost,
                )
                .test_id("thread-load-earlier")
                .text_size(12.0)
                .text_color(ColorToken::TextMuted)
                .align_self(AlignItems::Center)
                .select_none()
                .on_press(move |w| {
                    let mut history = history.borrow_mut();
                    if let Some(key) = history.load_earlier(|edit| edit.apply(w, list)) {
                        w.set_if_changed(paged, true);
                        w.set(hidden, history.hidden_turns());
                        w.set(anchor, Some(key));
                        // Reveal the newly loaded preceding turn right above the reader's position.
                        w.request_command_after_commit(&reveal);
                    }
                })
            },
        ))
        .child(virtual_each_with_copy(
            list,
            VirtualOptions {
                estimated_row_height: 88.0,
                overscan: 6,
                maintain_scroll_anchor: true,
            },
            move |_, seq, row| transcript_width(message::entry(app, &id, *seq, row), app),
            |_, row| message::copy_text(row),
        ))
        .child(show(
            move |r| r.get(streaming),
            move |b| transcript_width(message::live(b, live, &reply_thread), app),
        ))
        .child(keyed_by(
            "optimistic-user-messages",
            move |r| {
                let received = r.get(inbox);
                let mut represented = received
                    .iter()
                    .flat_map(|inbox| inbox.own_messages())
                    .map(|item| item.message.parts.as_slice())
                    .collect::<Vec<_>>();
                r.with(app.composer.pending, |pending| {
                    pending
                        .get(&pending_id)
                        .into_iter()
                        .flatten()
                        .filter(|entry| !entry.is_queued())
                        .filter(|entry| {
                            if let Some(index) = represented
                                .iter()
                                .position(|parts| *parts == entry.preview.parts.as_ref())
                            {
                                represented.remove(index);
                                return false;
                            }
                            true
                        })
                        .map(|entry| entry.preview.clone())
                        .collect::<Vec<_>>()
                })
            },
            move |b, previews| {
                col().min_w(0.0).children(
                    previews
                        .iter()
                        .map(|preview| transcript_width(message::optimistic(b, preview), app)),
                )
            },
        ))
        .child(keyed_by(
            "host-inbox",
            move |r| r.get(inbox),
            move |b, inbox| {
                col().min_w(0.0).children(
                    inbox
                        .iter()
                        .flat_map(|inbox| inbox.render(b))
                        .map(|bubble| transcript_width(bubble, app)),
                )
            },
        ))
        .child(transcript_width(summary, app))
        .child(transcript_width(now, app))
        .child(el().h(1.0).shrink(0.0).observe_geometry(tail).a11y_hidden());
    col()
        .position(Position::Relative)
        .observe_geometry(viewport)
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .child(transcript)
        .child(show(
            move |r| r.get(position) == Some(ReadingPosition::History),
            move |_| bottom_pill(app, streaming, Arc::clone(&port)),
        ))
}

fn bottom_pill(app: App, streaming: Memo<bool>, port: Arc<str>) -> El {
    row()
        .position(Position::Absolute)
        .bottom(11.0)
        .w(rel(1.0))
        .justify(JustifyContent::Center)
        .pointer_events_none()
        .child(
            button_part(
                row()
                    .align(AlignItems::Center)
                    .gap(6.0)
                    .child(icon(icons::ARROW_DOWN.into()).size(13.0).a11y_hidden())
                    .child(text("Back to bottom").text_size(11.5))
                    .child(show(move |r| r.get(streaming), move |b| pulse_dot(b, app))),
                Size::Sm,
                ButtonVariant::Secondary,
            )
            .test_id("thread-back-to-bottom")
            .pointer_events(true)
            .rounded(Radius::Full)
            .on_press(move |w| w.scroll_to_end(&port)),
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
        .style(StyleProp::ColorMotion(Spring::SNAP.into()))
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
                button_part(
                    row()
                        .gap(SPACE_2)
                        .align(AlignItems::Center)
                        .text_color(ColorToken::TextMuted)
                        .child(icon(icons::FILE_DIFF.into()).size(13.0).a11y_hidden())
                        .child(text(&title).text_size(12.5))
                        .child(details::diff_counts(added, removed))
                        .child(cards::disclosure_chevron(disclosure)),
                    Size::Sm,
                    ButtonVariant::Ghost,
                )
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

fn transcript_width(body: El, app: App) -> El {
    body.w(rel(1.0))
        .style_with(move |r, style| style.max_w(app.reading_width(r, READING_MAX_WIDTH)))
        .align_self(AlignItems::Center)
        .px(SPACE_6)
}
