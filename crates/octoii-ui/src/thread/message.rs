//! Prompt and reply rows, turn actions, notices and live tool status.

use std::sync::Arc;

use octoii_ui_core::{MessagePreview, live::ThreadLiveHub};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::chip;
use octara_markdown::{DocumentStore, ParseOptions, markdown, markdown_block};
use octoii_core::{
    agent::{AgentPhase, MessagePart, ThreadEvent},
    llm::InputContent,
};

use super::{
    cards,
    work::{self, Entry, EventRow, TimelineRow, work_label},
};
use crate::{
    App,
    design::{
        disclosure::{disclosure_branch, disclosure_row},
        keyed_by,
        popups::{ContextMenuAction, attach_context_menu},
        tokens::{SPACE_1, SPACE_2, SPACE_3, SPACE_4},
        workbench::telemetry,
    },
    prose::{copy_to_clipboard, selection_context_actions, strip_internal_directives},
    selection::{ReplyItem, ReplySource},
};

pub(super) fn entry(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &Arc<str>,
    key: &super::viewport::BlockKey,
    source: RowSignal<TimelineRow>,
) -> El {
    let item = match key.0.entry {
        Entry::History(seq) => ReplyItem::Event(seq),
        Entry::Assistant(id) => ReplyItem::Assistant(id),
        Entry::LiveTools | Entry::Footer => unreachable!("viewport-owned row"),
    };
    if key.1 > 0 {
        let is_last = move |r: &mut ReadCx<'_>| {
            r.try_with(source, |row| {
                matches!(row, TimelineRow::Markdown { last: true, .. })
            })
            .unwrap_or(false)
        };
        let sequence = move |r: &mut ReadCx<'_>| {
            r.try_with(source, |row| match row {
                TimelineRow::Markdown { sequence, .. } => *sequence,
                _ => None,
            })
            .flatten()
        };
        let thread_id = thread.clone();
        let reply = reply_block(b, thread, item, key.1, source).style_with(move |r, style| {
            let gap = if is_last(r) {
                r.get(app.appearance.prose_theme).turn_gap
            } else {
                SPACE_2
            };
            style.pb(gap)
        });
        let menu_id = match item {
            ReplyItem::Event(seq) => format!("assistant-menu-{seq}-{}", key.1),
            ReplyItem::Assistant(id) => format!("assistant-menu-live-{}-{}", id.0, key.1),
        };
        return attach_context_menu(b, menu_id, "Reply actions", reply, move |w, items| {
            let mut actions = selection_context_actions(app, items);
            if actions.is_empty()
                && let Some(text) = w.read(|r| {
                    let seq = sequence(r)?;
                    let thread = app.data.thread(r, &thread_id)?;
                    let ThreadEvent::AssistantTurn(reply) = thread.events.get(&seq)?.as_ref()
                    else {
                        return None;
                    };
                    Some(strip_internal_directives(&reply.text))
                })
                && !text.is_empty()
            {
                let plain = text.clone();
                actions.push(ContextMenuAction::new("copy-plain", "Copy", move |w| {
                    copy_to_clipboard(w, app, plain.clone());
                }));
                actions.push(ContextMenuAction::new(
                    "copy-markdown",
                    "Copy as Markdown",
                    move |w| {
                        copy_to_clipboard(w, app, text.clone());
                    },
                ));
            }
            actions
        });
    }
    if matches!(item, ReplyItem::Assistant(_))
        || b.read(|r| {
            r.try_with(source, |row| matches!(row, TimelineRow::Thought { .. }))
                .unwrap_or(false)
        })
    {
        return thought(b, item, source);
    }
    match &key.0.entry {
        Entry::History(seq) => {
            let thread = Arc::clone(thread);
            let seq = *seq;
            #[derive(Clone, PartialEq)]
            enum Content {
                Event(EventRow),
                Work,
            }
            col()
                .test_id(format!("thread-row-{seq}"))
                .w(rel(1.0))
                .min_w(0.0)
                .pb(SPACE_4)
                .child(keyed_by(
                    "timeline-entry",
                    move |r| {
                        r.try_with(source, |row| match row {
                            TimelineRow::Event(event) => Some(Content::Event(event.clone())),
                            TimelineRow::Work(_) => Some(Content::Work),
                            _ => None,
                        })
                        .flatten()
                    },
                    move |b, content| match content {
                        Some(Content::Event(event)) => event_view(b, app, &thread, seq, event),
                        Some(Content::Work) => work::work(b, app, &thread, seq, source),
                        _ => el(),
                    },
                ))
        }
        _ => unreachable!("assistant and viewport rows are handled separately"),
    }
}

