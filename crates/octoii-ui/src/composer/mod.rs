//! Conversation dock and new-thread composer.

mod attachments;
mod carets;
mod controls;
mod toolbar;
mod utility;

pub use carets::EditorSelections;
mod queue;

use std::sync::Arc;

use octara::prelude::*;
use octara_markdown::{MarkdownComposer, TriggerConfig};
use octoii_core::{
    agent::{AgentPhase, MessagePart, ThreadEvent},
    llm::InputContent,
};

use octoii_ui_views::panel::{PanelState, active_context};

use crate::{
    App,
    approval::{question_open, review_request},
    bridge::SharedThread,
    design::{
        keyed_by,
        tokens::{COMPOSER_MIN_HEIGHT, READING_WIDTH},
    },
};

use self::{
    attachments::{
        attach_button, attach_dropped, attach_pasted, completion_editor, draft_chips,
        new_file_chips,
    },
    controls::project_picker,
};

pub(crate) fn dock(b: &mut BuildCx<'_>, app: App, projection: ReadSignal<SharedThread>) -> El {
    let active_index = b.signal(0_usize);
    let asking = question_open(b, app);
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .align(AlignItems::Center)
        .shrink(0.0)
        .px(sp(6.0))
        .pt(sp(1.0))
        .pb(sp(4.0))
        .child(
            col()
                .test_id("thread-dock")
                .w(rel(1.0))
                .min_w(0.0)
                .max_w(READING_WIDTH)
                .child(keyed_by(
                    "approval-dock",
                    move |r| {
                        let focused = r.get(app.layout.current)?;
                        let mut queue: Vec<(String, String, String)> = Vec::new();
                        if let Some(req) = r.with(projection, |p| {
                            p.0.as_ref().and_then(|t| t.pending_approval.clone())
                        }) {
                            let title = r
                                .with_row(app.data.summaries, &focused, |row| {
                                    row.map(|s| s.title.clone())
                                })
                                .unwrap_or_default();
                            queue.push((focused.clone(), req.id, title));
                        }
                        let mut children: Vec<_> = r.with(app.data.catalog, |catalog| {
                            catalog
                                .threads
                                .values()
                                .filter(|s| s.lineage.parent_thread() == Some(focused.as_str()))
                                .cloned()
                                .collect()
                        });
                        children.sort_by_key(|s| s.updated_hlc);
                        for child in children {
                            if let Some(req) = app
                                .data
                                .thread(r, &child.id)
                                .and_then(|t| t.pending_approval.clone())
                            {
                                queue.push((child.id, req.id, child.title));
                            }
                        }
                        if queue.is_empty() {
                            return None;
                        }
                        let total = queue.len();
                        let index = r.get(active_index).min(total - 1);
                        let (thread, request_id, owner_title) = queue.swap_remove(index);
                        Some((thread, request_id, owner_title, index, total))
                    },
                    move |b, item| {
                        let Some((thread, request_id, owner_title, index, total)) = item.clone()
                        else {
                            return el();
                        };
                        let pager = (total > 1).then(|| {
                            let prev_idx = if index == 0 { total - 1 } else { index - 1 };
                            let next_idx = (index + 1) % total;
                            row()
                                .test_id("action-dock-pager")
                                .align(AlignItems::Center)
                                .justify(JustifyContent::SpaceBetween)
                                .pb(sp(1.0))
                                .child(
                                    text(format!(
                                        "{} / {} · {}",
                                        index + 1,
                                        total,
                                        if owner_title.is_empty() {
                                            "Thread"
                                        } else {
                                            owner_title.as_str()
                                        }
                                    ))
                                    .text_xs()
                                    .text_color(ColorToken::TextMuted),
                                )
                                .child(
                                    row()
                                        .gap(4.0)
                                        .child(
                                            octara_kit::button("Prev")
                                                .sm()
                                                .variant(octara_kit::ButtonVariant::Ghost)
                                                .test_id("action-dock-prev")
                                                .on_press(move |w| w.set(active_index, prev_idx)),
                                        )
                                        .child(
                                            octara_kit::button("Next")
                                                .sm()
                                                .variant(octara_kit::ButtonVariant::Ghost)
                                                .test_id("action-dock-next")
                                                .on_press(move |w| w.set(active_index, next_idx)),
                                        ),
                                )
                        });
                        col().pb(sp(1.0)).children(pager).child(review_request(
                            b,
                            app,
                            &thread,
                            &request_id,
                        ))
                    },
                ))
                .child(show(
                    move |r| !r.get(asking),
                    move |b| composer(b, app, projection),
                )),
        )
}

