//! Ordered follow-ups and their inline editor.

use std::sync::Arc;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{icon_button, text_field};
use octoii_core::{
    agent::{MessagePart, QueuedMessage, QueuedMessageId},
    llm::InputContent,
};

use crate::{
    App,
    bridge::SharedThread,
    design::{controls::surface_control, tokens::RADIUS_MD},
    theme::WELL,
};

#[derive(Clone)]
struct Queue {
    thread: String,
    entries: Arc<Vec<QueuedMessage>>,
}

impl PartialEq for Queue {
    fn eq(&self, other: &Self) -> bool {
        self.thread == other.thread && Arc::ptr_eq(&self.entries, &other.entries)
    }
}

pub(super) fn strip(b: &mut BuildCx<'_>, app: App, projection: ReadSignal<SharedThread>) -> View {
    let queue = b.memo(move |r| {
        let thread = r.get(app.layout.current)?;
        let entries = r.with(projection, |p| {
            p.0.as_ref().map(|p| p.queued_messages.clone())
        })?;
        Some(Queue { thread, entries })
    });
    let rows = b.derive_list(move |r| {
        r.with(queue, |queue| {
            queue
                .iter()
                .flat_map(|queue| {
                    queue
                        .entries
                        .iter()
                        .map(|entry| (key(entry.id), (queue.thread.clone(), entry.clone())))
                })
                .collect()
        })
    });
    let editing = b.signal(None::<String>);
    show(
        move |r| r.len(rows) > 0,
        move |_| {
            col()
                .test_id("composer-queued")
                .px(10.0)
                .py(6.0)
                .gap(4.0)
                .rounded(RADIUS_MD)
                .border(1.0)
                .border_color(ColorToken::Border.alpha(0.45))
                .bg(ColorToken::Background.mix(WELL, 0.72).with_alpha(1.0))
                .text_color(ColorToken::TextMuted)
                .text_size(12.0)
                .child(
                    row()
                        .gap(6.0)
                        .align(AlignItems::Center)
                        .child(icon(icons::LIST_PLUS.into()).size(12.0).a11y_hidden())
                        .child(
                            text(move |r: &mut ReadCx<'_>| format!("Queued · {}", r.len(rows)))
                                .text_weight(500),
                        ),
                )
                .child(
                    col()
                        .max_h(144.0)
                        .overflow_y(Overflow::Scroll)
                        .child(each(rows, move |b, id, row| {
                            queued_row(b, app, id, row, editing)
                        })),
                )
        },
    )
}

fn key(id: QueuedMessageId) -> String {
    format!("{:032x}", u128::from_be_bytes(id.0))
}

fn message_text(message: &QueuedMessage) -> String {
    message
        .message
        .parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Content(InputContent::InputText { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn queued_row(
    b: &mut BuildCx<'_>,
    app: App,
    key: &str,
    entry: RowSignal<(String, QueuedMessage)>,
    editing: Signal<Option<String>>,
) -> El {
    let key = key.to_owned();
    let row_key = key.clone();
    let is_editing = b.memo(move |r| r.with(editing, |active| active.as_ref() == Some(&row_key)));
    let draft = b.signal(String::new());
    let busy = b.signal(false);
    let id = format!("queued-editor-{key}");
    let begin_key = key.clone();
    let submit =
        move |w: &mut WriteCx<'_>| {
            let Some((thread, message)) = w.try_get(entry) else {
                return;
            };
            let text = w.get(draft);
            if text.trim().is_empty()
                && message.message.parts.iter().all(|part| {
                    matches!(part, MessagePart::Content(InputContent::InputText { .. }))
                })
            {
                return;
            }
            apply(
                w,
                app,
                busy,
                thread,
                QueueAction::Edit(message.id, text),
                move |w| w.set(editing, None),
            );
        };
    row()
        .test_id(format!("composer-queued-{key}"))
        .min_w(0.0)
        .w(rel(1.0))
        .gap(4.0)
        .align(AlignItems::Center)
        .child(show(
            move |r| !r.get(is_editing),
            move |_| {
                text(move |r: &mut ReadCx<'_>| {
                    let text = r
                        .try_with(entry, |(_, message)| message_text(message))
                        .unwrap_or_default();
                    if text.is_empty() {
                        "Attachments".to_owned()
                    } else {
                        text
                    }
                })
                .grow(1.0)
                .min_w(0.0)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis)
            },
        ))
        .child(show(
            move |r| r.get(is_editing),
            move |_| {
                surface_control(text_field(draft.into()).build())
                    .id(id.clone())
                    .test_id(id.clone())
                    .label("Edit queued message")
                    .autofocus()
                    .grow(1.0)
                    .min_w(0.0)
                    .on_submit(submit)
                    .on_key(move |w, key| {
                        if key.key != Key::Escape {
                            return false;
                        }
                        w.set(editing, None);
                        true
                    })
            },
        ))
        .child(show(
            move |r| r.get(is_editing),
            move |_| {
                icon_button(icons::CHECK)
                    .label("Save queued message")
                    .build()
                    .test_id("queue-edit-save")
                    .size(23.0)
                    .disabled(busy)
                    .preserve_focus_on_press()
                    .on_press(submit)
            },
        ))
        .child(show(
            move |r| !r.get(is_editing),
            move |_| {
                let key = begin_key.clone();
                row()
                    .shrink(0.0)
                    .child(
                        icon_button(icons::CORNER_UP_RIGHT)
                            .label("Steer with this message")
                            .build()
                            .test_id("queue-promote")
                            .size(23.0)
                            .disabled(busy)
                            .on_press(move |w| {
                                if let Some((thread, message)) = w.try_get(entry) {
                                    apply(
                                        w,
                                        app,
                                        busy,
                                        thread,
                                        QueueAction::Promote(message.id),
                                        |_| {},
                                    );
                                }
                            }),
                    )
                    .child(
                        icon_button(icons::PENCIL)
                            .label("Edit queued message")
                            .build()
                            .test_id("queue-edit")
                            .size(23.0)
                            .disabled(busy)
                            .on_press(move |w| {
                                if let Some((_, message)) = w.try_get(entry) {
                                    w.set(draft, message_text(&message));
                                    w.set(editing, Some(key.clone()));
                                }
                            }),
                    )
                    .child(
                        icon_button(icons::X)
                            .label("Cancel queued message")
                            .build()
                            .test_id("queue-cancel")
                            .size(23.0)
                            .disabled(busy)
                            .on_press(move |w| {
                                if let Some((thread, message)) = w.try_get(entry) {
                                    apply(
                                        w,
                                        app,
                                        busy,
                                        thread,
                                        QueueAction::Cancel(message.id),
                                        |_| {},
                                    );
                                }
                            }),
                    )
            },
        ))
}

enum QueueAction {
    Edit(QueuedMessageId, String),
    Promote(QueuedMessageId),
    Cancel(QueuedMessageId),
}

fn apply(
    w: &mut WriteCx<'_>,
    app: App,
    busy: Signal<bool>,
    thread: String,
    action: QueueAction,
    done: impl FnOnce(&mut WriteCx<'_>) + 'static,
) {
    if w.get(busy) {
        return;
    }
    w.set(busy, true);
    let runtime = app.runtime(w);
    w.spawn_in(w.scope(), "Update queued message", move |task| async move {
        let result = match action {
            QueueAction::Edit(id, text) => runtime.edit_queued_message(&thread, id, text).await,
            QueueAction::Promote(id) => runtime.promote_queued_message(&thread, id).await,
            QueueAction::Cancel(id) => runtime.cancel_queued_message(&thread, id).await,
        };
        task.write(|w| {
            w.set(busy, false);
            match result {
                Ok(()) => done(w),
                Err(error) => app.report(w, error),
            }
        });
    });
}