pub(super) fn reply_block(
    b: &mut BuildCx<'_>,
    thread: &Arc<str>,
    item: ReplyItem,
    part: usize,
    source: RowSignal<TimelineRow>,
) -> El {
    b.provide(ReplySource {
        thread: thread.clone(),
        item,
    });
    let sequence = move |r: &mut ReadCx<'_>| {
        r.try_with(source, |row| match row {
            TimelineRow::Markdown { sequence, .. } => *sequence,
            _ => None,
        })
        .flatten()
    };
    // Octara applies paint-time text reveal to the unfinished cached block.
    let mut block = markdown_block(b, move |r| {
        r.try_with(source, |row| match row {
            TimelineRow::Markdown { block, .. } => Some(block.resolve().clone()),
            _ => None,
        })
        .flatten()
    });
    if part == 1 {
        block = block.test_id(move |r: &mut ReadCx<'_>| -> Arc<str> {
            sequence(r).map_or_else(
                || "live-message".into(),
                |seq| format!("assistant-message-{seq}").into(),
            )
        });
    }
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .test_id(move |r: &mut ReadCx<'_>| -> Arc<str> {
            match (sequence(r), part) {
                (Some(seq), 1) => format!("thread-row-{seq}").into(),
                (Some(seq), _) => format!("thread-block-{seq}-{part}").into(),
                (None, 1) => "live-text".into(),
                (None, _) => format!("live-block-{}", part - 1).into(),
            }
        })
        .child(block)
}

fn thought(b: &mut BuildCx<'_>, item: ReplyItem, source: RowSignal<TimelineRow>) -> El {
    let open = b.signal(false);
    let id = match item {
        ReplyItem::Event(seq) => format!("reasoning-{seq}"),
        ReplyItem::Assistant(id) => format!("reasoning-item-{}", id.0),
    };
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .pb(SPACE_4)
        .test_id(move |r: &mut ReadCx<'_>| -> Arc<str> {
            r.try_with(source, |row| match row {
                TimelineRow::Thought {
                    sequence: Some(seq),
                    has_text: true,
                    ..
                } => format!("thread-thought-{seq}").into(),
                TimelineRow::Thought {
                    sequence: Some(seq),
                    ..
                } => format!("thread-row-{seq}").into(),
                _ => "thread-live".into(),
            })
            .unwrap_or_else(|| "thread-live".into())
        })
        .child(disclosure_row(
            b,
            &id,
            open.into(),
            work_label(
                icons::BRAIN,
                ColorToken::TextMuted,
                move |r: &mut ReadCx<'_>| {
                    if r.try_with(source, |row| {
                        matches!(
                            row,
                            TimelineRow::Thought {
                                sequence: Some(_),
                                ..
                            }
                        )
                    })
                    .unwrap_or(false)
                    {
                        "Thought"
                    } else {
                        "Thinking"
                    }
                },
            ),
            move |b| {
                disclosure_branch(
                    markdown(b, move |r: &mut ReadCx<'_>| {
                        r.try_with(source, |row| match row {
                            TimelineRow::Thought { text, .. } => text.to_string(),
                            _ => String::new(),
                        })
                        .unwrap_or_default()
                    })
                    .text_color(ColorToken::TextMuted),
                )
            },
        ))
}

