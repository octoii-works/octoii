//! Conversation dock and new-thread composer.

mod attachments;
mod controls;
mod queue;

use std::sync::Arc;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::icon_button;
use octara_markdown::{MarkdownComposer, TriggerConfig};
use octoii_core::{
    agent::{AgentPhase, MessagePart, ThreadEvent},
    llm::InputContent,
};

use octoii_ui_views::panel::{PanelState, active_context};

use crate::{
    App,
    approval::ask_dock,
    bridge::SharedThread,
    design::{
        keyed_by,
        surface::floating_dock_card,
        tokens::{
            COMPOSER_MAX_WIDTH, CONTROL_SM, NEW_THREAD_MAX_WIDTH, SPACE_1, SPACE_2, SPACE_3,
            SPACE_4, SPACE_6,
        },
    },
    theme::WELL,
    thread::{ThreadSessions, thread_selected},
};

use self::{
    attachments::{
        attach_button, attach_dropped, attach_pasted, completion_editor, draft_chips,
        new_file_chips,
    },
    controls::{effort_picker, environment, mode_picker, model_picker, project_picker},
};

pub(crate) fn dock(app: App, projection: ReadSignal<SharedThread>, sessions: ThreadSessions) -> El {
    col()
        .test_id("thread-dock")
        .w(rel(1.0))
        .style_with(move |r, style| style.max_w(app.reading_width(r, COMPOSER_MAX_WIDTH)))
        .align_self(AlignItems::Center)
        .shrink(0.0)
        .px(SPACE_6)
        .pt(SPACE_1)
        .pb(SPACE_4)
        .child(scoped(move |b| {
            composer(b, app, projection, sessions).style_with(move |r, style| {
                let asking = r.with(projection, |thread| {
                    thread
                        .0
                        .as_ref()
                        .is_some_and(|thread| thread.pending_approval.is_some())
                });
                style.display(if asking { Display::None } else { Display::Flex })
            })
        }))
        .child(keyed_by(
            "approval-dock",
            move |r| {
                let thread = r.get(app.layout.current)?;
                r.with(projection, |projection| {
                    projection
                        .0
                        .as_ref()?
                        .pending_approval
                        .as_ref()
                        .map(|request| (thread, request.id.clone()))
                })
            },
            move |b, request| {
                if let Some((thread, request_id)) = request {
                    let request = b.read(|r| {
                        r.with(projection, |projection| {
                            projection
                                .0
                                .as_ref()?
                                .pending_approval
                                .as_ref()
                                .filter(|request| request.id == *request_id)
                                .cloned()
                        })
                    });
                    return request.map_or_else(el, |request| ask_dock(b, app, thread, request));
                }
                el()
            },
        ))
}

#[derive(Clone)]
enum Target {
    New,
    Thread(String),
}

