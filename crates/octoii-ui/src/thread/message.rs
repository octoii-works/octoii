//! Message timeline rows: user bubbles, assistant turns, notices, and live streaming.

use std::{collections::BTreeMap, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    chip,
    markdown::{Doc, ParseOptions},
};
use octoii_core::{
    agent::{MessagePart, ThreadEvent},
    llm::InputContent,
    view::CardRef,
};

use super::{
    cards,
    work::{self, EventRow, TimelineRow, work_label},
};
use crate::{
    App,
    bridge::SharedThread,
    design::{
        disclosure::{disclosure_branch, disclosure_row},
        keyed_by,
        surface::themed_color,
        tokens::{RADIUS_LG, SPACE_1, SPACE_2, SPACE_3, SPACE_4},
    },
    prose,
    theme::WELL,
};

pub(super) fn entry(app: App, thread: &str, seq: u64, source: RowSignal<u64, TimelineRow>) -> El {
    #[derive(Clone, PartialEq)]
    enum Content {
        Event(EventRow),
        Work,
    }

    let thread = thread.to_owned();
    let selection = source.clone();
    col()
        .test_id(format!("thread-row-{seq}"))
        .w(rel(1.0))
        .min_w(0.0)
        .pb(SPACE_4)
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
                Some(Content::Work) => work::work(b, app, &thread, seq, source.clone()),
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
            .max_w(rel(0.74))
            .pt(SPACE_2)
            .gap(SPACE_1)
            .children(parts.iter().enumerate().map(|(index, part)| {
                match part {
                    MessagePart::Content(InputContent::InputText { text: source }) => {
                        cards::message_prose(b, app, thread, source)
                            .bg(themed_color(app, WELL))
                            .rounded(RADIUS_LG)
                            .px(14.0)
                            .py(SPACE_2)
                    }
                    MessagePart::Content(content) => chip(attachment_name(content))
                        .test_id(format!("message-attachment-{seq}-{index}"))
                        .align_self(AlignItems::End),
                    MessagePart::ViewRef(reference) => {
                        cards::reference_chip(b, app, thread, seq, index, reference)
                    }
                }
            })),
        ThreadEvent::AssistantTurn(reply) => {
            let mut body = col()
                .w(rel(1.0))
                .gap(SPACE_2)
                .min_w(0.0)
                .test_id(format!("assistant-message-{seq}"));
            if let Some(reasoning) = reply.reasoning.as_ref().filter(|text| !text.is_empty()) {
                let reasoning = reasoning.clone();
                let thread = thread.to_owned();
                let open = b.signal(false);
                body = body.child(disclosure_row(
                    b,
                    app,
                    &format!("reasoning-{seq}"),
                    open.into(),
                    work_label(app, icons::BRAIN, ColorToken::TextMuted, "Thought"),
                    move |b| {
                        disclosure_branch(
                            app,
                            cards::message_prose(b, app, &thread, &reasoning)
                                .text_color(themed_color(app, ColorToken::TextMuted)),
                        )
                    },
                ));
            }
            if !reply.text.is_empty() {
                body = body.child(cards::message_prose(b, app, thread, &reply.text));
            }
            body
        }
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
                    .bg(themed_color(app, ColorToken::Danger))
                    .a11y_hidden(),
            )
            .child(
                text(summary)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(13.0)
                    .text_wrap(TextWrap::Words)
                    .text_color(themed_color(app, ColorToken::Danger)),
            ),
        ThreadEvent::TurnCancelled => row()
            .align(AlignItems::Center)
            .gap(SPACE_2)
            .text_color(themed_color(app, ColorToken::TextMuted))
            .child(icon(icons::CIRCLE_MINUS.into()).size(13.0).a11y_hidden())
            .child(text("Stopped").text_size(12.5)),
        ThreadEvent::CompactionRecap { summary, .. } => {
            let open = b.signal(false);
            let summary = summary.clone();
            let thread = thread.to_owned();
            disclosure_row(
                b,
                app,
                &format!("context-recap-{seq}"),
                open.into(),
                work_label(
                    app,
                    icons::LAYERS,
                    ColorToken::TextMuted,
                    "Context compacted",
                ),
                move |b| disclosure_branch(app, prose::render(b, app, &thread, &summary)),
            )
        }
        ThreadEvent::ApprovalResolved(resolution) => {
            resolution.answer.as_ref().map_or_else(el, |answer| {
                text(answer)
                    .text_size(13.0)
                    .text_color(themed_color(app, ColorToken::TextMuted))
            })
        }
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

pub(super) fn copy_text(row: &TimelineRow) -> String {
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
        TimelineRow::Work(calls) => work::stretch_title(&calls.0),
    }
}

