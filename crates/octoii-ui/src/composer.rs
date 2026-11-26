use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, FileDrop, PickerOptions, Size, button, button_part, choice_row, combobox,
    file_dropzone,
    headless::{Choice, Selection},
    icon_button, popover, removable_chip,
};
use octoii_core::{
    agent::{AgentPhase, MessagePart, ThreadEvent},
    llm::{InputContent, ReasoningEffort},
    permissions::Mode,
    view::CardRef,
};

use crate::{
    App, details,
    shell::DraftFile,
    theme::{ThemeVariant, WELL},
    thread::{SharedThread, keyed_by, workspace},
};

use octoii_runtime::workspace::ATTACHMENT_LIMIT;

pub(crate) fn dock(app: App, thread: &str, projection: ReadSignal<SharedThread>) -> El {
    let thread = thread.to_owned();
    col()
        .test_id("thread-dock")
        .w(rel(1.0))
        .style_with(move |r, style| style.max_w(app.reading_width(r, 812.0)))
        .align_self(AlignItems::Center)
        .shrink(0.0)
        .px(22.0)
        .pt(5.0)
        .pb(16.0)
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
                    return request
                        .map_or_else(el, |request| crate::ask::ask_dock(b, app, &thread, request));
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
            Self::New => (app.new_draft, app.new_model, app.new_mode),
            Self::Thread(_) => (app.draft, app.model, app.mode),
        }
    }

    fn send(&self, w: &mut WriteCx<'_>, app: App) {
        match self {
            Self::New => app.send_new(w),
            Self::Thread(thread) => app.submit(w, thread),
        }
    }

    fn attach(&self, w: &mut WriteCx<'_>, app: App, file: DraftFile) {
        match self {
            Self::New if !w.get(app.sending_new) => {
                w.update(app.new_files, |files| files.push(file))
            }
            Self::New => {}
            Self::Thread(thread) => match file {
                DraftFile::Path(path) => app.attach(w, thread, path),
                DraftFile::Picked(file) => {
                    app.attach_picked(w, thread, std::sync::Arc::unwrap_or_clone(file))
                }
            },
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
        .px(22.0)
        .py(24.0)
        .child(
            col()
                .w(rel(1.0))
                .style_with(move |r, style| style.max_w(app.reading_width(r, 768.0)))
                .child(
                    col()
                        .align(AlignItems::Center)
                        .gap(3.0)
                        .pb(22.0)
                        .child(
                            text("What should we work on?")
                                .text_size(26.0)
                                .text_weight(400)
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
                    || r.with(app.new_files, |files| !files.is_empty())
            }
            Target::Thread(thread) => has_draft(r, app, thread),
        }
    });
    let can_send = b.memo(move |r| {
        r.get(has_content)
            && !r.get(model).trim().is_empty()
            && !r.get(app.saving_effort)
            && match projection {
                None => !r.get(app.sending_new),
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
        .min_h(110.0)
        .p(12.0)
        .gap(0.0)
        .rounded(RadiusToken::Lg)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border))
        .bg(move |r: &mut ReadCx<'_>| {
            let system = r.get(app.system);
            let token = r.with(app.theme, |theme| match theme.active(system).variant {
                ThemeVariant::Light => ColorToken::Surface,
                ThemeVariant::Dark => WELL,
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
                .disabled(move |r: &mut ReadCx<'_>| projection.is_none() && r.get(app.sending_new))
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
                                .size(32.0)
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
                            .size(32.0)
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

fn queued_strip(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let thread = thread.to_owned();
    b.watch(
        move |r| {
            r.with(projection, |projection| {
                projection
                    .0
                    .as_ref()?
                    .events
                    .last_key_value()
                    .map(|(seq, _)| *seq)
            })
        },
        {
            let thread = thread.clone();
            move |w, _, _| app.reconcile_queue(w, &thread)
        },
    );
    let messages = b.memo(move |r| {
        r.with(app.queued, |queued| {
            queued
                .get(&thread)
                .into_iter()
                .flatten()
                .map(|message| message.summary())
                .collect::<Vec<_>>()
        })
    });
    el().child(keyed_by(
        "queued-messages",
        move |r| r.get(messages),
        move |_, messages| {
            if messages.is_empty() {
                return el();
            }
            col()
                .test_id("composer-queued")
                .px(12.0)
                .py(6.0)
                .gap(3.0)
                .rounded(RadiusToken::Md)
                .bg(move |r: &mut ReadCx<'_>| app.color(r, WELL))
                .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                .text_size(12.0)
                .child(
                    row()
                        .gap(6.0)
                        .align(AlignItems::Center)
                        .child(icon(icons::CLOCK.into()).size(13.0).a11y_hidden())
                        .child(text(format!("Queued · {}", messages.len()))),
                )
                .children(messages.iter().take(3).map(|message| {
                    text(message)
                        .pl(19.0)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                }))
        },
    ))
}

fn has_draft(r: &mut ReadCx<'_>, app: App, thread: &str) -> bool {
    r.with(app.draft, |draft| !draft.trim().is_empty())
        || r.with(app.references, |refs| {
            refs.get(thread).is_some_and(|refs| !refs.is_empty())
        })
        || r.with(app.attachments, |files| {
            files.get(thread).is_some_and(|files| !files.is_empty())
        })
}

fn draft_chips(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let refs_thread = thread.to_owned();
    let files_thread = thread.to_owned();
    let refs = b.memo(move |r| {
        r.with(app.references, |refs| {
            refs.get(&refs_thread).cloned().unwrap_or_default()
        })
    });
    let files = b.memo(move |r| {
        r.with(app.attachments, |files| {
            files
                .get(&files_thread)
                .into_iter()
                .flatten()
                .map(|file| (file.name.clone(), file.content.clone()))
                .collect::<Vec<_>>()
        })
    });
    let refs_thread = thread.to_owned();
    let files_thread = thread.to_owned();
    el().child(keyed_by(
        "draft-attachments",
        move |r| (r.get(refs), r.get(files)),
        move |_, (refs, files)| {
            if refs.is_empty() && files.is_empty() {
                return el();
            }
            row()
                .test_id("composer-attachments")
                .wrap(FlexWrap::Wrap)
                .gap(4.0)
                .children(refs.iter().enumerate().map(|(index, reference)| {
                    let label = reference
                        .note
                        .clone()
                        .unwrap_or_else(|| format!("View {}", reference.view_id));
                    let thread = refs_thread.clone();
                    let reference = reference.clone();
                    removable_chip(&label, |remove| {
                        remove
                            .test_id(format!("composer-remove-view-ref-{index}"))
                            .on_press(move |w| {
                                w.update(app.references, |refs| {
                                    if let Some(refs) = refs.get_mut(&thread)
                                        && let Some(index) = refs
                                            .iter()
                                            .position(|candidate| candidate == &reference)
                                    {
                                        refs.remove(index);
                                    }
                                });
                            })
                    })
                    .test_id(format!("composer-view-ref-{index}"))
                    .max_w(rel(1.0))
                }))
                .children(files.iter().enumerate().map(|(index, (name, content))| {
                    let thread = files_thread.clone();
                    let content = content.clone();
                    removable_chip(name, |remove| {
                        remove
                            .test_id(format!("composer-remove-file-{index}"))
                            .on_press(move |w| {
                                w.update(app.attachments, |files| {
                                    if let Some(files) = files.get_mut(&thread)
                                        && files
                                            .get(index)
                                            .is_some_and(|file| file.content == content)
                                    {
                                        files.remove(index);
                                    }
                                });
                            })
                    })
                    .test_id(format!("composer-file-{index}"))
                    .max_w(rel(1.0))
                }))
        },
    ))
}

fn new_file_chips(app: App) -> El {
    el().child(keyed_by(
        "new-attachments",
        move |r| {
            r.with(app.new_files, |files| {
                files.iter().map(DraftFile::name).collect::<Vec<_>>()
            })
        },
        move |_, files| {
            if files.is_empty() {
                return el();
            }
            row()
                .gap(4.0)
                .wrap(FlexWrap::Wrap)
                .children(files.iter().enumerate().map(|(index, name)| {
                    removable_chip(name, |remove| {
                        remove.on_press(move |w| {
                            if !w.get(app.sending_new) {
                                w.update(app.new_files, |files| {
                                    if index < files.len() {
                                        files.remove(index);
                                    }
                                });
                            }
                        })
                    })
                    .max_w(rel(1.0))
                }))
        },
    ))
}

fn attach_button(b: &mut BuildCx<'_>, app: App, target: Target) -> El {
    let open = b.signal(false);
    popover(
        "composer-attach",
        open.into(),
        Placement::ABOVE.fit(true),
        icon_button(icons::PAPERCLIP, "Attach files")
            .size(28.0)
            .shrink(0.0)
            .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted)),
        move |_| {
            let target = target.clone();
            file_dropzone(
                "composer-dropzone",
                "Choose or drop files",
                "*/*",
                ATTACHMENT_LIMIT,
                move |w, drop| {
                    match drop {
                        FileDrop::Dropped(files) => attach_dropped(w, app, &target, &files),
                        FileDrop::Picked(file) => {
                            target.attach(w, app, DraftFile::Picked(file.into()))
                        }
                        FileDrop::Error(error) => {
                            app.report(w, format!("Could not attach file: {error:?}"))
                        }
                    }
                    w.set(open, false);
                },
            )
            .w(178.0)
        },
    )
}

fn attach_dropped(w: &mut WriteCx<'_>, app: App, target: &Target, files: &[DroppedFile]) {
    for file in files {
        match file {
            DroppedFile::Path(path) => target.attach(w, app, DraftFile::Path(path.clone())),
            DroppedFile::Name(_) => app.report(w, "Choose the file from the attachment menu"),
        }
    }
}

fn provider_label(id: &str) -> &str {
    match id {
        "openai" => "OpenAI",
        "openrouter" => "OpenRouter",
        "anthropic" => "Anthropic",
        "google" => "Google",
        "deepseek" => "DeepSeek",
        "xai" => "xAI",
        "ollama" => "Ollama",
        "lmstudio" => "LM Studio",
        other => other,
    }
}

fn model_picker(b: &mut BuildCx<'_>, app: App, model: Signal<String>) -> View {
    let choices = b.derive_list(move |r| {
        r.with(app.models, |models| {
            models
                .iter()
                .map(|model| (model.id.clone(), Choice::new(&model.id)))
                .collect()
        })
    });
    let selected = b.binding(
        move |r| r.with(model, |model| (!model.is_empty()).then(|| model.clone())),
        move |w, choice| w.set(model, choice.unwrap_or_default()),
    );
    let label = b.memo(move |r| {
        let id = r.get(model);
        let compact = r.get(app.compact);
        let Some((provider, _)) = id.split_once('/') else {
            return id;
        };
        let short = id.rsplit('/').next().unwrap_or(&id);
        if compact {
            short.to_owned()
        } else {
            format!("{} / {short}", provider_label(provider))
        }
    });
    combobox(
        "composer-model",
        "Model",
        Selection::Single(selected),
        choices,
        PickerOptions::default(),
        move |_| {
            picker_button(
                app,
                icons::SPARKLES,
                "Model for the next turn",
                label,
                PickerLabels::Always,
            )
            .style_with(move |r, p| p.max_w(if r.get(app.compact) { 121.0 } else { 173.0 }))
        },
        choice_row,
    )
}

#[derive(Clone, Copy)]
enum PickerLabels {
    Always,
    Wide,
}

fn picker_button(
    app: App,
    glyph: icons::LucideIcon,
    hint: &'static str,
    label: ReadSignal<String>,
    visibility: PickerLabels,
) -> El {
    button_part(
        row()
            .gap(4.0)
            .align(AlignItems::Center)
            .min_w(0.0)
            .child(icon(glyph.into()).size(13.0).shrink(0.0).a11y_hidden())
            .child(show(
                move |r| matches!(visibility, PickerLabels::Always) || !r.get(app.compact),
                move |_| {
                    text(bind(move |r| r.get(label)))
                        .min_w(0.0)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                },
            ))
            .child(
                icon(icons::CHEVRON_DOWN.into())
                    .size(11.0)
                    .shrink(0.0)
                    .a11y_hidden(),
            ),
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .min_w(0.0)
    .h(28.0)
    .px(4.0)
    .text_weight(400)
    .text_size(12.5)
    .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
    .label(hint)
    .tooltip(hint)
}

fn effort_picker(b: &mut BuildCx<'_>, app: App, model: Signal<String>) -> El {
    let open = b.signal(false);
    let effort = b.memo(move |r| {
        let model = r.get(model);
        r.with(app.data.catalog, |catalog| {
            catalog.preferences.reasoning_for(&model)
        })
    });
    let label = b.memo(move |r| r.get(effort).map_or("Effort", effort_label).to_owned());
    popover(
        "composer-effort",
        open.into(),
        Placement::ABOVE.fit(true),
        picker_button(
            app,
            icons::BRAIN,
            "Reasoning effort for the default model",
            label,
            PickerLabels::Wide,
        ),
        move |_| {
            col().children(
                [
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                    ReasoningEffort::Max,
                ]
                .into_iter()
                .map(|option| {
                    button(effort_label(option), Size::Sm, ButtonVariant::Ghost)
                        .test_id(format!(
                            "composer-effort-{}",
                            effort_label(option).to_lowercase()
                        ))
                        .selected(move |r: &mut ReadCx<'_>| r.get(effort) == Some(option))
                        .on_press(move |w| {
                            let model = w.get(model);
                            app.set_effort(w, model, option);
                            w.set(open, false);
                        })
                }),
            )
        },
    )
}

fn effort_label(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None => "None",
        ReasoningEffort::Minimal => "Minimal",
        ReasoningEffort::Low => "Low",
        ReasoningEffort::Medium => "Medium",
        ReasoningEffort::High => "High",
        ReasoningEffort::Xhigh => "Extra high",
        ReasoningEffort::Max => "Max",
    }
}

fn mode_picker(b: &mut BuildCx<'_>, app: App, mode: Signal<Mode>) -> El {
    let open = b.signal(false);
    let label = b.memo(move |r| mode_label(r.get(mode)).to_owned());
    popover(
        "composer-mode",
        open.into(),
        Placement::ABOVE.fit(true),
        picker_button(
            app,
            icons::SHIELD,
            "Permission mode",
            label,
            PickerLabels::Wide,
        ),
        move |_| {
            col().children(
                [Mode::Default, Mode::Auto, Mode::FullAccess, Mode::Plan]
                    .into_iter()
                    .map(|option| {
                        button(mode_label(option), Size::Sm, ButtonVariant::Ghost)
                            .test_id(format!(
                                "composer-mode-{}",
                                mode_label(option).to_ascii_lowercase()
                            ))
                            .selected(move |r: &mut ReadCx<'_>| r.get(mode) == option)
                            .on_press(move |w| {
                                w.set(mode, option);
                                w.set(open, false);
                            })
                    }),
            )
        },
    )
}

fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Default => "Default",
        Mode::Auto => "Auto",
        Mode::FullAccess => "Full",
        Mode::Plan => "Plan",
    }
}

fn project_picker(b: &mut BuildCx<'_>, app: App) -> View {
    let choices = b.derive_list(move |r| {
        let local = app.local_device(r);
        let mut choices = vec![(String::new(), Choice::new("No workspace"))];
        r.with(app.data.catalog, |catalog| {
            choices.extend(catalog.workspaces.values().map(|workspace| {
                let place = if workspace.host_device_id == local {
                    "Local"
                } else {
                    "Remote"
                };
                (
                    workspace.id.clone(),
                    Choice::new(&workspace.name)
                        .description(format!("{place} · {}", workspace.root_path)),
                )
            }));
        });
        choices
    });
    let selected = b.binding(
        move |r| Some(r.get(app.workspace).unwrap_or_default()),
        move |w, choice| w.set(app.workspace, choice.filter(|id| !id.is_empty())),
    );
    combobox(
        "new-thread-workspace",
        "Project or workspace",
        Selection::Single(selected),
        choices,
        PickerOptions::default(),
        move |label| {
            button_part(
                row()
                    .gap(5.0)
                    .align(AlignItems::Center)
                    .child(text(bind(move |r| r.get(label))))
                    .child(icon(icons::CHEVRON_DOWN.into()).size(12.0).a11y_hidden()),
                Size::Sm,
                ButtonVariant::Ghost,
            )
            .max_w(320.0)
            .text_size(13.0)
            .text_weight(400)
            .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
        },
        choice_row,
    )
}

fn environment(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = thread.to_owned();
    let info = b.memo(move |r| {
        let workspace = workspace(r, app, &thread)?;
        let local = workspace.host_device_id == app.local_device(r);
        let (branch, worktree) = r.with(app.workspace_info, |workspaces| {
            workspaces
                .get(&thread)
                .map(|diff| (diff.branch.clone(), diff.worktree))
                .unwrap_or_default()
        });
        let environment = if !local {
            "Remote"
        } else if worktree {
            "Worktree"
        } else {
            "Local"
        };
        let host = (!local).then(|| details::host_name(r, app, &workspace));
        Some((environment, branch, host))
    });
    el().child(keyed_by(
        "workspace-environment",
        move |r| r.get(info),
        |_, info| {
            let Some((environment, branch, host)) = info else {
                return el();
            };
            row()
                .test_id("composer-environment")
                .align(AlignItems::Center)
                .gap(7.0)
                .px(4.0)
                .min_w(0.0)
                .text_size(FontSizeToken::Xs)
                .text_color(ColorToken::TextMuted)
                .child(icon(icons::MONITOR.into()).size(13.0).a11y_hidden())
                .child(text(*environment))
                .children(branch.as_ref().map(|branch| {
                    row()
                        .min_w(0.0)
                        .align(AlignItems::Center)
                        .gap(4.0)
                        .child(icon(icons::GIT_BRANCH.into()).size(12.0).a11y_hidden())
                        .child(
                            text(branch)
                                .max_lines(1)
                                .text_overflow(TextOverflow::Ellipsis),
                        )
                }))
                .children(host.as_ref().map(|host| {
                    text(host)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                }))
        },
    ))
}

#[derive(Clone, PartialEq)]
struct MentionChoice {
    id: String,
    title: String,
    insertion: String,
}

fn mention_suggestions(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = thread.to_owned();
    let files = b.signal(None::<Vec<String>>);
    let scope = b.scope();
    let fetch_thread = thread.clone();
    b.watch(
        move |r| {
            r.with(app.draft, |draft| mention(draft).is_some())
                && workspace(r, app, &fetch_thread).is_some()
        },
        {
            let thread = thread.clone();
            move |w, active: &bool, _| {
                if !*active || w.read(|r| r.with(files, Option::is_some)) {
                    return;
                }
                let runtime = app.runtime(w);
                let thread = thread.clone();
                w.spawn_in(scope, "Load file mentions", move |task| async move {
                    let Ok(paths) = runtime.workspace_files(&thread).await else {
                        return;
                    };
                    task.write(move |w| w.set(files, Some(paths)));
                });
            }
        },
    );
    let suggestions = b.memo(move |r| {
        let draft = r.get(app.draft);
        let Some((_, query)) = mention(&draft) else {
            return Vec::new();
        };
        let query = query.to_lowercase();
        let mut suggestions = r.with(app.data.catalog, |catalog| {
            catalog
                .threads
                .values()
                .filter(|candidate| {
                    candidate.id != thread
                        && !candidate.archived
                        && candidate.title.to_lowercase().contains(&query)
                })
                .take(3)
                .map(|thread| MentionChoice {
                    id: format!("thread-{}", thread.id),
                    title: thread.title.clone(),
                    insertion: CardRef::Thread(thread.id.clone()).to_string(),
                })
                .collect::<Vec<_>>()
        });
        r.with(files, |files| {
            suggestions.extend(
                files
                    .iter()
                    .flatten()
                    .filter(|path| path.to_lowercase().contains(&query))
                    .take(3)
                    .map(|path| MentionChoice {
                        id: format!("file-{path}"),
                        title: path.clone(),
                        insertion: if path.chars().any(char::is_whitespace) {
                            format!("@{path:?}")
                        } else {
                            format!("@{path}")
                        },
                    }),
            );
        });
        suggestions
    });
    el().child(keyed_by(
        "mentions",
        move |r| r.get(suggestions),
        move |_, suggestions| {
            if suggestions.is_empty() {
                return el();
            }
            row()
                .test_id("composer-mentions")
                .label("Mentions")
                .wrap(FlexWrap::Wrap)
                .gap(3.0)
                .children(suggestions.iter().map(|choice| {
                    let insertion = choice.insertion.clone();
                    button(&choice.title, Size::Sm, ButtonVariant::Ghost)
                        .test_id(format!("composer-mention-{}", choice.id))
                        .max_w(rel(1.0))
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                        .on_press(move |w| {
                            w.update(app.draft, |draft| {
                                if let Some((start, _)) = mention(draft) {
                                    draft.replace_range(start.., &format!("{insertion} "));
                                }
                            });
                            w.focus("composer");
                        })
                }))
        },
    ))
}

fn mention(draft: &str) -> Option<(usize, &str)> {
    let start = draft.rfind('@')?;
    let token = &draft[start + 1..];
    if draft[..start]
        .chars()
        .next_back()
        .is_some_and(|previous| !previous.is_whitespace())
        || token.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((start, token))
}
