//! Message timeline rows: user bubbles, assistant turns, notices, and live streaming.

use std::sync::Arc;

use octoii_ui_core::MessagePreview;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::chip;
use octara_markdown::{DocumentStore, ParseOptions, StreamingOptions, markdown, markdown_stream};
use octoii_core::{
    agent::{MessagePart, ThreadEvent},
    llm::InputContent,
};

use super::{
    cards,
    live::ThreadLiveHub,
    work::{self, EventRow, TimelineRow, work_label},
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

pub(super) fn entry(app: App, thread: &str, seq: u64, source: RowSignal<TimelineRow>) -> El {
    #[derive(Clone, PartialEq)]
    enum Content {
        Event(EventRow),
        Work,
    }

    let thread: Arc<str> = Arc::from(thread);
    col()
        .test_id(format!("thread-row-{seq}"))
        .w(rel(1.0))
        .min_w(0.0)
        .pb(SPACE_4)
        .child(keyed_by(
            "timeline-entry",
            move |r| {
                r.try_with(source, |row| match row {
                    TimelineRow::Event(event) => Content::Event(event.clone()),
                    TimelineRow::Work(_) => Content::Work,
                })
            },
            move |b, content| match content {
                Some(Content::Event(event)) => event_view(b, app, &thread, seq, event),
                Some(Content::Work) => work::work(b, app, &thread, seq, source),
                _ => el(),
            },
        ))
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
            let id = format!("assistant-message-{seq}");
            if reply.reasoning.as_ref().is_none_or(String::is_empty) {
                return assistant_reply(b, thread, seq, &reply.text)
                    .w(rel(1.0))
                    .test_id(id);
            }

            let event = event.0.clone();
            let open = b.signal(false);
            let body = col()
                .w(rel(1.0))
                .gap(SPACE_2)
                .min_w(0.0)
                .test_id(id)
                .child(disclosure_row(
                    b,
                    &format!("reasoning-{seq}"),
                    open.into(),
                    work_label(icons::BRAIN, ColorToken::TextMuted, "Thought"),
                    move |b| {
                        let ThreadEvent::AssistantTurn(reply) = event.as_ref() else {
                            unreachable!("reasoning belongs to an assistant turn");
                        };
                        disclosure_branch(
                            markdown(b, reply.reasoning.as_deref().unwrap_or_default())
                                .text_color(ColorToken::TextMuted),
                        )
                    },
                ));
            if reply.text.is_empty() {
                body
            } else {
                body.child(assistant_reply(b, thread, seq, &reply.text))
            }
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

fn assistant_reply(b: &mut BuildCx<'_>, thread: &Arc<str>, seq: u64, source: &str) -> El {
    b.provide(crate::selection::ReplySource {
        thread: thread.clone(),
        sequence: Some(seq),
    });
    markdown(b, source)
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

pub(super) fn copy_text(row: &TimelineRow) -> String {
    match row {
        TimelineRow::Event(row) => match row.0.as_ref() {
            ThreadEvent::UserMessage { parts, .. } => parts
                .iter()
                .map(|part| match part {
                    MessagePart::Content(InputContent::InputText { text }) => markdown_copy(text),
                    MessagePart::Content(content) => attachment_name(content),
                    MessagePart::ViewRef(reference) => reference.view_id.clone(),
                })
                .collect::<Vec<_>>()
                .join("\n"),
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
    let mut document = DocumentStore::new(false, ParseOptions::default());
    document.update(source);
    document.row_text().text
}

pub(super) fn live(b: &mut BuildCx<'_>, live: ThreadLiveHub, thread: &str) -> El {
    crate::prose::provide_live(b);
    let options = StreamingOptions::default();
    let thread: Arc<str> = Arc::from(thread);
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
        .child(scope("Streaming assistant reply", move |b| {
            b.provide(crate::selection::ReplySource {
                thread: thread.clone(),
                sequence: None,
            });
            markdown_stream(b, live.text_buffer, live.text_finished.read_only(), options)
                .test_id("live-text")
        }))
}