fn markdown_copy(source: &str) -> String {
    let mut doc = Doc::new(false, ParseOptions::default());
    doc.update(source);
    doc.row_text().text
}

pub(super) fn live(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let text_buffer = b.text_buffer(String::new());
    let reasoning = b.text_buffer(String::new());
    b.watch(
        move |r| {
            r.with(projection, |thread| {
                let live = &thread.0.as_ref()?.live;
                Some((live.text_revision, live.text.len(), live.reasoning.len()))
            })
        },
        move |w, next, previous| {
            let previous = previous.copied().flatten().filter(|(revision, _, _)| {
                next.is_some_and(|(current, _, _)| *revision == current)
            });
            let thread = w.get(projection).0;
            let (next_text, next_reasoning) = thread.as_ref().map_or(("", ""), |thread| {
                (thread.live.text.as_str(), thread.live.reasoning.as_str())
            });
            sync_stream_buffer(w, text_buffer, next_text, previous.map(|(_, len, _)| len));
            sync_stream_buffer(
                w,
                reasoning,
                next_reasoning,
                previous.map(|(_, _, len)| len),
            );
        },
    );
    let live_tools = live_tools(b, projection);
    let reasoning_thread = thread.to_owned();
    col()
        .test_id("thread-live")
        .w(rel(1.0))
        .pb(SPACE_4)
        .gap(SPACE_2)
        .min_w(0.0)
        .child(show(
            move |r| r.with_text(reasoning, |reasoning| !reasoning.is_empty()),
            move |b| {
                let thread = reasoning_thread.clone();
                let open = b.signal(false);
                disclosure_row(
                    b,
                    app,
                    "live-reasoning",
                    open.into(),
                    work_label(app, icons::BRAIN, ColorToken::Accent, "Thinking"),
                    move |b| {
                        disclosure_branch(
                            app,
                            prose::render(b, app, &thread, reasoning)
                                .text_color(themed_color(app, ColorToken::TextMuted)),
                        )
                    },
                )
            },
        ))
        .child(each(live_tools, move |_, id, status| {
            row()
                .test_id(format!("live-call-{id}"))
                .min_h(24.0)
                .min_w(0.0)
                .align(AlignItems::Center)
                .gap(SPACE_2)
                .child(
                    el().size(6.0)
                        .shrink(0.0)
                        .rounded(Radius::Full)
                        .bg(themed_color(app, ColorToken::Accent))
                        .a11y_hidden(),
                )
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        status.with(r, |status| status.cloned().unwrap_or_default())
                    })
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis)
                    .text_size(12.5)
                    .text_color(themed_color(app, ColorToken::TextMuted)),
                )
        }))
        .child(prose::render(b, app, thread, text_buffer).test_id("live-text"))
}

fn live_tools(
    b: &mut BuildCx<'_>,
    projection: ReadSignal<SharedThread>,
) -> StateList<String, String> {
    struct Tools(Arc<BTreeMap<String, String>>);
    impl PartialEq for Tools {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }
    }
    let rows = b.list();
    b.watch(
        move |r| {
            r.with(projection, |thread| {
                thread
                    .0
                    .as_ref()
                    .map(|thread| Tools(thread.live.tools.clone()))
            })
        },
        move |w, next, previous| {
            let next = next.as_ref().map(|tools| &tools.0);
            let previous = previous.and_then(Option::as_ref).map(|tools| &tools.0);
            if let Some(previous) = previous {
                for key in previous
                    .keys()
                    .filter(|key| next.is_none_or(|next| !next.contains_key(*key)))
                {
                    w.remove_row(rows, key);
                }
            }
            if let Some(next) = next {
                for (index, (key, status)) in next.iter().enumerate() {
                    match previous.and_then(|previous| previous.get(key)) {
                        None => w.insert_row(rows, index, key.clone(), status.clone()),
                        Some(old) if old != status => {
                            w.update_row(rows, key, |row| row.clone_from(status))
                        }
                        Some(_) => {}
                    }
                }
            }
        },
    );
    rows
}

/// A live projection appends within a text revision. A new revision may already
/// contain text from a coalesced update, so replace the whole buffer only then.
fn sync_stream_buffer(
    w: &mut WriteCx<'_>,
    buffer: TextBuffer,
    next: &str,
    previous_end: Option<usize>,
) {
    if let Some(end) = previous_end {
        w.append_text(buffer, &next[end..]);
        return;
    }
    let old_len = w.with_text(buffer, str::len);
    let _ = w.splice_text(
        buffer,
        TextBufferEdit::Splice {
            range: 0..old_len,
            insert: next.to_owned(),
        },
    );
}