fn event_view(b: &mut BuildCx<'_>, app: App, thread: &Arc<str>, seq: u64, event: &EventRow) -> El {
    match event.0.as_ref() {
        ThreadEvent::UserMessage { parts, .. } => {
            let prompt = parts
                .iter()
                .filter_map(|part| match part {
                    MessagePart::Content(InputContent::InputText { text }) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            let copy_text = strip_internal_directives(&prompt);
            let thread_id = thread.to_string();
            let selected_thread = thread_id.clone();
            let bubble = user_message(app)
                .test_id(format!("user-message-{seq}"))
                .children(parts.iter().enumerate().map(|(index, part)| {
                    match part {
                        MessagePart::Content(content @ InputContent::InputText { .. }) => {
                            user_content(b, content)
                        }
                        MessagePart::Content(content) => user_content(b, content)
                            .test_id(format!("message-attachment-{seq}-{index}")),
                        MessagePart::ViewRef(reference) => {
                            cards::reference_chip(b, app, thread, seq, index, reference)
                        }
                    }
                }));
            let bubble = attach_context_menu(
                b,
                format!("user-message-menu-{seq}"),
                "Message actions",
                bubble,
                move |w, items| {
                    let mut actions = selection_context_actions(app, items);
                    if actions.is_empty() && !copy_text.is_empty() {
                        let plain = copy_text.clone();
                        let markdown = copy_text.clone();
                        actions.push(ContextMenuAction::new("copy-plain", "Copy", move |w| {
                            copy_to_clipboard(w, app, plain.clone());
                        }));
                        actions.push(ContextMenuAction::new(
                            "copy-markdown",
                            "Copy as Markdown",
                            move |w| {
                                copy_to_clipboard(w, app, markdown.clone());
                            },
                        ));
                    }
                    let can_rewind = w.read(|r| {
                        app.data.thread(r, &selected_thread).is_some_and(|state| {
                            matches!(state.phase, AgentPhase::Idle | AgentPhase::Dormant)
                                && state.pending_approval.is_none()
                        })
                    });
                    let rewind_thread = thread_id.clone();
                    let rewind_prompt = prompt.clone();
                    actions.push(
                        ContextMenuAction::new("rewind-conversation", "Rewind", move |w| {
                            app.rewind_conversation(w, &rewind_thread, seq, rewind_prompt.clone());
                        })
                        .disabled(!can_rewind),
                    );
                    let fork_thread = thread_id.clone();
                    let fork_prompt = copy_text.clone();
                    actions.push(ContextMenuAction::new("fork-thread", "Fork", move |w| {
                        let workspace = w.read(|r| {
                            app.data
                                .workspace(r, &fork_thread)
                                .map(|workspace| workspace.id)
                        });
                        match workspace {
                            Some(id) => app.begin_new_in(w, id),
                            None => {
                                app.begin_new(w);
                                w.set(app.composer.workspace, None);
                            }
                        }
                        if !fork_prompt.is_empty() {
                            w.set(app.composer.new_thread.text, fork_prompt.clone());
                        }
                    }));
                    actions
                },
            );
            col()
                .w(rel(1.0))
                .min_w(0.0)
                .align(AlignItems::End)
                .child(bubble)
        }
        ThreadEvent::HarnessActivity(activity) => row().child(
            text(activity.summary())
                .text_wrap(TextWrap::Words)
                .text_color(ColorToken::TextMuted),
        ),
        ThreadEvent::TurnFailed { summary } | ThreadEvent::InterruptNotice { summary, .. } => row()
            .w(rel(1.0))
            .min_w(0.0)
            .gap(SPACE_2)
            .pl(SPACE_3)
            .py(SPACE_1)
            .align(AlignItems::Start)
            .child(
                el().w(2.0)
                    .h(16.0)
                    .mt(2.0)
                    .shrink(0.0)
                    .rounded(1.0)
                    .bg(ColorToken::Danger)
                    .a11y_hidden(),
            )
            .child(
                text(summary)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(13.0)
                    .text_wrap(TextWrap::Words)
                    .text_color(ColorToken::Danger),
            ),
        ThreadEvent::TurnCancelled => row()
            .align(AlignItems::Center)
            .gap(SPACE_2)
            .text_color(ColorToken::TextMuted)
            .child(icon(icons::CIRCLE_MINUS.into()).size(13.0).a11y_hidden())
            .child(text("Stopped").text_size(12.5)),
        ThreadEvent::CheckpointReverted { turn_id, .. } => {
            text(format!("Restored checkpoint before turn {turn_id}"))
                .text_size(12.5)
                .text_color(ColorToken::TextMuted)
        }
        ThreadEvent::CompactionRecap { summary, .. } => {
            let open = b.signal(false);
            let summary = summary.clone();
            disclosure_row(
                b,
                &format!("context-recap-{seq}"),
                open.into(),
                work_label(icons::LAYERS, ColorToken::TextMuted, "Context compacted"),
                move |b| disclosure_branch(markdown(b, &summary)),
            )
        }
        ThreadEvent::ApprovalResolved(resolution) => {
            resolution.answer().map_or_else(el, |answer| {
                text(answer)
                    .text_size(13.0)
                    .text_color(ColorToken::TextMuted)
            })
        }
        _ => el(),
    }
}

fn user_message(app: App) -> El {
    col()
        .min_w(0.0)
        .max_w(rel(0.72))
        .gap(SPACE_1)
        .rounded(8.0)
        .py(10.0)
        .px(14.0)
        .border(1.0)
        .border_color(ColorToken::Text.alpha(0.06))
        .style_with(move |r, style| {
            let prose = r.get(app.appearance.prose_theme);
            let bg: ColorValue = if r.get(app.appearance.theme.window_transparency()) {
                ColorToken::Text.alpha(0.05)
            } else {
                ColorToken::Surface.into()
            };
            style
                .bg(bg)
                .text_size(prose.user_size)
                .line_height(LineHeight::Relative(prose.user_line_height))
        })
}

fn user_content(b: &mut BuildCx<'_>, content: &InputContent) -> El {
    match content {
        InputContent::InputText { text: source } => markdown(b, source).min_w(0.0),
        content => chip(attachment_name(content))
            .align_self(AlignItems::Start)
            .build(b),
    }
}

pub(super) fn optimistic(b: &mut BuildCx<'_>, app: App, preview: &MessagePreview) -> El {
    let id = preview.id;
    provisional(
        b,
        app,
        &preview.parts,
        &preview.files,
        format!("optimistic-user-message-{id}"),
        text("Sending…").test_id(format!("message-sending-{id}")),
    )
}

pub(super) fn inbox(b: &mut BuildCx<'_>, app: App, parts: &[MessagePart], status: &str) -> El {
    provisional(
        b,
        app,
        parts,
        &[],
        "inbox-user-message".to_owned(),
        text(status).test_id("message-waiting-for-host"),
    )
}

fn provisional(
    b: &mut BuildCx<'_>,
    app: App,
    parts: &[MessagePart],
    files: &[String],
    id: String,
    status: El,
) -> El {
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .align(AlignItems::End)
        .pb(SPACE_4)
        .child(
            user_message(app)
                .test_id(id)
                .children(parts.iter().map(|part| {
                    match part {
                        MessagePart::Content(content) => user_content(b, content),
                        MessagePart::ViewRef(reference) => chip(
                            reference
                                .note
                                .clone()
                                .unwrap_or_else(|| format!("View {}", reference.view_id)),
                        )
                        .align_self(AlignItems::Start)
                        .build(b),
                    }
                }))
                .children(
                    files
                        .iter()
                        .map(|name| chip(name.as_str()).align_self(AlignItems::Start)),
                )
                .child(
                    status
                        .align_self(AlignItems::Start)
                        .role(Role::Status)
                        .live(Live::Polite)
                        .text_size(11.5)
                        .text_color(ColorToken::TextMuted),
                ),
        )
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

pub(super) fn copy_text(row: &TimelineRow) -> VirtualRowText {
    if let TimelineRow::Markdown { block, .. } = row {
        let block = block.resolve();
        let text = block.row_text();
        return VirtualRowText {
            plain: strip_internal_directives(&text.text),
            markdown: Some(strip_internal_directives(block.source_segment())),
        };
    }
    let mut markdown = None;
    let plain = match row {
        TimelineRow::Event(row) => match row.0.as_ref() {
            ThreadEvent::UserMessage { parts, .. } => {
                let text = |part: &MessagePart| match part {
                    MessagePart::Content(InputContent::InputText { text }) => text.clone(),
                    MessagePart::Content(content) => attachment_name(content),
                    MessagePart::ViewRef(reference) => reference.view_id.clone(),
                };
                markdown = Some(parts.iter().map(text).collect::<Vec<_>>().join("\n"));
                parts
                    .iter()
                    .map(|part| match part {
                        MessagePart::Content(InputContent::InputText { text }) => {
                            markdown_copy(text)
                        }
                        _ => text(part),
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            ThreadEvent::TurnFailed { summary } | ThreadEvent::InterruptNotice { summary, .. } => {
                summary.clone()
            }
            ThreadEvent::TurnCancelled => "Stopped".into(),
            ThreadEvent::CompactionRecap { .. } => "Context compacted".into(),
            ThreadEvent::CheckpointReverted { turn_id, .. } => {
                format!("Restored checkpoint before turn {turn_id}")
            }
            ThreadEvent::ApprovalResolved(resolution) => {
                resolution.answer().unwrap_or_default().to_owned()
            }
            _ => String::new(),
        },
        TimelineRow::Work(calls) => work::stretch_title(&calls.0),
        TimelineRow::Thought {
            sequence: Some(_), ..
        } => "Thought".to_owned(),
        TimelineRow::Thought { .. } => "Thinking".to_owned(),
        _ => String::new(),
    };
    VirtualRowText { plain, markdown }
}

fn markdown_copy(source: &str) -> String {
    let mut document = DocumentStore::new(false, ParseOptions::default());
    document.update(source);
    document.row_text().text
}

pub(super) fn live_tools(b: &mut BuildCx<'_>, live: ThreadLiveHub) -> El {
    let open = super::viewport::anchored_disclosure(b);
    col()
        .test_id("thread-live-tools")
        .w(rel(1.0))
        .pb(SPACE_4)
        .min_w(0.0)
        .child(disclosure_row(
            b,
            "live-tool-run",
            open,
            work_label(
                icons::TERMINAL,
                ColorToken::TextMuted,
                move |r: &mut ReadCx<'_>| {
                    let count = r.len(live.tools);
                    if count == 1 {
                        "1 tool call running".to_owned()
                    } else {
                        format!("{count} tool calls running")
                    }
                },
            ),
            move |_| {
                disclosure_branch(each(live.tools, move |_, id, status| {
                    telemetry(move |r: &mut ReadCx<'_>| r.try_get(status).unwrap_or_default())
                        .test_id(format!("live-call-{id}"))
                        .min_w(0.0)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                        .text_size(12.5)
                        .text_color(ColorToken::TextMuted)
                }))
            },
        ))
}
