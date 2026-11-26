//! Conversation dock and new-thread composer.

mod attachments;
mod controls;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::icon_button;
use octoii_core::{
    agent::{AgentPhase, MessagePart, ThreadEvent},
    llm::InputContent,
    permissions::Mode,
};

use crate::{
    App,
    approval::ask_dock,
    bridge::SharedThread,
    design::{
        keyed_by,
        tokens::{
            COMPOSER_MAX_WIDTH, NEW_THREAD_MAX_WIDTH, RADIUS_COMPOSER, SPACE_2, SPACE_3, SPACE_5,
            SPACE_6,
        },
    },
    theme::{ThemeVariant, WELL},
};

use self::{
    attachments::{
        attach_button, attach_dropped, draft_chips, mention_suggestions, new_file_chips,
        queued_strip,
    },
    controls::{effort_picker, environment, mode_picker, model_picker, project_picker},
};

pub(crate) fn dock(app: App, thread: &str, projection: ReadSignal<SharedThread>) -> El {
    let thread = thread.to_owned();
    col()
        .test_id("thread-dock")
        .w(rel(1.0))
        .style_with(move |r, style| style.max_w(app.reading_width(r, COMPOSER_MAX_WIDTH)))
        .align_self(AlignItems::Center)
        .shrink(0.0)
        .px(SPACE_6)
        .pt(SPACE_2)
        .pb(SPACE_5)
        .child(keyed_by(
            "approval-dock",
            move |r| {
                r.with(projection, |projection| {
                    projection
                        .0
                        .as_ref()?
                        .pending_approval
                        .as_ref()
                        .map(|request| request.id.clone())
                })
            },
            move |b, request| {
                if let Some(request_id) = request {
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
                    return request.map_or_else(el, |request| ask_dock(b, app, &thread, request));
                }
                composer(b, app, &thread, projection)
            },
        ))
}

#[derive(Clone)]
enum Target {
    New,
    Thread(String),
}

impl Target {
    fn fields(&self, app: App) -> (Signal<String>, Signal<String>, Signal<Mode>) {
        match self {
            Self::New => (
                app.composer.new_thread.text,
                app.composer.new_thread.model,
                app.composer.new_thread.mode,
            ),
            Self::Thread(_) => (app.composer.text, app.composer.model, app.composer.mode),
        }
    }

