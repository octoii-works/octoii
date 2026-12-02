//! Prompt and reply rows, reserved 22 px hover-only turn actions, notices, and live tool status.

use std::sync::Arc;

use octoii_ui_core::{MessagePreview, live::ThreadLiveHub};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::chip;
use octara_markdown::{DocumentStore, ParseOptions, markdown, markdown_block};
use octoii_core::{
    agent::{AgentPhase, MessagePart, PeerExchangeDirection, ThreadEvent},
    llm::InputContent,
};

use super::{
    cards,
    work::{self, Entry, EventRow, TimelineRow},
};
use crate::{
    App,
    design::{
        delegation::{PeerThreadCard, PeerThreadRelation, thread_migration_notice},
        keyed_by,
        menus::{ContextMenuAction, attach_context_menu},
        primitives::IconAction,
        scaffolds::{PaneWidthClass, ReadingWidthContext},
        stream::{HoverActionSlot, HoverSlotAlign, LinearEntry, mono_meta},
        tokens::HOVER_ACTION_HEIGHT,
        transcript::artifact_document_chip,
    },
    prose::{copy_to_clipboard, selection_context_actions, strip_internal_directives},
    selection::{ReplyItem, ReplySource},
};

const ASSISTANT_GROUP: &str = "assistant-turn";
const USER_GROUP: &str = "user-turn";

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
        let copy_thread = thread.clone();
        let retry_thread = thread.clone();
        let fork_thread = thread.clone();
        let meta_thread = thread.clone();

        let hover_slot = show(is_last, move |b| {
            let copy_thread = copy_thread.clone();
            let retry_thread = retry_thread.clone();
            let retry_action_thread = retry_thread.clone();
            let fork_thread = fork_thread.clone();
            let meta_label = b.read(|r| {
                let seq = sequence(r)?;
                let t = app.data.thread(r, &meta_thread)?;
                let ThreadEvent::AssistantTurn(reply) = t
                    .transcript_events(app.data.window_id())
                    .get(&seq)?
                    .as_ref()
                else {
                    return None;
                };
                let mut parts = Vec::new();
                if let Some(model) = reply.model_id.as_deref().filter(|m| !m.is_empty()) {
                    parts.push(model.to_owned());
                }
                if let Some(ms) = reply.duration_ms {
                    let dur = if ms < 1_000 {
                        format!("{ms}ms")
                    } else {
                        format!("{:.1}s", ms as f64 / 1_000.0)
                    };
                    parts.push(dur);
                }
                (!parts.is_empty()).then(|| parts.join(" · "))
            });
            HoverActionSlot::new(
                ASSISTANT_GROUP,
                row()
                    .align(AlignItems::Center)
                    .gap(2.0)
                    .child(
                        IconAction::ghost(icons::COPY, "Copy reply")
                            .size(22.0)
                            .icon_size(13.0)
                            .test_id("assistant-hover-copy")
                            .on_press(move |w| {
                                if let Some(text) = w.read(|r| {
                                    let seq = sequence(r)?;
                                    let t = app.data.thread(r, &copy_thread)?;
                                    let ThreadEvent::AssistantTurn(reply) = t
                                        .transcript_events(app.data.window_id())
                                        .get(&seq)?
                                        .as_ref()
                                    else {
                                        return None;
                                    };
                                    Some(strip_internal_directives(&reply.text))
                                }) {
                                    copy_to_clipboard(w, app, text);
                                }
                            }),
                    )
                    .child(keyed_by(
                        "retry-turn",
                        move |r| {
                            app.data
                                .thread(r, &retry_thread)?
                                .retry_turn_for_reply(app.data.window_id(), sequence(r)?)
                        },
                        {
                            let thread = retry_action_thread;
                            move |_, target| {
                                let Some(turn_id) = *target else {
                                    return el();
                                };
                                let thread = thread.clone();
                                IconAction::ghost(icons::ARROW_CLOCKWISE, "Retry turn")
                                    .size(22.0)
                                    .icon_size(13.0)
                                    .test_id("assistant-hover-retry")
                                    .on_press(move |w| app.retry_turn(w, &thread, turn_id))
                                    .build()
                            }
                        },
                    ))
                    .child(
                        IconAction::ghost(icons::GIT_BRANCH, "Fork thread")
                            .size(22.0)
                            .icon_size(13.0)
                            .test_id("assistant-hover-fork")
                            .on_press(move |w| {
                                let seq = w.read(sequence);
                                app.fork_thread(w, &fork_thread, seq);
                            }),
                    )
                    .children(meta_label.map(|label| mono_meta(label).pl(4.0))),
            )
            .align(HoverSlotAlign::Start)
            .build()
            .pt(8.0)
        });

        let reply = col()
            .w(rel(1.0))
            .min_w(0.0)
            .group(ASSISTANT_GROUP)
            .contain_content()
            .child(reply_block(b, thread, item, key.1, source))
            .child(hover_slot)
            .style_with(move |r, style| {
                let gap = if is_last(r) {
                    (r.get(app.appearance.prose_theme).turn_gap - HOVER_ACTION_HEIGHT).max(4.0)
                } else {
                    r.with(app.appearance.active_theme, |t| t.spacing_step() * 2.0)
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
                .pb(sp(3.0))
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
    let mut block = markdown_block(b, move |r| {
        r.try_with(source, |row| match row {
            TimelineRow::Markdown { block, .. } => Some(block.resolve()),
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
    let open = super::viewport::anchored_disclosure(b);
    let id = match item {
        ReplyItem::Event(seq) => format!("reasoning-{seq}"),
        ReplyItem::Assistant(id) => format!("reasoning-item-{}", id.0),
    };
    let headline = b.read(|r| {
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
    });
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .pb(sp(3.0))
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
        .child(
            LinearEntry::details(headline, open)
                .expandable(open, move |b| {
                    markdown(b, move |r: &mut ReadCx<'_>| {
                        r.try_with(source, |row| match row {
                            TimelineRow::Thought { text, .. } => text.to_string(),
                            _ => String::new(),
                        })
                        .unwrap_or_default()
                    })
                    .text_color(ColorToken::TextMuted)
                })
                .test_id(id),
        )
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
            let hover_copy_text = copy_text.clone();
            let hover_rewind_thread = thread.to_string();
            let hover_rewind_prompt = prompt.clone();
            let thread_id = thread.to_string();
            let selected_thread = thread_id.clone();

            let line_count = prompt.lines().count();
            let collapsible = line_count > 6 || prompt.chars().count() > 480;
            let expanded = b.signal(false);
            let width_ctx = b.context::<ReadingWidthContext>();
            let ratio = b.read(|r| {
                width_ctx
                    .map(|ctx| r.get(ctx.0))
                    .unwrap_or(PaneWidthClass::Wide)
                    .user_bubble_max_ratio()
            });
            let bubble = if collapsible {
                let parts_cloned = parts.clone();
                let thread_cloned = Arc::clone(thread);
                el().child(keyed_by(
                    "collapsible-user-bubble",
                    move |r| r.get(expanded),
                    move |b, &is_expanded| {
                        let content = col()
                            .w(rel(1.0))
                            .min_w(0.0)
                            .gap_1()
                            .style_with(move |r, style| {
                                let prose = r.get(app.appearance.prose_theme);
                                style
                                    .text_size(prose.user_size)
                                    .line_height(LineHeight::Relative(prose.user_line_height))
                            })
                            .children(parts_cloned.iter().enumerate().map(|(index, part)| {
                                match part {
                                    MessagePart::Content(
                                        content @ InputContent::InputText { .. },
                                    ) => user_content(b, content),
                                    MessagePart::Content(content) => user_content(b, content)
                                        .test_id(format!("message-attachment-{seq}-{index}")),
                                    MessagePart::ViewRef(reference) => cards::reference_chip(
                                        b,
                                        app,
                                        &thread_cloned,
                                        seq,
                                        index,
                                        reference,
                                    ),
                                    MessagePart::Quote { label, .. } => {
                                        chip(format!("Quote · {label}")).build(b)
                                    }
                                }
                            }));
                        crate::design::transcript::CollapsibleUserBubble::new(content)
                            .max_width_ratio(ratio)
                            .collapsed(!is_expanded)
                            .hidden_lines_hint(format!("Show all {line_count} lines"))
                            .on_toggle(move |w| w.set(expanded, true))
                            .test_id(format!("user-message-{seq}"))
                            .build()
                    },
                ))
            } else {
                user_message(b, app)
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
                            MessagePart::Quote { label, .. } => {
                                chip(format!("Quote · {label}")).build(b)
                            }
                        }
                    }))
            };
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

            let hover_slot = HoverActionSlot::new(
                USER_GROUP,
                row()
                    .align(AlignItems::Center)
                    .gap(2.0)
                    .child(
                        IconAction::ghost(icons::COPY, "Copy message")
                            .size(22.0)
                            .icon_size(13.0)
                            .test_id(format!("user-hover-copy-{seq}"))
                            .on_press(move |w| {
                                copy_to_clipboard(w, app, hover_copy_text.clone());
                            }),
                    )
                    .child(
                        IconAction::ghost(icons::ARROW_COUNTER_CLOCKWISE, "Rewind & edit")
                            .size(22.0)
                            .icon_size(13.0)
                            .test_id(format!("user-hover-rewind-{seq}"))
                            .on_press(move |w| {
                                app.rewind_conversation(
                                    w,
                                    &hover_rewind_thread,
                                    seq,
                                    hover_rewind_prompt.clone(),
                                );
                            }),
                    ),
            )
            .align(HoverSlotAlign::End)
            .build();

            col()
                .w(rel(1.0))
                .min_w(0.0)
                .group(USER_GROUP)
                .align(AlignItems::End)
                .contain_content()
                .child(bubble)
                .child(hover_slot)
        }
        ThreadEvent::HarnessActivity(activity) => row().child(
            text(activity.summary())
                .text_wrap(TextWrap::Words)
                .text_color(ColorToken::TextMuted),
        ),
        ThreadEvent::TurnFailed { summary } | ThreadEvent::InterruptNotice { summary, .. } => {
            LinearEntry::error(summary.clone())
                .test_id(format!("turn-failed-{seq}"))
                .build()
        }
        ThreadEvent::TurnCancelled => row()
            .align(AlignItems::Center)
            .gap_2()
            .text_color(ColorToken::TextMuted)
            .child(icon(icons::MINUS_CIRCLE.into()).size(13.0).a11y_hidden())
            .child(text("Stopped").text_xs()),
        ThreadEvent::CheckpointReverted { turn_id, .. } => {
            text(format!("Restored checkpoint before turn {turn_id}"))
                .text_xs()
                .text_color(ColorToken::TextMuted)
        }
        ThreadEvent::CompactionRecap { summary, .. } => {
            let open = super::viewport::anchored_disclosure(b);
            let summary = summary.clone();
            LinearEntry::details("Context compacted", open)
                .expandable(open, move |b| markdown(b, &summary))
                .test_id(format!("context-recap-{seq}"))
                .build()
        }
        ThreadEvent::ApprovalResolved(resolution) => {
            resolution.answer().map_or_else(el, |answer| {
                text(answer).text_sm().text_color(ColorToken::TextMuted)
            })
        }
        ThreadEvent::PeerExchange {
            direction,
            peer_thread,
            excerpt,
            artifact_ids,
            diff_stat,
            ..
        } => {
            let relation = match direction {
                PeerExchangeDirection::Sent => PeerThreadRelation::SentTo,
                PeerExchangeDirection::Received => PeerThreadRelation::ReplyFrom,
                PeerExchangeDirection::Forked => PeerThreadRelation::Forked,
                PeerExchangeDirection::MergedBack => PeerThreadRelation::MergedBack,
            };
            let peer_id = peer_thread.clone();
            let (title, context) = b.read(|r| {
                r.with_row(app.data.summaries, &peer_id, |summary| {
                    let title = summary
                        .map(|s| s.title.clone())
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| format!("Thread {}", &peer_id[..peer_id.len().min(8)]));
                    let context = summary
                        .and_then(|s| s.context_label.clone())
                        .unwrap_or_else(|| "Peer thread".to_owned());
                    (title, context)
                })
            });
            let mut card = PeerThreadCard::new(relation, title, context, excerpt.clone());
            if let Some(first_artifact) = artifact_ids.first() {
                let label = if artifact_ids.len() > 1 {
                    format!("{first_artifact} +{}", artifact_ids.len() - 1)
                } else {
                    first_artifact.clone()
                };
                card = card.attachment(label);
            }
            if let Some((added, removed)) = *diff_stat {
                card = card.diff_stat(added, removed);
            }
            let open_peer = peer_id.clone();
            card.on_open(move |w| app.select(w, &open_peer))
                .build()
                .test_id(format!("peer-exchange-{seq}"))
        }
        ThreadEvent::ArtifactUpdated {
            artifact_id,
            title,
            revision,
        } => artifact_document_chip(title.clone(), format!("v{revision}"), None, None)
            .test_id(format!("artifact-updated-{artifact_id}-{seq}")),
        ThreadEvent::DriverHandoffCommitted { from, to } => thread_migration_notice(
            "Driver handoff",
            format!("{:?} → {:?}", from.kind(), to.kind()),
        )
        .test_id(format!("driver-handoff-{seq}")),
        ThreadEvent::WorkspaceMoved { from, to } => thread_migration_notice(
            "Workspace rebound",
            match from {
                Some(prev) => format!("{prev} → {to}"),
                None => to.clone(),
            },
        )
        .test_id(format!("workspace-moved-{seq}")),
        _ => el(),
    }
}