impl Target {
    fn send(&self, w: &mut WriteCx<'_>, app: App, panel: PanelState) {
        match self {
            Self::New => app.send_new(w),
            Self::Thread(thread) => {
                let view = w.read(|r| active_context(r, &app, panel, thread));
                app.submit(w, thread, view);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Draft {
    New,
    Selected {
        projection: ReadSignal<SharedThread>,
        sessions: ThreadSessions,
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
    let mode = mode_picker(b, app.composer.new_thread.mode);
    col()
        .test_id("new-thread-page")
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .overflow_y(Overflow::Scroll)
        .justify(JustifyContent::Center)
        .align(AlignItems::Center)
        .px(SPACE_6)
        .py(SPACE_6)
        .child(
            col()
                .w(rel(1.0))
                .pb(64.0)
                .style_with(move |r, style| style.max_w(app.reading_width(r, NEW_THREAD_MAX_WIDTH)))
                .child(
                    col()
                        .align(AlignItems::Center)
                        .gap(SPACE_2)
                        .pb(SPACE_6)
                        .child(
                            text("What should we work on?")
                                .text_size(24.0)
                                .text_weight(500)
                                .text_align(TextAlign::Center),
                        )
                        .child(projects),
                )
                .child(
                    col()
                        .gap(SPACE_1 + 2.0)
                        .child(compose_box(b, app, Draft::New))
                        .child(
                            row()
                                .align(AlignItems::Center)
                                .px(SPACE_1)
                                .min_h(22.0)
                                .child(show(
                                    move |r| r.get(app.composer.new_thread.sending),
                                    |_| {
                                        text("Starting thread…")
                                            .test_id("new-thread-sending")
                                            .role(Role::Status)
                                            .live(Live::Polite)
                                            .text_color(ColorToken::TextMuted)
                                            .text_size(11.5)
                                    },
                                ))
                                .child(spacer().grow(1.0))
                                .child(mode),
                        ),
                ),
        )
}

fn composer(
    b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
    sessions: ThreadSessions,
) -> El {
    let mode = mode_picker(b, app.composer.mode);
    col()
        .gap(SPACE_1 + 2.0)
        .child(queue::strip(b, app, projection))
        .child(compose_box(
            b,
            app,
            Draft::Selected {
                projection,
                sessions,
            },
        ))
        .child(
            row()
                .align(AlignItems::Center)
                .min_w(0.0)
                .min_h(22.0)
                .px(SPACE_1)
                .gap(SPACE_2)
                .child(environment(b, app))
                .child(spacer().grow(1.0).min_w(0.0))
                .child(mode),
        )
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
                            projection
                                .0
                                .as_ref()
                                .is_some_and(|state| state.meta.is_some())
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
        Draft::Selected {
            projection,
            sessions,
        } => each(sessions.threads, move |b, thread, _| {
            let selected = thread_selected(b, app, thread);
            let draft = app.bind_thread_draft(b, thread);
            let inactive_id: Arc<str> = format!("composer/{thread}").into();
            col()
                .min_w(0.0)
                .style_with(move |r, style| {
                    style.display(if r.get(selected) {
                        Display::Flex
                    } else {
                        Display::None
                    })
                })
                .child(
                    editor(
                        b,
                        app,
                        Target::Thread(thread.clone()),
                        Some(projection),
                        EditorControls { draft, ..controls },
                    )
                    .test_id(move |r: &mut ReadCx<'_>| {
                        if r.get(selected) {
                            "composer".into()
                        } else {
                            Arc::clone(&inactive_id)
                        }
                    }),
                )
        }),
    };
    let attach = attach_button(b, app, draft);
    let model_picker = model_picker(b, app, model);
    let effort = effort_picker(b, app, model);
    let reduce_motion = app.appearance.reduce_motion;
    let color_motion = move |r: &mut ReadCx<'_>, style: StylePatch| {
        let curve = if r.get(reduce_motion) {
            Curve::Instant
        } else {
            Spring::SNAP.into()
        };
        style.style(StyleProp::ColorMotion(curve))
    };
    floating_dock_card()
        .test_id("composer-card")
        .min_h(88.0)
        .pl(14.0)
        .pr(SPACE_3)
        .pt(11.0)
        .pb(9.0)
        .gap(SPACE_2)
        .on_file_drop(move |w, files| {
            if let Some(target) = draft.target(w, app) {
                attach_dropped(w, app, &target, files);
            }
        })
        .child(chips)
        .child(editor)
        .child(
            row()
                .align(AlignItems::Center)
                .min_w(0.0)
                .gap(SPACE_1)
                .mt(Length::Auto)
                .child(attach)
                .child(
                    el().w(1.0)
                        .h(14.0)
                        .mx(2.0)
                        .shrink(0.0)
                        .bg(ColorToken::Border.alpha(0.45))
                        .a11y_hidden(),
                )
                .child(model_picker)
                .child(effort)
                .child(spacer().grow(1.0).min_w(0.0))
                .child(keyed_by(
                    "send-action",
                    move |r| {
                        if !r.get(running) {
                            return PrimaryAction::Send;
                        }
                        if !r.get(has_content) {
                            let stopping = r.get(app.layout.current).is_some_and(|thread| {
                                r.with_row(app.composer.stopping, &thread, |row| row.is_some())
                            });
                            return if stopping {
                                PrimaryAction::Stopping
                            } else {
                                PrimaryAction::Stop
                            };
                        }
                        if r.get(app.composer.primary_modifier) {
                            PrimaryAction::Queue
                        } else {
                            PrimaryAction::Steer
                        }
                    },
                    move |_, action| {
                        let (glyph, label, hint) = action.presentation();
                        let mut button = icon_button(glyph, label)
                            .tooltip(hint)
                            .size(CONTROL_SM)
                            .shrink(0.0)
                            .rounded(Radius::Full)
                            .style_with(color_motion)
                            .preserve_focus_on_press();
                        if matches!(action, PrimaryAction::Stop | PrimaryAction::Stopping) {
                            return button
                                .test_id("composer-stop")
                                .bg(ColorToken::Text)
                                .text_color(ColorToken::Surface)
                                .disabled(*action == PrimaryAction::Stopping)
                                .on_press(move |w| {
                                    if let Some(thread) = w.get(app.layout.current) {
                                        app.stop(w, &thread);
                                    }
                                });
                        }
                        let action = *action;
                        button = button
                            .test_id("composer-send")
                            .bg(ColorToken::Accent)
                            .text_color(ColorToken::AccentText)
                            .disabled_style(|style| {
                                style
                                    .bg(WELL.mix(ColorToken::Text, 0.055))
                                    .text_color(ColorToken::TextMuted.alpha(0.6))
                            })
                            .disabled(move |r: &mut ReadCx<'_>| !r.get(can_send));
                        button.on_press(move |w| {
                            if let Some(target) = draft.target(w, app) {
                                w.set_if_changed(recall, None);
                                match target {
                                    Target::Thread(thread) if action == PrimaryAction::Queue => {
                                        let view =
                                            w.read(|r| active_context(r, &app, panel, &thread));
                                        app.queue(w, &thread, view);
                                    }
                                    target => target.send(w, app, panel),
                                }
                            }
                        })
                    },
                )),
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimaryAction {
    Send,
    Steer,
    Queue,
    Stop,
    Stopping,
}

impl PrimaryAction {
    fn presentation(self) -> (icons::LucideIcon, &'static str, &'static str) {
        match self {
            Self::Send => (icons::ARROW_UP, "Send", "Send message"),
            Self::Steer => (
                icons::CORNER_UP_RIGHT,
                "Steer",
                "Steer now · ⌘↵ queues the next turn",
            ),
            Self::Queue => (icons::LIST_PLUS, "Queue", "Queue for the next turn"),
            Self::Stop => (icons::SQUARE, "Stop", "Stop work (⌘.)"),
            Self::Stopping => (icons::SQUARE, "Stopping", "Stopping…"),
        }
    }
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
    let editor_target = target.clone();
    let key_target = target.clone();
    let paste_target = target.clone();
    let editor = textarea()
        .test_id("composer")
        .label("Message")
        .placeholder(move |r: &mut ReadCx<'_>| {
            std::sync::Arc::<str>::from(match (r.get(running), projection.is_some()) {
                (true, _) => "Steer this turn…",
                (false, true) => "Ask anything. @ to mention",
                _ => "Ask anything",
            })
        })
        .w(rel(1.0))
        .min_w(0.0)
        .px(2.0)
        .py(2.0)
        .text_size(14.0)
        .line_height(LineHeight::Relative(1.5))
        .rows(1, 6)
        .disabled(move |r: &mut ReadCx<'_>| {
            projection.is_none() && r.get(app.composer.new_thread.sending)
        })
        .submit_on_enter()
        .on_paste(move |w, event| attach_pasted(w, app, &paste_target, event))
        .on_input(move |w, _| {
            w.set_if_changed(recall, None);
        })
        .on_submit(move |w| {
            if w.get(can_send) {
                w.set_if_changed(recall, None);
                editor_target.send(w, app, panel);
            }
        })
        .on_key(move |w, key| {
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
                match &key_target {
                    Target::Thread(thread) if w.get(running) => {
                        let view = w.read(|r| active_context(r, &app, panel, thread));
                        app.queue(w, thread, view);
                    }
                    _ => key_target.send(w, app, panel),
                }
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