    fn send(&self, w: &mut WriteCx<'_>, app: App) {
        match self {
            Self::New => app.send_new(w),
            Self::Thread(thread) => app.submit(w, thread),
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
        .px(SPACE_6)
        .py(SPACE_6)
        .child(
            col()
                .w(rel(1.0))
                .style_with(move |r, style| style.max_w(app.reading_width(r, NEW_THREAD_MAX_WIDTH)))
                .child(
                    col()
                        .align(AlignItems::Center)
                        .gap(SPACE_2)
                        .pb(SPACE_6)
                        .child(
                            text("What should we work on?")
                                .text_size(26.0)
                                .text_weight(450)
                                .text_align(TextAlign::Center),
                        )
                        .child(projects),
                )
                .child(compose_box(b, app, Target::New, None)),
        )
}

fn composer(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    col()
        .gap(4.0)
        .child(queued_strip(b, app, thread, projection))
        .child(compose_box(
            b,
            app,
            Target::Thread(thread.to_owned()),
            Some(projection),
        ))
        .child(environment(b, app, thread))
}

fn compose_box(
    b: &mut BuildCx<'_>,
    app: App,
    target: Target,
    projection: Option<ReadSignal<SharedThread>>,
) -> El {
    let (draft, model, mode) = target.fields(app);
    let recall = b.signal(None::<usize>);
    let running = b.memo(move |r| {
        projection.is_some_and(|projection| {
            r.with(projection, |projection| {
                projection.0.as_ref().is_some_and(|thread| {
                    matches!(
                        thread.phase,
                        AgentPhase::RunningLlm | AgentPhase::RunningTools
                    )
                })
            })
        })
    });
    let has_content = b.memo({
        let target = target.clone();
        move |r| match &target {
            Target::New => {
                r.with(draft, |draft| !draft.trim().is_empty())
                    || r.with(app.composer.new_thread.files, |files| !files.is_empty())
            }
            Target::Thread(thread) => has_draft(r, app, thread),
        }
    });
    let can_send = b.memo(move |r| {
        r.get(has_content)
            && !r.get(model).trim().is_empty()
            && !r.get(app.composer.saving_effort)
            && match projection {
                None => !r.get(app.composer.new_thread.sending),
                Some(projection) => r.with(projection, |projection| {
                    projection
                        .0
                        .as_ref()
                        .is_some_and(|thread| thread.meta.is_some())
                }),
            }
    });
    let (chips, mentions) = match &target {
        Target::New => (new_file_chips(app), el()),
        Target::Thread(thread) => (
            draft_chips(b, app, thread),
            mention_suggestions(b, app, thread),
        ),
    };
    let editor_target = target.clone();
    let key_target = target.clone();
    let drop_target = target.clone();
    let button_target = target.clone();
    let attach = attach_button(b, app, target);
    let model_picker = model_picker(b, app, model);
    let effort = effort_picker(b, app, model);
    let mode = mode_picker(b, app, mode);
    col()
        .test_id("composer-card")
        .min_w(0.0)
        .min_h(104.0)
        .px(14.0)
        .py(SPACE_3)
        .gap(SPACE_2)
        .rounded(RADIUS_COMPOSER)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| {
            app.color(r, ColorToken::Border).multiply_alpha(0.8)
        })
        .bg(move |r: &mut ReadCx<'_>| {
            let system = r.get(app.appearance.system);
            let token = r.with(app.appearance.theme, |theme| {
                match theme.active(system).variant {
                    ThemeVariant::Light => ColorToken::Surface,
                    ThemeVariant::Dark => WELL,
                }
            });
            app.color(r, token)
        })
        .on_file_drop(move |w, files| attach_dropped(w, app, &drop_target, files))
        .child(chips)
        .child(
            textarea()
                .bind_value(draft)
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
                .px(4.0)
                .py(3.0)
                .text_size(14.0)
                .rows(1, 6)
                .disabled(move |r: &mut ReadCx<'_>| {
                    projection.is_none() && r.get(app.composer.new_thread.sending)
                })
                .submit_on_enter()
                .on_input(move |w, _| {
                    w.set_if_changed(recall, None);
                })
                .on_submit(move |w| {
                    if w.get(can_send) {
                        w.set_if_changed(recall, None);
                        editor_target.send(w, app);
                    }
                })
                .on_key(move |w, key| {
                    if key.modifiers.is_empty() && matches!(key.key, Key::Up | Key::Down) {
                        return projection.is_some_and(|projection| {
                            recall_message(w, projection, draft, recall, key.key)
                        });
                    }
                    if key.key != Key::Enter
                        || !matches!(key.modifiers, Modifiers::META | Modifiers::CTRL)
                    {
                        return false;
                    }
                    if !key.repeat && w.get(can_send) {
                        w.set_if_changed(recall, None);
                        match &key_target {
                            Target::Thread(thread) if w.get(running) => app.queue(w, thread),
                            _ => key_target.send(w, app),
                        }
                    }
                    true
                }),
        )
        .child(mentions)
        .child(
            row()
                .align(AlignItems::Center)
                .min_w(0.0)
                .gap(6.0)
                .mt(Length::Auto)
                .child(attach)
                .child(model_picker)
                .child(effort)
                .child(mode)
                .child(spacer().grow(1.0).min_w(0.0))
                .child(keyed_by(
                    "send-action",
                    move |r| (r.get(running), r.get(has_content)),
                    move |_, (running, has_content)| {
                        let target = button_target.clone();
                        if let Target::Thread(id) = &target
                            && *running
                            && !*has_content
                        {
                            let id = id.clone();
                            return icon_button(icons::SQUARE, "Stop")
                                .test_id("composer-stop")
                                .tooltip("Stop work (⌘.)")
                                .size(crate::design::tokens::CONTROL_MD)
                                .shrink(0.0)
                                .rounded(Radius::Full)
                                .style_with(move |r, style| {
                                    style.style(StyleProp::ColorMotion(app.control_motion(r)))
                                })
                                .on_press(move |w| app.stop(w, &id));
                        }
                        icon_button(icons::ARROW_UP, if *running { "Steer" } else { "Send" })
                            .test_id("composer-send")
                            .tooltip(if *running {
                                "Steer now · ⌘↵ queues the next turn"
                            } else {
                                "Send message"
                            })
                            .size(crate::design::tokens::CONTROL_MD)
                            .shrink(0.0)
                            .rounded(Radius::Full)
                            .style_with(move |r, p| {
                                let (bg, fg) = if r.get(can_send) {
                                    (ColorToken::Accent, ColorToken::AccentText)
                                } else {
                                    (ColorToken::SurfacePressed, ColorToken::TextMuted)
                                };
                                p.bg(app.color(r, bg))
                                    .text_color(app.color(r, fg))
                                    .style(StyleProp::ColorMotion(app.control_motion(r)))
                            })
                            .disabled(move |r: &mut ReadCx<'_>| !r.get(can_send))
                            .on_press(move |w| {
                                w.set_if_changed(recall, None);
                                target.send(w, app);
                            })
                    },
                )),
        )
}

fn recall_message(
    w: &mut WriteCx<'_>,
    projection: ReadSignal<SharedThread>,
    draft: Signal<String>,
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