fn user_message(b: &BuildCx<'_>, app: App) -> El {
    let width_ctx = b.context::<ReadingWidthContext>();
    col()
        .min_w(0.0)
        .gap_1()
        .rounded_lg()
        .py(10.0)
        .px(14.0)
        .border(0.0)
        .bg(ColorToken::SurfaceElevated)
        .style_with(move |r, style| {
            let prose = r.get(app.appearance.prose_theme);
            let ratio = width_ctx
                .map(|ctx| r.get(ctx.0))
                .unwrap_or(PaneWidthClass::Wide)
                .user_bubble_max_ratio();
            style
                .max_w(rel(ratio))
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
        .pb(sp(4.0))
        .child(
            user_message(b, app)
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
                        MessagePart::Quote { label, .. } => chip(format!("Quote · {label}"))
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
                        .text_xs()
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
                    MessagePart::Quote { excerpt, .. } => excerpt.clone(),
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
            ThreadEvent::PeerExchange { excerpt, .. } => excerpt.clone(),
            ThreadEvent::ArtifactUpdated {
                title, revision, ..
            } => format!("{title} (v{revision})"),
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

pub(super) fn live_tools(b: &mut BuildCx<'_>, app: App, live: ThreadLiveHub) -> El {
    let open = super::viewport::anchored_disclosure(b);
    let count = b.read(|r| r.len(live.tools));
    let surface_color =
        b.read(|r| r.with(app.appearance.active_theme, |t| t.get(ColorToken::Surface)));
    let headline = if count == 1 {
        "Running 1 tool…".to_owned()
    } else {
        format!("Running {count} tools…")
    };
    col()
        .test_id("thread-live-tools")
        .w(rel(1.0))
        .pb(sp(3.0))
        .min_w(0.0)
        .gap_1()
        .child(
            row()
                .test_id("live-tool-run-trigger")
                .role(Role::Button)
                .focusable()
                .on_press(move |w| w.update(open, |shown| *shown = !*shown))
                .child(crate::design::transcript::WorkingShimmerLine::new(
                    headline,
                    surface_color,
                )),
        )
        .child(show(
            move |r| r.get(open),
            move |_| {
                col().w(rel(1.0)).min_w(0.0).gap(2.0).child(each(
                    live.tools,
                    move |_, id, status| {
                        mono_meta(move |r: &mut ReadCx<'_>| r.try_get(status).unwrap_or_default())
                            .test_id(format!("live-call-{id}"))
                            .min_w(0.0)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis)
                    },
                ))
            },
        ))
}
