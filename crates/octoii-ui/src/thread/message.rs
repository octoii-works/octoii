//! Message timeline rows: user bubbles, assistant turns, notices, and live streaming.

use std::sync::Arc;

use octoii_ui_core::{MessagePreview, live::ThreadLiveHub};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::chip;
use octara_markdown::{
    DocumentStore, ParseOptions, StreamingOptions, markdown, markdown_block, markdown_stream,
};
use octoii_core::{
    agent::{MessagePart, ThreadEvent},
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
        tokens::{RADIUS_LG, SPACE_1, SPACE_2, SPACE_3, SPACE_4},
    },
    theme::WELL,
};

pub(super) fn entry(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &Arc<str>,
    key: &super::viewport::BlockKey,
    source: RowSignal<TimelineRow>,
) -> El {
    match &key.0.entry {
        Entry::History(seq) if key.1 > 0 => {
            let id = if key.1 == 1 {
                format!("thread-row-{seq}")
            } else {
                format!("thread-block-{seq}-{}", key.1)
            };
            let mut block = reply_block(b, thread, Some(*seq), source).pb(SPACE_2);
            if key.1 == 1 {
                block = block.test_id(format!("assistant-message-{seq}"));
            }
            col().w(rel(1.0)).min_w(0.0).test_id(id).child(block)
        }
        Entry::Live(index) => {
            reply_block(b, thread, None, source)
                .pb(SPACE_2)
                .test_id(if *index == 0 {
                    "live-text".into()
                } else {
                    format!("live-block-{index}")
                })
        }
        Entry::History(seq) => {
            let thread = Arc::clone(thread);
            let seq = *seq;
            #[derive(Clone, PartialEq)]
            enum Content {
                Event(EventRow),
                Work,
            }
            let reasoning = b.read(|r| {
                r.try_with(source, |row| matches!(row, TimelineRow::Event(event)
                    if matches!(event.0.as_ref(), ThreadEvent::AssistantTurn(reply) if !reply.text.is_empty())))
                    .unwrap_or(false)
            });
            col()
                .test_id(if reasoning {
                    format!("thread-thought-{seq}")
                } else {
                    format!("thread-row-{seq}")
                })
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
        Entry::LiveStatus | Entry::Footer => unreachable!("viewport-owned row"),
    }
}

fn reply_block(
    b: &mut BuildCx<'_>,
    thread: &Arc<str>,
    sequence: Option<u64>,
    source: RowSignal<TimelineRow>,
) -> El {
    b.provide(crate::selection::ReplySource {
        thread: thread.clone(),
        sequence,
    });
    markdown_block(b, move |r| {
        r.try_with(source, |row| {
            let TimelineRow::Markdown(block) = row else {
                return None;
            };
            Some(block.clone())
        })
        .flatten()
    })
}

fn event_view(b: &mut BuildCx<'_>, app: App, thread: &Arc<str>, seq: u64, event: &EventRow) -> El {
    match event.0.as_ref() {
        ThreadEvent::UserMessage { parts, .. } => user_message()
            .test_id(format!("user-message-{seq}"))
            .children(parts.iter().enumerate().map(|(index, part)| match part {
                MessagePart::Content(content @ InputContent::InputText { .. }) => {
                    user_content(b, content)
                }
                MessagePart::Content(content) => {
                    user_content(b, content).test_id(format!("message-attachment-{seq}-{index}"))
                }
                MessagePart::ViewRef(reference) => {
                    cards::reference_chip(b, app, thread, seq, index, reference)
                }
            })),
        ThreadEvent::AssistantTurn(reply) => {
            let reasoning = reply.reasoning.clone().unwrap_or_default();
            let open = b.signal(false);
            disclosure_row(
                b,
                &format!("reasoning-{seq}"),
                open.into(),
                work_label(icons::BRAIN, ColorToken::TextMuted, "Thought"),
                move |b| {
                    disclosure_branch(markdown(b, &reasoning).text_color(ColorToken::TextMuted))
                },
            )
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
            resolution.answer.as_ref().map_or_else(el, |answer| {
                text(answer)
                    .text_size(13.0)
                    .text_color(ColorToken::TextMuted)
            })
        }
        _ => el(),
    }
}

fn user_message() -> El {
    col()
        .align_self(AlignItems::End)
        .min_w(0.0)
        .max_w(rel(0.74))
        .pt(SPACE_2)
        .gap(SPACE_1)
}

fn user_content(b: &mut BuildCx<'_>, content: &InputContent) -> El {
    match content {
        InputContent::InputText { text: source } => markdown(b, source)
            .bg(WELL)
            .rounded(RADIUS_LG)
            .px(14.0)
            .py(SPACE_2),
        content => chip(attachment_name(content)).align_self(AlignItems::End),
    }
}

pub(super) fn optimistic(b: &mut BuildCx<'_>, preview: &MessagePreview) -> El {
    let id = preview.id;
    provisional(
        b,
        &preview.parts,
        &preview.files,
        format!("optimistic-user-message-{id}"),
        text("Sending…").test_id(format!("message-sending-{id}")),
    )
}

pub(super) fn inbox(b: &mut BuildCx<'_>, parts: &[MessagePart], status: &str) -> El {
    provisional(
        b,
        parts,
        &[],
        "inbox-user-message".to_owned(),
        text(status).test_id("message-waiting-for-host"),
    )
}

fn provisional(
    b: &mut BuildCx<'_>,
    parts: &[MessagePart],
    files: &[String],
    id: String,
    status: El,
) -> El {
    col().min_w(0.0).pb(SPACE_4).child(
        user_message()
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
                    .align_self(AlignItems::End),
                }
            }))
            .children(
                files
                    .iter()
                    .map(|name| chip(name.as_str()).align_self(AlignItems::End)),
            )
            .child(
                status
                    .align_self(AlignItems::End)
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
    if let TimelineRow::Markdown(block) = row {
        let text = block.row_text();
        return VirtualRowText {
            plain: text.text,
            markdown: Some(block.source_segment().to_owned()),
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
            ThreadEvent::AssistantTurn(_) => "Thought".to_owned(),
            ThreadEvent::TurnFailed { summary } | ThreadEvent::InterruptNotice { summary, .. } => {
                summary.clone()
            }
            ThreadEvent::TurnCancelled => "Stopped".into(),
            ThreadEvent::CompactionRecap { .. } => "Context compacted".into(),
            ThreadEvent::CheckpointReverted { turn_id, .. } => {
                format!("Restored checkpoint before turn {turn_id}")
            }
            ThreadEvent::ApprovalResolved(resolution) => {
                resolution.answer.clone().unwrap_or_default()
            }
            _ => String::new(),
        },
        TimelineRow::Work(calls) => work::stretch_title(&calls.0),
        TimelineRow::Markdown(_) | TimelineRow::LiveStatus | TimelineRow::Footer => String::new(),
    };
    VirtualRowText { plain, markdown }
}

