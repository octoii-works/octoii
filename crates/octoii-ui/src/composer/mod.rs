//! Conversation dock and new-thread composer.

mod attachments;
mod controls;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::icon_button;
use octoii_core::{
    agent::{AgentPhase, MessagePart, ThreadEvent},
    llm::InputContent,
};

use crate::{
    App,
    approval::ask_dock,
    bridge::SharedThread,
    design::{
        keyed_by,
        tokens::{
            COMPOSER_MAX_WIDTH, CONTROL_SM, NEW_THREAD_MAX_WIDTH, RADIUS_COMPOSER, SPACE_1,
            SPACE_2, SPACE_3, SPACE_4, SPACE_6,
        },
    },
    theme::{ThemeVariant, WELL, mix},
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
        .pt(SPACE_1)
        .pb(SPACE_4)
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
    fn fields(&self, app: App) -> (Signal<String>, Signal<String>) {
        match self {
            Self::New => (app.composer.new_thread.text, app.composer.new_thread.model),
            Self::Thread(_) => (app.composer.text, app.composer.model),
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
    let mode = mode_picker(b, app, app.composer.new_thread.mode);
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
                        .child(compose_box(b, app, Target::New, None))
                        .child(
                            row()
                                .align(AlignItems::Center)
                                .px(SPACE_1)
                                .min_h(22.0)
                                .child(spacer().grow(1.0))
                                .child(mode),
                        ),
                ),
        )
}

fn composer(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let mode = mode_picker(b, app, app.composer.mode);
    col()
        .gap(SPACE_1 + 2.0)
        .child(queued_strip(b, app, thread, projection))
        .child(compose_box(
            b,
            app,
            Target::Thread(thread.to_owned()),
            Some(projection),
        ))
        .child(
            row()
                .align(AlignItems::Center)
                .min_w(0.0)
                .min_h(22.0)
                .px(SPACE_1)
                .gap(SPACE_2)
                .child(environment(b, app, thread))
                .child(spacer().grow(1.0).min_w(0.0))
                .child(mode),
        )
}

fn compose_box(
    b: &mut BuildCx<'_>,
    app: App,
    target: Target,
    projection: Option<ReadSignal<SharedThread>>,
) -> El {
    let (draft, model) = target.fields(app);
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
    col()
        .test_id("composer-card")
        .min_w(0.0)
        .min_h(88.0)
        .pl(14.0)
        .pr(SPACE_3)
        .pt(11.0)
        .pb(9.0)
        .gap(SPACE_2)
        .rounded(RADIUS_COMPOSER)
        .border(1.0)
        .style_with(move |r, style| {
            let system = r.get(app.appearance.system);
            let dark = r.with(app.appearance.theme, |theme| {
                theme.active(system).variant == ThemeVariant::Dark
            });
            let bg = app.color(r, if dark { WELL } else { ColorToken::Surface });
            let border =
                app.color(r, ColorToken::Border)
                    .multiply_alpha(if dark { 0.55 } else { 0.72 });
            let shadow = BoxShadow::new(
                0.0,
                if dark { 4.0 } else { 2.0 },
                Color::new([0.0, 0.0, 0.0, if dark { 0.22 } else { 0.05 }]),
            )
            .blur_radius(if dark { 18.0 } else { 12.0 })
            .spread_radius(if dark { -4.0 } else { -2.0 });
            style.bg(bg).border_color(border).shadow(vec![shadow])
        })
        .when(State::FOCUS_WITHIN, |style| {
            style.border_color(ColorToken::BorderStrong)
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
                .px(2.0)
                .py(2.0)
                .text_size(14.0)
                .line_height(LineHeight::Relative(1.5))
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
                .gap(SPACE_1)
                .mt(Length::Auto)
                .child(attach)
                .child(
                    el().w(1.0)
                        .h(14.0)
                        .mx(2.0)
                        .shrink(0.0)
                        .bg(move |r: &mut ReadCx<'_>| {
                            app.color(r, ColorToken::Border).multiply_alpha(0.45)
                        })
                        .a11y_hidden(),
                )
                .child(model_picker)
                .child(effort)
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
                                .size(CONTROL_SM)
                                .shrink(0.0)
                                .rounded(Radius::Full)
                                .style_with(move |r, style| {
                                    style
                                        .bg(app.color(r, ColorToken::Text))
                                        .text_color(app.color(r, ColorToken::Surface))
                                        .style(StyleProp::ColorMotion(app.control_motion(r)))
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
                            .size(CONTROL_SM)
                            .shrink(0.0)
                            .rounded(Radius::Full)
                            .style_with(move |r, p| {
                                let (bg, fg) = if r.get(can_send) {
                                    (
                                        app.color(r, ColorToken::Accent),
                                        app.color(r, ColorToken::AccentText),
                                    )
                                } else {
                                    let surface = app.color(r, WELL);
                                    let ink = app.color(r, ColorToken::Text);
                                    (
                                        mix(surface, ink, 0.055),
                                        app.color(r, ColorToken::TextMuted).multiply_alpha(0.6),
                                    )
                                };
                                p.bg(bg)
                                    .text_color(fg)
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
