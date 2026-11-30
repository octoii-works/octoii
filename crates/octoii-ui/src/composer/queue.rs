//! Ordered follow-ups and their inline editor.

use std::{collections::BTreeSet, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{disclosure, icon_button, text_field};
use octoii_core::{
    agent::{MessagePart, QueuedMessage, QueuedMessageId},
    llm::InputContent,
};

use crate::{
    App,
    bridge::SharedThread,
    design::{
        controls::surface_control,
        tokens::{RADIUS_SM, SPACE_1},
        workbench::{ActionGlyph, Border},
    },
    theme::WELL,
};

#[derive(Clone)]
struct Queue {
    thread: String,
    entries: Arc<Vec<QueuedMessage>>,
}

#[derive(Clone, Copy)]
struct QueueEditor {
    scope: ScopeId,
    editing: Signal<Option<String>>,
    draft: Signal<String>,
    busy: Signal<BTreeSet<String>>,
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
    let editor = QueueEditor {
        scope: b.scope(),
        editing: b.signal(None::<String>),
        draft: b.signal(String::new()),
        busy: b.signal(BTreeSet::new()),
    };
    let collapsed = b.signal(BTreeSet::<String>::new());
    let expanded = b.binding(
        move |r| {
            r.get(app.layout.current)
                .is_some_and(|thread| r.with(collapsed, |closed| !closed.contains(&thread)))
        },
        move |w, is_open| {
            if let Some(thread) = w.get(app.layout.current) {
                w.mutate(collapsed, |closed| {
                    if is_open {
                        closed.remove(&thread)
                    } else {
                        closed.insert(thread)
                    }
                });
            }
        },
    );
    show(
        move |r| r.len(rows) > 0,
        move |b| {
            let strip = disclosure(expanded)
                .id("composer-queued")
                .header(text(move |r: &mut ReadCx<'_>| {
                    format!("Queued · {}", r.len(rows))
                }))
                .style_trigger(|p| p.h(24.0).min_h(24.0).px(8.0).text_size(12.0))
                .content(move |_| {
                    col()
                        .max_h(144.0)
                        .px(8.0)
                        .pb(SPACE_1)
                        .overflow_y(Overflow::Scroll)
                        .child(each(rows, move |b, id, row| {
                            queued_row(b, app, id, row, editor)
                        }))
                })
                .build(b);
            Border::Hairline
                .apply(strip)
                .rounded(RADIUS_SM)
                .bg(WELL)
                .text_color(ColorToken::TextMuted)
                .text_size(12.0)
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
    editor: QueueEditor,
) -> El {
    let QueueEditor { editing, draft, .. } = editor;
    let key = key.to_owned();
    let row_key = key.clone();
    let is_editing = b.memo(move |r| r.with(editing, |active| active.as_ref() == Some(&row_key)));
    let row_key = key.clone();
    let busy = b.memo(move |r| r.with(editor.busy, |pending| pending.contains(&row_key)));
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
            apply(w, app, editor, thread, QueueAction::Edit(message.id, text));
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
                                    apply(w, app, editor, thread, QueueAction::Promote(message.id));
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
                        icon_button(ActionGlyph::Close.icon())
                            .label("Cancel queued message")
                            .build()
                            .test_id("queue-cancel")
                            .size(23.0)
                            .disabled(busy)
                            .on_press(move |w| {
                                if let Some((thread, message)) = w.try_get(entry) {
                                    apply(w, app, editor, thread, QueueAction::Cancel(message.id));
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

fn apply(w: &mut WriteCx<'_>, app: App, editor: QueueEditor, thread: String, action: QueueAction) {
    let id = match &action {
        QueueAction::Edit(id, _) | QueueAction::Promote(id) | QueueAction::Cancel(id) => *id,
    };
    let key = key(id);
    if !w.mutate(editor.busy, |pending| pending.insert(key.clone())) {
        return;
    }
    let runtime = app.runtime(w);
    w.spawn_in(
        editor.scope,
        "Update queued message",
        move |task| async move {
            let edited = matches!(action, QueueAction::Edit(..));
            let result = match action {
                QueueAction::Edit(id, text) => runtime.edit_queued_message(&thread, id, text).await,
                QueueAction::Promote(id) => runtime.promote_queued_message(&thread, id).await,
                QueueAction::Cancel(id) => runtime.cancel_queued_message(&thread, id).await,
            };
            task.write(|w| {
                w.mutate(editor.busy, |pending| pending.remove(&key));
                match result {
                    Ok(())
                        if edited
                            && w.with(editor.editing, |active| active.as_ref() == Some(&key)) =>
                    {
                        w.set(editor.editing, None);
                    }
                    Ok(()) => {}
                    Err(error) => app.report(w, error),
                }
            });
        },
    );
}
