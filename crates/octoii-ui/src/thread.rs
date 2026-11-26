use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
    sync::Arc,
};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, Size, button, button_part, chip, collapsible, icon_button,
    markdown::{Doc, Inline, Kind, Style as MarkdownStyle, markdown},
    popover,
};
use octoii_core::{
    agent::{AgentPhase, MessagePart, ThreadEvent},
    catalog::WorkspaceSpec,
    llm::{InputContent, ToolCall},
    view::{CardRef, ViewRef},
};
use octoii_runtime::{reactive::ThreadProjection, workspace::DiffScope};

use crate::{App, WorkspaceDestination, composer, details, panel};

type Events = Arc<BTreeMap<u64, Arc<ThreadEvent>>>;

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
            move |r| r.get(app.current).unwrap_or_default(),
            move |b, id| match id.as_str() {
                "" => col().h(rel(1.0)).child(header(app, None, wide)).child(
                    col()
                        .grow(1.0)
                        .align(AlignItems::Center)
                        .justify(JustifyContent::Center)
                        .child(
                            text("Select a thread or start a new one")
                                .text_color(ColorToken::TextMuted),
                        ),
                ),
                id => thread(b, app, id, wide),
            },
        ))
}

fn thread(b: &mut BuildCx<'_>, app: App, id: &str, wide: ReadSignal<bool>) -> El {
    let thread_id = id.to_owned();
    let projection = b.memo(move |r| SharedThread(app.data.thread(r, &thread_id)));
    let details_id = id.to_owned();
    col()
        .h(rel(1.0))
        .min_h(0.0)
        .min_w(0.0)
        .child(header(app, Some(id), wide))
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
                        .child(composer::dock(app, id, projection)),
                )
                .child(show(
                    move |r| r.get(wide) && r.get(app.details_open),
                    move |b| details::float(b, app, &details_id, projection),
                )),
        )
}

#[derive(Clone)]
pub(crate) struct SharedThread(pub(crate) Option<Arc<ThreadProjection>>);

impl PartialEq for SharedThread {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

pub(crate) fn workspace(r: &mut ReadCx<'_>, app: App, id: &str) -> Option<WorkspaceSpec> {
    let workspace = r.with_row(app.data.summaries, &id.to_owned(), |row| {
        row.and_then(|summary| summary.workspace_id.clone())
    })?;
    r.with(app.data.catalog, |catalog| {
        catalog.workspaces.get(&workspace).cloned()
    })
}

fn header(app: App, id: Option<&str>, wide: ReadSignal<bool>) -> El {
    let title_id = id.map(str::to_owned);
    let mut bar = row()
        .test_id("thread-header")
        .min_h(48.0)
        .shrink(0.0)
        .px(12.0)
        .gap(4.0)
        .align(AlignItems::Center)
        .child(show(
            move |r| r.get(app.compact) || !r.get(app.sidebar_open),
            move |_| {
                icon_button(icons::PANEL_LEFT, "Show sidebar")
                    .test_id("show-sidebar")
                    .on_press(move |w| w.set(app.sidebar_open, true))
            },
        ))
        .child(
            col()
                .grow(1.0)
                .basis(0.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        let Some(id) = title_id.as_ref() else {
                            return "Threads".to_owned();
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
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis)
                    .text_size(FontSizeToken::Sm)
                    .text_weight(600),
                )
                .children(id.map(|id| {
                    let id = id.to_owned();
                    text(move |r: &mut ReadCx<'_>| {
                        workspace(r, app, &id).map_or_else(String::new, |workspace| {
                            let host = details::host_name(r, app, &workspace);
                            format!("{} · {host}", workspace.name)
                        })
                    })
                    .test_id("thread-workspace")
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis)
                    .text_size(FontSizeToken::Xs)
                    .text_color(ColorToken::TextMuted)
                })),
        );
    if let Some(id) = id {
        let path_id = id.to_owned();
        let diff_id = id.to_owned();
        let detail_id = id.to_owned();
        bar = bar
            .child(show(
                move |r| {
                    !r.get(app.compact) && details::local_workspace_path(r, app, &path_id).is_some()
                },
                {
                    let id = id.to_owned();
                    move |b| open_menu(b, app, &id)
                },
            ))
            .child(
                button(
                    move |r: &mut ReadCx<'_>| {
                        r.with(app.workspace_info, |workspaces| {
                            workspaces.get(&diff_id).map_or_else(
                                || "Changes".to_owned(),
                                |diff| {
                                    let (_, added, removed) = details::change_counts(diff);
                                    format!("+{added} −{removed}")
                                },
                            )
                        })
                    },
                    Size::Sm,
                    ButtonVariant::Ghost,
                )
                .test_id("thread-changes")
                .label("Changes")
                .on_press(move |w| toggle_changes(w, app)),
            )
            .child(keyed(
                move |r| r.get(wide),
                move |_, wide| {
                    let trigger = icon_button(icons::INFO, "Thread details");
                    if *wide {
                        trigger
                            .test_id("thread-details")
                            .expanded_state(move |r: &mut ReadCx<'_>| Some(r.get(app.details_open)))
                            .on_press(move |w| {
                                let open = !w.get(app.details_open);
                                w.set(app.details_open, open);
                            })
                    } else {
                        let id = detail_id.clone();
                        popover(
                            "thread-details",
                            app.details_open.into(),
                            Placement::BELOW.fit(true),
                            trigger,
                            move |b| details::content(b, app, &id),
                        )
                    }
                },
            ))
            .child(
                icon_button(icons::PANEL_RIGHT, "Toggle right panel")
                    .test_id("thread-panel-toggle")
                    .on_press(move |w| {
                        let open = !w.get(app.panel_open);
                        w.set(app.panel_open, open);
                        if !open {
                            w.set(app.panel_filled, false);
                        }
                    }),
            );
    }
    bar
}