#[derive(Clone)]
enum Target {
    New,
    Thread(String),
}

impl Target {
    fn send(&self, w: &mut WriteCx<'_>, app: App, panel: PanelState, action: SendAction) {
        match self {
            Self::New => app.send_new(w),
            Self::Thread(thread) => {
                let view = w.read(|r| active_context(r, &app, panel, thread));
                match action {
                    SendAction::Send => app.submit(w, thread, view),
                    SendAction::Queue => app.queue(w, thread, view),
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum SendAction {
    Send,
    Queue,
}

#[derive(Clone, Copy)]
enum Draft {
    New,
    Selected {
        projection: ReadSignal<SharedThread>,
    },
}

impl Draft {
    fn target(self, w: &mut WriteCx<'_>, app: App) -> Option<Target> {
        match self {
            Self::New => Some(Target::New),
            Self::Selected { .. } => w.get(app.layout.current).map(Target::Thread),
        }
    }
}

pub(crate) fn new_thread(b: &mut BuildCx<'_>, app: App) -> El {
    let projects = project_picker(b, app);
    col()
        .test_id("new-thread-page")
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .overflow_y(Overflow::Scroll)
        .justify(JustifyContent::Center)
        .align(AlignItems::Center)
        .px(sp(6.0))
        .py(sp(6.0))
        .child(
            col()
                .w(rel(1.0))
                .pb(88.0)
                .max_w(READING_WIDTH)
                .gap(sp(3.0))
                .child(row().justify(JustifyContent::Start).child(projects))
                .child(
                    col()
                        .gap(sp(1.5))
                        .child(compose_box(b, app, Draft::New))
                        .child(
                            row()
                                .align(AlignItems::Center)
                                .px_0()
                                .gap(5.0)
                                .h(utility::BELT_HEIGHT)
                                .child(show(
                                    move |r| r.get(app.composer.new_thread.sending),
                                    |_| {
                                        text("Starting thread…")
                                            .test_id("new-thread-sending")
                                            .role(Role::Status)
                                            .live(Live::Polite)
                                            .text_color(ColorToken::TextMuted)
                                            .text_xs()
                                    },
                                ))
                                .child(spacer().grow(1.0))
                                .child(utility::belt_settings(
                                    b,
                                    app,
                                    app.composer.new_thread.model,
                                    app.composer.new_thread.mode,
                                    None,
                                )),
                        ),
                ),
        )
}

fn composer(b: &mut BuildCx<'_>, app: App, projection: ReadSignal<SharedThread>) -> El {
    col()
        .gap(sp(1.5))
        .child(queue::strip(b, app, projection))
        .child(compose_box(b, app, Draft::Selected { projection }))
        .child(utility::belt(b, app, projection))
}

fn compose_box(b: &mut BuildCx<'_>, app: App, draft: Draft) -> El {
    let panel = PanelState::from_context(b);
    let (text, model) = match draft {
        Draft::New => (app.composer.new_thread.text, app.composer.new_thread.model),
        Draft::Selected { .. } => (app.composer.text, app.composer.model),
    };
    let running = b.memo(move |r| {
        let Draft::Selected { projection, .. } = draft else {
            return false;
        };
        r.with(projection, |projection| {
            projection.0.as_ref().is_some_and(|thread| {
                matches!(
                    thread.phase,
                    AgentPhase::RunningLlm | AgentPhase::RunningTools
                )
            })
        })
    });
    let has_content = b.memo(move |r| match draft {
        Draft::New => {
            r.with(text, |draft| !draft.trim().is_empty())
                || r.with(app.composer.new_thread.files, |files| !files.is_empty())
        }
        Draft::Selected { .. } => r
            .get(app.layout.current)
            .is_some_and(|thread| has_draft(r, app, &thread)),
    });
    let can_send = b.memo(move |r| {
        r.get(has_content)
            && r.with(model, |model| !model.trim().is_empty())
            && !r.get(app.composer.saving_effort)
            && match draft {
                Draft::New => !r.get(app.composer.new_thread.sending),
                Draft::Selected { projection, .. } => {
                    r.get(app.layout.current)
                        .is_some_and(|thread| !app.composer.preparing(r, &thread))
                        && r.with(projection, |projection| {
                            projection.0.as_ref().is_some_and(|state| {
                                state.meta.is_some() && state.pending_approval.is_none()
                            })
                        })
                }
            }
    });
    let chips = match draft {
        Draft::New => new_file_chips(app),
        Draft::Selected { .. } => draft_chips(b, app),
    };
    let recall = b.signal(None::<usize>);
    if let Draft::Selected { .. } = draft {
        b.watch(
            move |r| r.get(app.layout.current),
            move |w, _, _| {
                w.set_if_changed(recall, None);
            },
        );
    }
    let controls = EditorControls {
        draft: text.into(),
        recall,
        running,
        can_send,
    };
    let editor = match draft {
        Draft::New => editor(b, app, Target::New, None, controls).into_view(),
        Draft::Selected { projection } => keyed(
            move |r| r.get(app.layout.current).unwrap_or_default(),
            move |b, thread| {
                b.provide(carets::DraftThread(Arc::from(thread.as_str())));
                editor(
                    b,
                    app,
                    Target::Thread(thread.clone()),
                    Some(projection),
                    controls,
                )
            },
        ),
    };
    editor_surface()
        .on_file_drop(move |w, files| {
            if let Some(target) = draft.target(w, app) {
                attach_dropped(w, app, &target, files);
            }
        })
        .child(chips)
        .child(
            row()
                .w(rel(1.0))
                .min_w(0.0)
                .align(AlignItems::End)
                .gap_1()
                .child(attach_button(b, app, draft))
                .child(editor)
                .child(toolbar::inline_controls(b, app, draft, controls, panel)),
        )
}

#[ui]
fn editor_surface() -> El {
    col()
        .test_id("composer-card")
        .rounded_lg()
        .border(0.0)
        .bg(ColorToken::SurfaceElevated)
        .focus_within(|style| style.bg(ColorToken::SurfaceElevated))
        .min_h(COMPOSER_MIN_HEIGHT)
        .px_2()
        .py(5.0)
        .gap_1()
}

#[derive(Clone, Copy)]
struct EditorControls {
    draft: Binding<String>,
    recall: Signal<Option<usize>>,
    running: ReadSignal<bool>,
    can_send: ReadSignal<bool>,
}

fn editor(
    b: &mut BuildCx<'_>,
    app: App,
    target: Target,
    projection: Option<ReadSignal<SharedThread>>,
    controls: EditorControls,
) -> TextInput {
    let EditorControls {
        draft,
        recall,
        running,
        can_send,
    } = controls;
    let composer =
        MarkdownComposer::bind_with_triggers(b, draft, ['@', '/'].map(TriggerConfig::new));
    let panel = PanelState::from_context(b);
    let composing = b.signal(false);
    let inline_question = projection.map(|_| question_open(b, app));
    let editor_target = target.clone();
    let key_target = target.clone();
    let paste_target = target.clone();
    let editor = textarea()
        .test_id("composer")
        .label("Message")
        .placeholder(move |r: &mut ReadCx<'_>| {
            std::sync::Arc::<str>::from(match (r.get(running), projection.is_some()) {
                (true, _) => "Send a follow-up…",
                (false, true) => "Ask anything. @ to mention",
                _ => "Ask anything",
            })
        })
        .grow(1.0)
        .basis(0.0)
        .min_w(0.0)
        .px(4.0)
        .py(4.0)
        .text_size(13.5)
        .line_height(LineHeight::Len(px(20.0)))
        .rows(1, 6)
        .style_with(move |r, style| {
            if inline_question.is_some_and(|open| r.get(open)) {
                style.max_h(3.0 * 20.0 + 8.0)
            } else {
                style
            }
        })
        .observe_composition(composing)
        .disabled(move |r: &mut ReadCx<'_>| {
            projection.is_none() && r.get(app.composer.new_thread.sending)
        })
        .submit_on_enter()
        .on_paste(move |w, event| attach_pasted(w, app, &paste_target, event))
        .on_input(move |w, _| {
            w.set_if_changed(recall, None);
        })
        .on_submit(move |w| {
            if !w.get(composing) && w.get(can_send) {
                w.set_if_changed(recall, None);
                editor_target.send(w, app, panel, SendAction::Send);
            }
        })
        .on_key(move |w, key| {
            if w.get(composing) {
                return false;
            }
            if key.modifiers.is_empty() && matches!(key.key, Key::Up | Key::Down) {
                return projection.is_some_and(|projection| {
                    recall_message(w, projection, draft, recall, key.key)
                });
            }
            if key.key != Key::Enter || !matches!(key.modifiers, Modifiers::META | Modifiers::CTRL)
            {
                return false;
            }
            if !key.repeat && w.get(can_send) {
                w.set_if_changed(recall, None);
                let action = if w.get(running) {
                    SendAction::Queue
                } else {
                    SendAction::Send
                };
                key_target.send(w, app, panel, action);
            }
            true
        });

    // The native completion handler runs before the editor's history and submit handlers.
    completion_editor(b, app, target, composer, editor)
}

fn recall_message(
    w: &mut WriteCx<'_>,
    projection: ReadSignal<SharedThread>,
    draft: Binding<String>,
    recalled: Signal<Option<usize>>,
    key: Key,
) -> bool {
    let index = match (key, w.get(recalled)) {
        (Key::Up, None) if w.with(draft, |draft| draft.is_empty()) => 0,
        (Key::Up, Some(index)) => index + 1,
        (Key::Down, Some(0)) => {
            w.set(recalled, None);
            w.set(draft, String::new());
            return true;
        }
        (Key::Down, Some(index)) => index - 1,
        _ => return false,
    };
    let message = w.with(projection, |projection| {
        projection
            .0
            .as_ref()?
            .events
            .values()
            .rev()
            .filter_map(|event| {
                let ThreadEvent::UserMessage { parts, .. } = event.as_ref() else {
                    return None;
                };
                let body = parts
                    .iter()
                    .filter_map(|part| match part {
                        MessagePart::Content(InputContent::InputText { text }) => {
                            Some(text.as_str())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (!body.is_empty()).then_some(body)
            })
            .nth(index)
    });
    if let Some(message) = message {
        w.set(recalled, Some(index));
        w.set(draft, message);
        return true;
    }
    false
}

fn has_draft(r: &mut ReadCx<'_>, app: App, thread: &str) -> bool {
    r.with(app.composer.text, |draft| !draft.trim().is_empty())
        || r.with(app.composer.references, |refs| {
            refs.get(thread).is_some_and(|refs| !refs.is_empty())
        })
        || r.with(app.composer.attachments, |files| {
            files.get(thread).is_some_and(|files| !files.is_empty())
        })
}