fn markdown_copy(source: &str) -> String {
    let mut document = DocumentStore::new(false, ParseOptions::default());
    document.update(source);
    document.row_text().text
}

pub(super) fn live_status(live: ThreadLiveHub) -> El {
    let options = StreamingOptions::default();
    col()
        .test_id("thread-live")
        .w(rel(1.0))
        .pb(SPACE_4)
        .gap(SPACE_2)
        .min_w(0.0)
        .child(show(
            move |r| r.get(live.has_reasoning) && !r.get(live.reasoning_finished),
            move |b| {
                let open = b.signal(false);
                disclosure_row(
                    b,
                    "live-reasoning",
                    open.into(),
                    work_label(icons::BRAIN, ColorToken::Accent, "Thinking"),
                    move |b| {
                        disclosure_branch(
                            markdown_stream(
                                b,
                                live.reasoning_buffer,
                                live.reasoning_finished.read_only(),
                                options,
                            )
                            .text_color(ColorToken::TextMuted),
                        )
                    },
                )
            },
        ))
        .child(each(live.tools, move |_, id, status| {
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
                        .bg(ColorToken::Accent)
                        .a11y_hidden(),
                )
                .child(
                    text(move |r: &mut ReadCx<'_>| r.try_get(status).unwrap_or_default())
                        .min_w(0.0)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                        .text_size(12.5)
                        .text_color(ColorToken::TextMuted),
                )
        }))
}
