//! Thread conversation page: header, virtualized transcript, floating details card, and dock.

pub(crate) mod cards;
pub(crate) mod live;
mod message;
mod work;

use std::{cell::RefCell, rc::Rc, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, PopupOptions, Size, button, headless::DisclosureState, icon_button,
    parts::button_part, popover,
};
use octoii_core::agent::AgentPhase;
use octoii_runtime::workspace::{DiffScope, WorkspaceDiff};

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

pub(crate) fn conversation(b: &mut BuildCx<'_>, app: App) -> El {
    let geometry = b.signal(None::<LayoutBox>);
    let wide = b.memo(move |r| r.get(geometry).is_some_and(|layout| layout.rect.w >= 832.0));
    col()
        .test_id("conversation")
        .observe_geometry(geometry)
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .basis(0.0)
        .h(rel(1.0))
        .child(keyed(
            move |r| r.get(app.layout.current).unwrap_or_default(),
            move |b, id| match id.as_str() {
                "" => col()
                    .h(rel(1.0))
                    .child(header_bar(app, wide).child(header_title(app, None)))
                    .child(composer::new_thread(b, app)),
                id => thread(b, app, id, wide),
            },
        ))
}

fn thread(b: &mut BuildCx<'_>, app: App, id: &str, wide: ReadSignal<bool>) -> El {
    let thread_id = id.to_owned();
    let projection = b.memo(move |r| SharedThread(app.data.thread(r, &thread_id)));
    let details_id = id.to_owned();
    let can_float = b.memo(move |r| r.get(wide) && !r.get(app.layout.panel_open));
    let compact_details = b.signal(false);
    let peek = b
        .context::<Signal<Option<cards::PeekTarget>>>()
        .expect("thread peek state");
    b.watch(
        move |r| (r.get(can_float), r.get(app.layout.panel_open)),
        move |w, (room, panel_open), _| {
            if *room || *panel_open {
                w.set_if_changed(compact_details, false);
            }
        },
    );
    col()
        .h(rel(1.0))
        .min_h(0.0)
        .min_w(0.0)
        .child(header(
            app,
            id,
            wide,
            projection,
            can_float,
            compact_details,
        ))
        .child(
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
                        .child(transcript(b, app, id, projection))
                        .child(transcript_width(
                            col().min_h(0.0).child(cards::inline_peek(app, id, peek)),
                            app,
                        ))
                        .child(composer::dock(app, id, projection)),
                )
                .child(show(
                    move |r| r.get(can_float) && r.get(app.layout.details_float),
                    move |b| {
                        details::float(b, app, &details_id, projection, app.layout.details_float)
                    },
                )),
        )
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