fn toggle_changes(w: &mut WriteCx<'_>, app: App) {
    let active = w.read(|r| {
        let Some(thread) = r.get(app.current) else {
            return false;
        };
        let path = app.panel.change_path(r, &thread);
        panel::active_context(r, &app, &thread)
            .is_some_and(|context| context.view_id == crate::views::diff_id(path.as_deref()))
    });
    if active {
        w.set(app.panel_open, false);
        w.set(app.panel_filled, false);
    } else {
        panel::open_changes(w, &app, None);
    }
}

fn open_menu(b: &mut BuildCx<'_>, app: App, id: &str) -> El {
    let open = b.signal(false);
    let id = id.to_owned();
    popover(
        "thread-open-workspace",
        open.into(),
        Placement::BELOW.fit(true),
        button_part(
            row()
                .align(AlignItems::Center)
                .gap(3.0)
                .child(text("Open"))
                .child(icon(icons::CHEVRON_DOWN.into()).size(12.0).a11y_hidden()),
            Size::Sm,
            ButtonVariant::Ghost,
        ),
        move |_| {
            col().children(
                [
                    ("Folder", "folder", WorkspaceDestination::Folder),
                    ("Editor", "editor", WorkspaceDestination::Editor),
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

#[derive(Clone)]
struct EventRow(Arc<ThreadEvent>);

impl PartialEq for EventRow {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, PartialEq)]
enum TimelineRow {
    Event(EventRow),
    Work(Vec<Call>),
    Live,
}

#[derive(Clone, PartialEq)]
struct Call {
    key: u64,
    source: EventRow,
    result: Option<EventRow>,
    children: Vec<Self>,
}

impl Call {
    fn call(&self) -> &ToolCall {
        match self.source.0.as_ref() {
            ThreadEvent::ToolCall(call) | ThreadEvent::ScriptToolCall { call, .. } => call,
            _ => unreachable!("call source must be a tool call"),
        }
    }
}

/// Results update their original rows, preserving each disclosure and scroll anchor.
fn history(events: &Events) -> Vec<(u64, TimelineRow)> {
    let mut rows = Vec::new();
    let mut stretch = None;
    let mut positions = BTreeMap::<&str, (usize, usize, Option<usize>)>::new();
    for (&seq, event) in events.iter() {
        let row = || EventRow(Arc::clone(event));
        let call_row = || Call {
            key: seq,
            source: row(),
            result: None,
            children: Vec::new(),
        };
        match event.as_ref() {
            ThreadEvent::ToolCall(call) => {
                let row_index = *stretch.get_or_insert_with(|| {
                    let index = rows.len();
                    rows.push((seq, TimelineRow::Work(Vec::new())));
                    index
                });
                let TimelineRow::Work(calls) = &mut rows[row_index].1 else {
                    unreachable!()
                };
                positions.insert(&call.id, (row_index, calls.len(), None));
                calls.push(call_row());
            }
            ThreadEvent::ScriptToolCall {
                outer_call_id,
                call,
            } => {
                let Some(&(row_index, index, _)) = positions.get(outer_call_id.as_str()) else {
                    continue;
                };
                let TimelineRow::Work(calls) = &mut rows[row_index].1 else {
                    unreachable!()
                };
                let children = &mut calls[index].children;
                positions.insert(&call.id, (row_index, index, Some(children.len())));
                children.push(call_row());
            }
            ThreadEvent::ToolResult { call_id, .. }
            | ThreadEvent::ScriptToolResult { call_id, .. } => {
                let Some(&(row_index, index, child)) = positions.get(call_id.as_str()) else {
                    continue;
                };
                let TimelineRow::Work(calls) = &mut rows[row_index].1 else {
                    unreachable!()
                };
                let call = &mut calls[index];
                let call = child.map_or(&mut call.result, |child| &mut call.children[child].result);
                *call = Some(row());
            }
            ThreadEvent::AssistantTurn(reply) => {
                stretch = None;
                if !reply.text.is_empty()
                    || reply
                        .reasoning
                        .as_ref()
                        .is_some_and(|text| !text.is_empty())
                {
                    rows.push((seq, TimelineRow::Event(row())));
                }
            }
            ThreadEvent::UserMessage { .. }
            | ThreadEvent::TurnCancelled
            | ThreadEvent::TurnFailed { .. }
            | ThreadEvent::InterruptNotice { .. }
            | ThreadEvent::CompactionRecap { .. } => {
                stretch = None;
                rows.push((seq, TimelineRow::Event(row())));
            }
            ThreadEvent::ApprovalResolved(resolution) if resolution.answer.is_some() => {
                stretch = None;
                rows.push((seq, TimelineRow::Event(row())));
            }
            _ => {}
        }
    }
    rows
}

fn transcript(b: &mut BuildCx<'_>, app: App, id: &str, projection: ReadSignal<SharedThread>) -> El {
    let mut cached_events: Option<Events> = None;
    let mut cached_rows = Vec::new();
    let has_live = b.memo(move |r| {
        r.with(projection, |thread| {
            thread.0.as_ref().is_some_and(|thread| {
                !thread.live.text.is_empty()
                    || !thread.live.reasoning.is_empty()
                    || !thread.live.tools.is_empty()
            })
        })
    });
    let events = b.memo(move |r| {
        SharedEvents(r.with(projection, |state| {
            state.0.as_ref().map(|thread| thread.events.clone())
        }))
    });
    let list = b.derive_list(move |r| {
        r.with(events, |state| match &state.0 {
            Some(events)
                if !cached_events
                    .as_ref()
                    .is_some_and(|old| Arc::ptr_eq(old, events)) =>
            {
                cached_rows = history(events);
                cached_events = Some(Arc::clone(events));
            }
            None => {
                cached_rows.clear();
                cached_events = None;
            }
            _ => {}
        });
        let mut rows = cached_rows.clone();
        if r.get(has_live) {
            rows.push((u64::MAX, TimelineRow::Live));
        }
        rows
    });
    let id = id.to_owned();
    let now = details::now(b, app, &id);
    let summary = turn_changes(b, app, &id, projection);
    col()
        .test_id("thread-transcript")
        .label("Transcript")
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .pt(12.0)
        .overflow_y(Overflow::Scroll)
        .follow_tail()
        .selectable(true)
        .child(virtual_each_with_copy(
            list,
            VirtualOptions {
                estimated_row_height: 82.0,
                ..VirtualOptions::default()
            },
            move |b, seq, row| {
                let body = if *seq == u64::MAX {
                    live(b, projection)
                } else {
                    entry(app, &id, *seq, row)
                };
                transcript_width(body)
            },
            |_, row| copy_text(row),
        ))
        .child(transcript_width(summary))
        .child(transcript_width(now))
}

#[derive(Clone)]
struct SharedEvents(Option<Events>);

impl PartialEq for SharedEvents {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

fn turn_changes(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let counts = b.signal(None);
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
            w.set(counts, None);
            let Some(seq) = *next else { return };
            let id = id.clone();
            let runtime = app.runtime(w);
            w.spawn_in(scope, "Last turn changes", move |task| async move {
                let Ok(diff) = runtime.workspace_diff(&id, DiffScope::LastTurn).await else {
                    return;
                };
                let (files, added, removed) = details::change_counts(&diff);
                if files > 0 {
                    task.write(move |w| {
                        if w.get(settled) == Some(seq) {
                            w.set(counts, Some((files, added, removed)));
                        }
                    });
                }
            });
        },
    );
    el().child(keyed_by(
        "last-turn-changes",
        move |r| r.get(counts),
        move |_, counts| {
            let Some((files, added, removed)) = counts else {
                return el();
            };
            let title = if *files == 1 {
                "1 file changed".to_owned()
            } else {
                format!("{files} files changed")
            };
            button_part(
                row()
                    .gap(8.0)
                    .align(AlignItems::Center)
                    .child(icon(icons::FILE_DIFF.into()).size(14.0).a11y_hidden())
                    .child(text(title).text_weight(500))
                    .child(text(format!("+{added} −{removed}")).text_color(ColorToken::TextMuted)),
                Size::Sm,
                ButtonVariant::Ghost,
            )
            .test_id("turn-change-summary")
            .label("Review changes from the last turn")
            .align_self(AlignItems::Start)
            .on_press(move |w| {
                if let Some(thread) = w.get(app.current) {
                    app.panel.set_change_scope(w, &thread, DiffScope::LastTurn);
                    panel::open_changes(w, &app, None);
                }
            })
        },
    ))
}

fn transcript_width(body: El) -> El {
    body.w(rel(1.0))
        .max_w(760.0)
        .align_self(AlignItems::Center)
        .px(18.0)
}

fn entry(app: App, thread: &str, seq: u64, source: RowSignal<u64, TimelineRow>) -> El {
    #[derive(Clone, PartialEq)]
    enum Content {
        Event(EventRow),
        Work,
    }

    let thread = thread.to_owned();
    let selection = source.clone();
    col()
        .test_id(format!("thread-row-{seq}"))
        .min_w(0.0)
        .pb(8.0)
        .child(keyed_by(
            "timeline-entry",
            move |r| {
                selection.with(r, |row| match row {
                    Some(TimelineRow::Event(event)) => Some(Content::Event(event.clone())),
                    Some(TimelineRow::Work(_)) => Some(Content::Work),
                    _ => None,
                })
            },
            move |b, content| match content {
                Some(Content::Event(event)) => event_view(b, app, &thread, seq, event.0.as_ref()),
                Some(Content::Work) => work(b, app, &thread, seq, source.clone()),
                _ => el(),
            },
        ))
}

fn event_view(b: &mut BuildCx<'_>, app: App, thread: &str, seq: u64, event: &ThreadEvent) -> El {
    match event {
        ThreadEvent::UserMessage { parts, .. } => col()
            .test_id(format!("user-message-{seq}"))
            .align_self(AlignItems::End)
            .min_w(0.0)
            .max_w(rel(0.84))
            .gap(4.0)
            .children(parts.iter().enumerate().map(|(index, part)| {
                match part {
                    MessagePart::Content(InputContent::InputText { text: source }) => {
                        prose(b, app, thread, source)
                            .bg(ColorToken::Surface)
                            .rounded(RadiusToken::Lg)
                            .px(12.0)
                            .py(8.0)
                    }
                    MessagePart::Content(content) => chip(attachment_name(content))
                        .test_id(format!("message-attachment-{seq}-{index}"))
                        .align_self(AlignItems::End),
                    MessagePart::ViewRef(reference) => {
                        reference_chip(b, app, thread, seq, index, reference)
                    }
                }
            })),
        ThreadEvent::AssistantTurn(reply) => {
            let mut body = col().gap(5.0).test_id(format!("assistant-message-{seq}"));
            if let Some(reasoning) = reply.reasoning.as_ref().filter(|text| !text.is_empty()) {
                let reasoning = reasoning.clone();
                let open = b.signal(false);
                body = body.child(collapsible(
                    b,
                    &format!("reasoning-{seq}"),
                    open.into(),
                    work_label(icons::BRAIN, "Thought"),
                    move |b| work_branch(markdown(b, reasoning.clone())),
                ));
            }
            if !reply.text.is_empty() {
                body = body.child(prose(b, app, thread, &reply.text));
            }
            body
        }
        ThreadEvent::TurnFailed { summary } | ThreadEvent::InterruptNotice { summary, .. } => {
            text(summary)
                .text_size(FontSizeToken::Sm)
                .text_color(ColorToken::Danger)
        }
        ThreadEvent::TurnCancelled => text("Stopped")
            .text_size(FontSizeToken::Sm)
            .text_color(ColorToken::TextMuted),
        ThreadEvent::CompactionRecap { summary, .. } => {
            let open = b.signal(false);
            let summary = summary.clone();
            collapsible(
                b,
                &format!("context-recap-{seq}"),
                open.into(),
                work_label(icons::LAYERS, "Context compacted"),
                move |b| work_branch(markdown(b, summary.clone())),
            )
        }
        ThreadEvent::ApprovalResolved(resolution) => resolution
            .answer
            .as_ref()
            .map_or_else(el, |answer| text(answer).text_color(ColorToken::TextMuted)),
        _ => el(),
    }
}

pub(crate) fn attachment_name(content: &InputContent) -> String {
    match content {
        InputContent::InputImage { file, .. }
        | InputContent::InputFile { file }
        | InputContent::ResourceLink { file, .. } => file
            .filename
            .clone()
            .unwrap_or_else(|| file.media_type.clone()),
        InputContent::InputText { text } => text.clone(),
    }
}

fn copy_text(row: &TimelineRow) -> String {
    match row {
        TimelineRow::Event(row) => match row.0.as_ref() {
            ThreadEvent::UserMessage { parts, .. } => {
                let source = parts
                    .iter()
                    .map(|part| match part {
                        MessagePart::Content(content) => attachment_name(content),
                        MessagePart::ViewRef(reference) => {
                            CardRef::InlineView(reference.view_id.clone()).to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                markdown_copy(&source)
            }
            ThreadEvent::AssistantTurn(reply) => markdown_copy(&reply.text),
            ThreadEvent::TurnFailed { summary } | ThreadEvent::InterruptNotice { summary, .. } => {
                summary.clone()
            }
            ThreadEvent::TurnCancelled => "Stopped".into(),
            ThreadEvent::CompactionRecap { .. } => "Context compacted".into(),
            ThreadEvent::ApprovalResolved(resolution) => {
                resolution.answer.clone().unwrap_or_default()
            }
            _ => String::new(),
        },
        TimelineRow::Work(calls) => stretch_title(calls),
        TimelineRow::Live => String::new(),
    }
}

fn markdown_copy(source: &str) -> String {
    let mut doc = Doc::new(false);
    doc.update(source);
    doc.row_text().text
}

fn work(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    seq: u64,
    source: RowSignal<u64, TimelineRow>,
) -> El {
    let open = b.signal(false);
    let title = source.clone();
    let thread = thread.to_owned();
    collapsible(
        b,
        &format!("work-{seq}"),
        open.into(),
        work_label(icons::WRENCH, move |r: &mut ReadCx<'_>| {
            title.with(r, |row| match row {
                Some(TimelineRow::Work(calls)) => stretch_title(calls),
                _ => String::new(),
            })
        }),
        move |b| {
            let source = source.clone();
            let calls = b.derive_list(move |r| {
                source.with(r, |row| match row {
                    Some(TimelineRow::Work(calls)) => keyed_calls(calls),
                    _ => Vec::new(),
                })
            });
            let thread = thread.clone();
            work_branch(keyed(
                move |r| r.len(calls) == 1,
                move |b, single| {
                    if *single {
                        call_detail(b, app, &thread, calls.row(seq))
                    } else {
                        let thread = thread.clone();
                        col().child(each(calls, move |b, _, call| {
                            call_line(b, app, &thread, call)
                        }))
                    }
                },
            ))
        },
    )
}

fn keyed_calls(calls: &[Call]) -> Vec<(u64, Call)> {
    calls.iter().map(|call| (call.key, call.clone())).collect()
}

fn stretch_title(calls: &[Call]) -> String {
    if let [call] = calls {
        return call_title(call);
    }
    let failed = calls.iter().filter(|call| call_failed(call)).count();
    let count = calls.len();
    if failed == 0 {
        format!("{count} tool calls")
    } else {
        format!("{count} tool calls · {failed} failed")
    }
}

fn call_failed(call: &Call) -> bool {
    call.result.as_ref().is_some_and(|event| {
        matches!(
            event.0.as_ref(),
            ThreadEvent::ToolResult {
                is_error: true,
                interrupted: false,
                ..
            } | ThreadEvent::ScriptToolResult { is_error: true, .. }
        )
    }) || call.children.iter().any(call_failed)
}

fn call_title(call: &Call) -> String {
    let tool = call.call();
    let mut title = if tool.name == "execute" {
        let count = call.children.len();
        match count {
            0 => "JavaScript".to_owned(),
            1 => "JavaScript · 1 call".to_owned(),
            _ => format!("JavaScript · {count} calls"),
        }
    } else {
        let subject = ["path", "command", "query"]
            .iter()
            .find_map(|key| tool.arguments.get(key).and_then(|value| value.as_str()));
        subject.map_or_else(
            || tool.name.clone(),
            |subject| format!("{} · {subject}", tool.name),
        )
    };
    if matches!(
        call.result.as_ref().map(|event| event.0.as_ref()),
        Some(ThreadEvent::ToolResult {
            interrupted: true,
            ..
        })
    ) {
        title.push_str(" · Stopped");
    } else if call_failed(call) {
        title.push_str(" · Failed");
    }
    title
}

fn call_line(b: &mut BuildCx<'_>, app: App, thread: &str, call: RowSignal<u64, Call>) -> El {
    let glyph = b.read(|r| {
        call.with(r, |call| {
            if call.is_some_and(|call| call.call().name == "execute") {
                icons::CODE
            } else {
                icons::WRENCH
            }
        })
    });
    let title = call.clone();
    let open = b.signal(false);
    let thread = thread.to_owned();
    collapsible(
        b,
        &format!("call-{}", call.key()),
        open.into(),
        work_label(glyph, move |r: &mut ReadCx<'_>| {
            title.with(r, |call| call.map(call_title).unwrap_or_default())
        }),
        move |b| work_branch(call_detail(b, app, &thread, call.clone())),
    )
}

fn call_detail(b: &mut BuildCx<'_>, app: App, thread: &str, call: RowSignal<u64, Call>) -> El {
    let Some(tool) = b.read(|r| call.with(r, |call| call.map(|call| call.call().clone()))) else {
        return el();
    };
    let seq = *call.key();
    let children = call.clone();
    let children = b.derive_list(move |r| {
        children.with(r, |call| {
            call.map_or_else(Vec::new, |call| keyed_calls(&call.children))
        })
    });
    let result_thread = thread.to_owned();
    let child_thread = thread.to_owned();
    let input = if tool.name == "execute" {
        result_text(tool.arguments.get("code").unwrap_or(&tool.arguments))
    } else {
        serde_json::to_string_pretty(&tool.arguments).unwrap_or_else(|_| tool.arguments.to_string())
    };
    col()
        .gap(5.0)
        .child(code_block(app, input).test_id(format!("call-input-{seq}")))
        .child(each(children, move |b, _, child| {
            call_line(b, app, &child_thread, child)
        }))
        .child(keyed_by(
            "tool-result",
            move |r| call.with(r, |call| call.and_then(|call| call.result.clone())),
            move |_, event| match event.as_ref().map(|event| event.0.as_ref()) {
                Some(ThreadEvent::ToolResult {
                    output, view_id, ..
                }) => col()
                    .gap(4.0)
                    .child(
                        code_block(app, result_text(output)).test_id(format!("call-result-{seq}")),
                    )
                    .children(
                        view_id
                            .as_ref()
                            .map(|view| view_chip(app, &result_thread, view)),
                    ),
                Some(ThreadEvent::ScriptToolResult { output, .. }) => {
                    code_block(app, result_text(output)).test_id(format!("call-result-{seq}"))
                }
                _ => el(),
            },
        ))
}

fn result_text(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

pub(crate) fn code_block(app: App, source: String) -> El {
    text(source)
        .w(rel(1.0))
        .p(8.0)
        .rounded(RadiusToken::Md)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Surface))
        .style_with(move |r, style| style.text_family(app.code_family(r)))
        .text_size(FontSizeToken::Xs)
        .text_wrap(TextWrap::Words)
}

fn work_branch(content: impl IntoView) -> El {
    row()
        .ml(12.0)
        .gap(12.0)
        .min_w(0.0)
        .child(el().w(1.0).shrink(0.0).bg(ColorToken::Border).a11y_hidden())
        .child(col().min_w(0.0).grow(1.0).pb(4.0).child(content))
}

fn work_label(glyph: icons::LucideIcon, caption: impl IntoText) -> El {
    row()
        .h(28.0)
        .min_w(0.0)
        .align(AlignItems::Center)
        .gap(7.0)
        .text_color(ColorToken::TextMuted)
        .child(
            row()
                .size(20.0)
                .shrink(0.0)
                .rounded(Radius::Full)
                .bg(ColorToken::Surface)
                .justify(JustifyContent::Center)
                .align(AlignItems::Center)
                .child(icon(glyph.into()).size(12.0).a11y_hidden()),
        )
        .child(
            text(caption)
                .min_w(0.0)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis)
                .text_size(FontSizeToken::Xs),
        )
}

fn live(b: &mut BuildCx<'_>, projection: ReadSignal<SharedThread>) -> El {
    let text_buffer = stream_text(b, move |r| {
        r.with(projection, |thread| {
            thread
                .0
                .as_ref()
                .map(|thread| thread.live.text.clone())
                .unwrap_or_default()
        })
    });
    let reasoning = stream_text(b, move |r| {
        r.with(projection, |thread| {
            thread
                .0
                .as_ref()
                .map(|thread| thread.live.reasoning.clone())
                .unwrap_or_default()
        })
    });
    let live_tools = b.derive_list(move |r| {
        r.with(projection, |thread| {
            thread
                .0
                .iter()
                .flat_map(|thread| thread.live.tools.iter())
                .map(|(id, status)| (id.clone(), status.clone()))
                .collect()
        })
    });
    col()
        .test_id("thread-live")
        .gap(4.0)
        .min_w(0.0)
        .child(show(
            move |r| r.with_text(reasoning, |reasoning| !reasoning.is_empty()),
            move |b| {
                let open = b.signal(false);
                collapsible(
                    b,
                    "live-reasoning",
                    open.into(),
                    work_label(icons::BRAIN, "Thinking"),
                    move |b| work_branch(markdown(b, reasoning)),
                )
            },
        ))
        .child(each(live_tools, |_, id, status| {
            work_label(icons::WRENCH, move |r: &mut ReadCx<'_>| {
                status.with(r, |status| status.cloned().unwrap_or_default())
            })
            .test_id(format!("live-call-{id}"))
        }))
        .child(markdown(b, text_buffer).test_id("live-text"))
}

fn stream_text(
    b: &mut BuildCx<'_>,
    source: impl Fn(&mut ReadCx<'_>) -> String + 'static,
) -> TextBuffer {
    let value = b.memo(source);
    let initial = b.sample(value);
    let buffer = b.text_buffer(initial);
    b.watch(
        move |r| r.get(value),
        move |w, next, previous| {
            let Some(previous) = previous else { return };
            if let Some(suffix) = next.strip_prefix(previous) {
                w.append_text(buffer, suffix);
            } else {
                w.splice_text(
                    buffer,
                    TextBufferEdit::Splice {
                        range: 0..previous.len(),
                        insert: next.clone(),
                    },
                );
            }
        },
    );
    buffer
}

fn prose(b: &mut BuildCx<'_>, app: App, thread: &str, source: &str) -> El {
    if !source.contains("{id=") {
        return markdown(b, source);
    }
    let mut doc = Doc::new(false);
    doc.update(source);
    let mut from = 0;
    let mut body = col().gap(8.0).min_w(0.0);
    for block in doc.blocks() {
        let Kind::Paragraph(inline) = &block.kind else {
            continue;
        };
        let raw = &source[block.source.clone()];
        let cards = paragraph_cards(raw, inline);
        if cards.is_empty() {
            continue;
        }
        if !source[from..block.source.start].trim().is_empty() {
            body = body.child(markdown(b, &source[from..block.source.start]));
        }
        body = body.child(card_paragraph(b, app, thread, raw, cards));
        from = block.source.end;
    }
    if from == 0 {
        return markdown(b, source);
    }
    if !source[from..].trim().is_empty() {
        body = body.child(markdown(b, &source[from..]));
    }
    body
}

fn card_paragraph(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    source: &str,
    cards: Vec<(Range<usize>, CardRef)>,
) -> El {
    let mut paragraph = if cards
        .iter()
        .any(|(_, card)| matches!(card, CardRef::BlockView(_)))
    {
        col()
    } else {
        row().align(AlignItems::Center).wrap(FlexWrap::Wrap)
    }
    .gap(4.0)
    .min_w(0.0);
    let mut from = 0;
    for (range, card) in cards {
        let before = source[from..range.start].trim();
        if !before.is_empty() {
            paragraph = paragraph.child(markdown(b, before).min_w(0.0).max_w(rel(1.0)));
        }
        paragraph = paragraph.child(match card {
            CardRef::InlineView(view) => view_chip(app, thread, &view),
            CardRef::BlockView(view) => view_card(app, thread, &view),
            CardRef::Thread(id) => thread_link(app, &id),
        });
        from = range.end;
    }
    let after = source[from..].trim();
    if !after.is_empty() {
        paragraph = paragraph.child(markdown(b, after).min_w(0.0).max_w(rel(1.0)));
    }
    paragraph
}

fn paragraph_cards(raw: &str, inline: &Inline) -> Vec<(Range<usize>, CardRef)> {
    let mut visible = BTreeMap::<&str, VecDeque<bool>>::new();
    let mut cards = Vec::new();
    for (index, _) in raw.match_indices(':') {
        if index > 0 && raw.as_bytes()[index - 1] == b':' {
            continue;
        }
        let Some(end) = raw[index..].find('}').map(|end| index + end + 1) else {
            continue;
        };
        let candidate = &raw[index..end];
        let Ok(card) = candidate.parse::<CardRef>() else {
            continue;
        };
        let occurrences = visible.entry(candidate).or_insert_with(|| {
            inline
                .text
                .match_indices(candidate)
                .map(|(start, _)| {
                    !inline.styles.iter().any(|(range, style)| {
                        range.contains(&start)
                            && matches!(style, MarkdownStyle::Code | MarkdownStyle::Link(_))
                    })
                })
                .collect()
        });
        let escaped = raw[..index]
            .bytes()
            .rev()
            .take_while(|&byte| byte == b'\\')
            .count()
            % 2
            != 0;
        if occurrences.pop_front() == Some(true) && !escaped {
            cards.push((index..end, card));
        }
    }
    cards
}

fn view_chip(app: App, thread: &str, view: &str) -> El {
    let thread = thread.to_owned();
    let view = view.to_owned();
    let read_view = view.clone();
    let read_thread = thread.clone();
    button(
        move |r: &mut ReadCx<'_>| {
            app.data
                .thread(r, &read_thread)
                .and_then(|thread| thread.views.get(&read_view).map(|view| view.title.clone()))
                .unwrap_or_else(|| format!("View {read_view}"))
        },
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .test_id(format!("thread-view-{view}"))
    .align_self(AlignItems::Start)
    .on_press(move |w| panel::open_view(w, &app, &thread, &view))
}

fn view_card(app: App, thread: &str, view: &str) -> El {
    row()
        .gap(4.0)
        .align(AlignItems::Center)
        .child(
            icon(icons::PANEL_TOP.into())
                .size(14.0)
                .text_color(ColorToken::TextMuted)
                .a11y_hidden(),
        )
        .child(view_chip(app, thread, view))
}

pub(crate) fn thread_link(app: App, id: &str) -> El {
    let id = id.to_owned();
    let read_id = id.clone();
    button(
        move |r: &mut ReadCx<'_>| {
            r.with_row(app.data.summaries, &read_id, |thread| {
                thread
                    .map(|thread| thread.title.clone())
                    .unwrap_or_else(|| read_id.clone())
            })
        },
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .test_id(format!("thread-link-{id}"))
    .max_w(rel(1.0))
    .min_w(0.0)
    .max_lines(1)
    .text_overflow(TextOverflow::Ellipsis)
    .align_self(AlignItems::Start)
    .on_press(move |w| app.select(w, &id))
}

fn reference_chip(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    seq: u64,
    index: usize,
    reference: &ViewRef,
) -> El {
    let open = b.signal(false);
    let thread = thread.to_owned();
    let reference = reference.clone();
    let title = reference
        .note
        .clone()
        .unwrap_or_else(|| format!("View {}", reference.view_id));
    popover(
        &format!("message-view-ref-{seq}-{index}"),
        open.into(),
        Placement::ABOVE.fit(true),
        button(title, Size::Sm, ButtonVariant::Ghost).align_self(AlignItems::End),
        move |b| {
            let preview = match &reference.evidence {
                octoii_core::view::ViewEvidence::Text { snippet } => markdown(b, snippet),
                octoii_core::view::ViewEvidence::Snapshot { media_type, .. } => {
                    text(format!("Snapshot · {media_type}"))
                }
            };
            col()
                .max_w(320.0)
                .max_h(240.0)
                .overflow_y(Overflow::Scroll)
                .gap(5.0)
                .child(preview)
                .child(view_chip(app, &thread, &reference.view_id))
        },
    )
}

pub(crate) fn keyed_by<K: PartialEq + 'static>(
    name: &'static str,
    mut key: impl FnMut(&mut ReadCx<'_>) -> K + 'static,
    mut build: impl FnMut(&mut BuildCx<'_>, &K) -> El + 'static,
) -> View {
    #[derive(PartialEq)]
    struct Branch<K>(&'static str, K);

    impl<K> std::fmt::Display for Branch<K> {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.0)
        }
    }

    keyed(
        move |r| Branch(name, key(r)),
        move |b, branch| build(b, &branch.1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: serde_json::json!({}),
        }
    }

    #[test]
    fn script_results_update_the_original_collapsible_batch() {
        let mut events = Arc::new(BTreeMap::from([
            (
                3,
                Arc::new(ThreadEvent::ToolCall(tool("script", "execute"))),
            ),
            (
                4,
                Arc::new(ThreadEvent::ScriptToolCall {
                    outer_call_id: "script".into(),
                    call: tool("child", "read"),
                }),
            ),
            (5, Arc::new(ThreadEvent::ToolCall(tool("next", "read")))),
        ]));
        let initial = history(&events);
        assert_eq!(initial.len(), 1);
        Arc::make_mut(&mut events).insert(
            6,
            Arc::new(ThreadEvent::ScriptToolResult {
                outer_call_id: "script".into(),
                call_id: "child".into(),
                output: serde_json::json!("missing file"),
                is_error: true,
            }),
        );
        let settled = history(&events);
        assert_eq!(settled.len(), 1);
        assert_eq!(initial[0].0, settled[0].0);
        let TimelineRow::Work(calls) = &settled[0].1 else {
            panic!("expected work row")
        };
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].children[0].key, 4);
        assert!(call_failed(&calls[0]));
        assert!(!call_failed(&calls[1]));
    }

    #[test]
    fn card_directives_in_code_remain_literal() {
        let source = "Use `:view{id=part}` or open :view{id=part}.\n\n::view{id=whole}";
        let mut doc = Doc::new(false);
        doc.update(source);
        let cards = doc
            .blocks()
            .iter()
            .flat_map(|block| {
                let Kind::Paragraph(inline) = &block.kind else {
                    return Vec::new();
                };
                paragraph_cards(&source[block.source.clone()], inline)
            })
            .map(|(_, card)| card)
            .collect::<Vec<_>>();
        assert_eq!(
            cards,
            [
                CardRef::InlineView("part".into()),
                CardRef::BlockView("whole".into())
            ]
        );
    }
}