fn header_title(app: App, id: Option<&str>) -> El {
    let id = id.map(str::to_owned);
    text(move |r: &mut ReadCx<'_>| {
        let Some(id) = &id else {
            return "New thread".to_owned();
        };
        r.with_row(app.data.summaries, id, |row| row.map(|t| t.title.clone()))
            .or_else(|| {
                app.data
                    .thread(r, id)?
                    .meta
                    .as_ref()
                    .map(|meta| meta.title.clone())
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
    id: &str,
    wide: ReadSignal<bool>,
    projection: ReadSignal<SharedThread>,
    can_float: ReadSignal<bool>,
    compact_details: Signal<bool>,
) -> El {
    let workspace_id = id.to_owned();
    let open_id = id.to_owned();
    let diff_id = id.to_owned();
    let detail_id = id.to_owned();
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
                        app.data
                            .workspace(r, &workspace_id)
                            .map(|workspace| workspace.name)
                    },
                    move |_, name| {
                        name.as_deref()
                            .map_or_else(el, |name| project_crumb(wide, name))
                    },
                ))
                .child(header_title(app, Some(id)))
                .child(show(
                    move |r| {
                        r.with(projection, |p| {
                            p.0.as_ref().is_some_and(|t| t.pending_approval.is_some())
                        })
                    },
                    move |_| waiting_pill(),
                )),
        )
        .child(
            row()
                .role(Role::Group)
                .label("View controls")
                .shrink(0.0)
                .gap(4.0)
                .align(AlignItems::Center)
                .child(show(
                    move |r| {
                        !r.get(app.layout.compact)
                            && details::local_workspace_path(r, app, &open_id).is_some()
                    },
                    {
                        let id = id.to_owned();
                        move |b| open_menu(b, app, &id)
                    },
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
                                    let id = diff_id.clone();
                                    text(move |r: &mut ReadCx<'_>| {
                                        r.with(app.workspace_info, |workspaces| {
                                            workspaces
                                                .get(&id)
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
                    .on_press(move |w| toggle_changes(w, app)),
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
                            let id = detail_id.clone();
                            popover(
                                b,
                                "thread-details",
                                compact_details.into(),
                                PopupOptions::default().placement(Placement::BELOW.fit(true)),
                                trigger,
                                move |b| details::content(b, app, &id, projection, compact_details),
                            )
                        }
                    },
                ))
                .child(
                    icon_button(icons::PANEL_RIGHT, "Toggle right panel")
                        .test_id("thread-panel-toggle")
                        .expanded_state(move |r: &mut ReadCx<'_>| {
                            Some(r.get(app.layout.panel_open))
                        })
                        .on_press(move |w| {
                            let open = !w.get(app.layout.panel_open);
                            w.set(app.layout.panel_open, open);
                            if !open {
                                w.set(app.layout.panel_filled, false);
                            }
                        }),
                ),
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

fn toggle_changes(w: &mut WriteCx<'_>, app: App) {
    let active = w.read(|r| {
        let Some(thread) = r.get(app.layout.current) else {
            return false;
        };
        let path = app.layout.panel.change_path(r, &thread);
        panel::active_context(r, &app, &thread)
            .is_some_and(|context| context.view_id == crate::views::diff_id(path.as_deref()))
    });
    if active {
        w.set(app.layout.panel_open, false);
        w.set(app.layout.panel_filled, false);
    } else if let Some(thread) = w.get(app.layout.current) {
        app.layout
            .panel
            .set_change_scope(w, &thread, DiffScope::Uncommitted);
        panel::open_changes(w, &app, None);
    }
}

fn open_menu(b: &mut BuildCx<'_>, app: App, id: &str) -> El {
    let open = b.signal(false);
    let id = id.to_owned();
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
                    let id = id.clone();
                    button(label, Size::Sm, ButtonVariant::Ghost)
                        .test_id(format!("thread-open-{key}"))
                        .on_press(move |w| {
                            let path = w.read(|r| details::local_workspace_path(r, app, &id));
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

const TRANSCRIPT: &str = "thread-transcript";
const REVEAL_EARLIER: &str = "transcript.reveal-earlier";

fn transcript(b: &mut BuildCx<'_>, app: App, id: &str, projection: ReadSignal<SharedThread>) -> El {
    let list = b.list::<u64, work::TimelineRow>();
    let hidden = b.signal(0usize);
    let anchor = b.signal(None::<u64>);
    let history = Rc::new(RefCell::new(work::HistoryCache::default()));
    let cache = Rc::clone(&history);
    let live = b.context::<live::ThreadLiveHub>().expect("thread live hub");
    b.watch(
        move |r| {
            r.with(projection, |state| {
                state.0.as_deref().map(SharedEvents::from)
            })
        },
        move |w, state, _| {
            let mut history = cache.borrow_mut();
            let events = state.as_ref().map(|state| &state.events);
            let revision = state.as_ref().map_or(0, |state| state.revision);
            history.update(events, revision, |edit| edit.apply(w, list));
            w.set_if_changed(hidden, history.hidden_turns());
        },
    );
    let id = id.to_owned();
    let pending_id = id.clone();
    let now = details::now(b, app, &id);
    let summary = turn_changes(b, app, &id, projection);
    col()
        .test_id(TRANSCRIPT)
        .id(TRANSCRIPT)
        .label("Transcript")
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .pt(SPACE_2)
        .pb(SPACE_4)
        .overflow_y(Overflow::Scroll)
        .follow_tail()
        .maintain_scroll_anchor(true)
        .selectable(true)
        .on_command(REVEAL_EARLIER, move |w| {
            if let Some(key) = w.get(anchor) {
                w.set(anchor, None);
                w.reveal_row(TRANSCRIPT, key);
            }
        })
        .child(show(
            move |r| r.get(hidden) > 0,
            move |_| {
                let history = Rc::clone(&history);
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
                        w.set(hidden, history.hidden_turns());
                        w.set(anchor, Some(key));
                        // Reveal the newly loaded preceding turn right above the reader's position.
                        w.request_command_after_commit(REVEAL_EARLIER);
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
            move |r| r.get(live.has_live),
            move |b| transcript_width(message::live(b, live), app),
        ))
        .child(keyed_by(
            "optimistic-user-messages",
            move |r| {
                r.with(app.composer.pending, |pending| {
                    pending
                        .get(&pending_id)
                        .into_iter()
                        .flatten()
                        .filter(|entry| !entry.is_queued())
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
        .child(transcript_width(summary, app))
        .child(transcript_width(now, app))
}

fn turn_changes(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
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
                            app.layout.panel.set_change_scope(
                                w,
                                &panel_thread,
                                DiffScope::LastTurn,
                            );
                            panel::open_tab(w, app, &panel_thread, panel::TabKey::Changes);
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
