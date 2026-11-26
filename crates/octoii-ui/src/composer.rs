use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, FileDrop, PickerOptions, Size, button, choice_row, combobox, file_dropzone,
    headless::{Choice, Selection},
    icon_button,
    markdown::markdown,
    popover, removable_chip, text_area, text_field,
};
use octoii_core::{
    agent::{AgentPhase, ApprovalDecision, ApprovalKind, ApprovalRequest, ApprovalResolution},
    permissions::Mode,
    view::CardRef,
};

use crate::{
    App, details,
    thread::{SharedThread, code_block, keyed_by, workspace},
};

use octoii_runtime::workspace::ATTACHMENT_LIMIT;

pub(crate) fn dock(app: App, thread: &str, projection: ReadSignal<SharedThread>) -> El {
    let thread = thread.to_owned();
    col()
        .test_id("thread-dock")
        .w(rel(1.0))
        .max_w(760.0)
        .align_self(AlignItems::Center)
        .shrink(0.0)
        .px(18.0)
        .pt(6.0)
        .pb(10.0)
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

fn dock_card(app: App) -> El {
    col()
        .gap(5.0)
        .min_w(0.0)
        .p(8.0)
        .rounded(RadiusToken::Lg)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border))
        .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Background))
}

fn composer(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let files_thread = thread.to_owned();
    let editor_thread = thread.to_owned();
    let queue_thread = thread.to_owned();
    let buttons_thread = thread.to_owned();
    let running = b.memo(move |r| {
        r.with(projection, |projection| {
            projection.0.as_ref().is_some_and(|thread| {
                matches!(
                    thread.phase,
                    AgentPhase::RunningLlm | AgentPhase::RunningTools
                )
            })
        })
    });
    let send_thread = thread.to_owned();
    let has_content = b.memo(move |r| has_draft(r, app, &send_thread));
    let can_send = b.memo(move |r| {
        r.get(has_content)
            && !r.get(app.model).is_empty()
            && r.with(projection, |projection| {
                projection
                    .0
                    .as_ref()
                    .is_some_and(|thread| thread.meta.is_some())
            })
    });
    let model = model_picker(b, app);
    let mode = mode_picker(b, app);
    let environment = environment(b, app, thread);
    let chips = draft_chips(b, app, thread);
    let mentions = mention_suggestions(b, app, thread);
    col()
        .gap(2.0)
        .child(
            dock_card(app)
                .test_id("composer-card")
                .on_file_drop(move |w, files| attach_dropped(w, app, &files_thread, files))
                .child(chips)
                .child(
                    textarea()
                        .bind_value(app.draft)
                        .test_id("composer")
                        .label("Message")
                        .placeholder(move |r: &mut ReadCx<'_>| {
                            let value = if r.get(running) {
                                "Steer this turn…"
                            } else {
                                "Ask anything…"
                            };
                            std::sync::Arc::<str>::from(value)
                        })
                        .w(rel(1.0))
                        .px(4.0)
                        .py(3.0)
                        .text_size(FontSizeToken::Sm)
                        .rows(1, 6)
                        .submit_on_enter()
                        .on_submit(move |w| {
                            if w.get(can_send) {
                                app.submit(w, &editor_thread);
                            }
                        })
                        .on_key(move |w, key| {
                            if key.key != Key::Enter
                                || (key.modifiers != Modifiers::META
                                    && key.modifiers != Modifiers::CTRL)
                            {
                                return false;
                            }
                            if !key.repeat && w.get(can_send) {
                                if w.get(running) {
                                    app.queue(w, &queue_thread);
                                } else {
                                    app.submit(w, &queue_thread);
                                }
                            }
                            true
                        }),
                )
                .child(mentions)
                .child(
                    row()
                        .align(AlignItems::Center)
                        .gap(4.0)
                        .min_w(0.0)
                        .child(attach_button(b, app, thread))
                        .child(spacer().grow(1.0))
                        .child(model)
                        .child(mode)
                        .child(keyed_by(
                            "send-action",
                            move |r| (r.get(running), r.get(has_content)),
                            move |_, (running, has_content)| {
                                let id = buttons_thread.clone();
                                if *running && !*has_content {
                                    return icon_button(icons::SQUARE, "Stop")
                                        .test_id("composer-stop")
                                        .tooltip("Stop work (⌘.)")
                                        .rounded(Radius::Full)
                                        .on_press(move |w| app.stop(w, &id));
                                }
                                icon_button(
                                    icons::ARROW_UP,
                                    if *running { "Steer" } else { "Send" },
                                )
                                .test_id("composer-send")
                                .tooltip(if *running {
                                    "Steer now · ⌘↵ queues the next turn"
                                } else {
                                    "Send message"
                                })
                                .rounded(Radius::Full)
                                .bg(ColorToken::Accent)
                                .text_color(ColorToken::AccentText)
                                .when(State::HOVER, |p| {
                                    p.bg(ColorToken::AccentHover)
                                        .text_color(ColorToken::AccentText)
                                })
                                .disabled(move |r: &mut ReadCx<'_>| !r.get(can_send))
                                .on_press(move |w| app.submit(w, &id))
                            },
                        )),
                ),
        )
        .child(environment)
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

fn attach_button(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let open = b.signal(false);
    let thread = thread.to_owned();
    popover(
        "composer-attach",
        open.into(),
        Placement::ABOVE.fit(true),
        icon_button(icons::PLUS, "Attach files"),
        move |_| {
            let thread = thread.clone();
            file_dropzone(
                "composer-dropzone",
                "Choose or drop files",
                "*/*",
                ATTACHMENT_LIMIT,
                move |w, drop| {
                    match drop {
                        FileDrop::Dropped(files) => attach_dropped(w, app, &thread, &files),
                        FileDrop::Picked(file) => app.attach_picked(w, &thread, file),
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

fn attach_dropped(w: &mut WriteCx<'_>, app: App, thread: &str, files: &[DroppedFile]) {
    for file in files {
        match file {
            DroppedFile::Path(path) => app.attach(w, thread, path.clone()),
            DroppedFile::Name(_) => app.report(w, "Choose the file from the attachment menu"),
        }
    }
}

fn model_picker(b: &mut BuildCx<'_>, app: App) -> View {
    let choices = b.derive_list(move |r| {
        r.with(app.models, |models| {
            models
                .iter()
                .map(|model| (model.id.clone(), Choice::new(&model.id)))
                .collect()
        })
    });
    let selected = b.binding(
        move |r| {
            let model = r.get(app.model);
            (!model.is_empty()).then_some(model)
        },
        move |w, choice| w.set(app.model, choice.unwrap_or_default()),
    );
    combobox(
        "composer-model",
        "Model",
        Selection::Single(selected),
        choices,
        PickerOptions::default(),
        move |_| {
            button(
                move |r: &mut ReadCx<'_>| {
                    let id = r.get(app.model);
                    id.rsplit('/')
                        .next()
                        .filter(|id| !id.is_empty())
                        .unwrap_or("Model")
                        .to_owned()
                },
                Size::Sm,
                ButtonVariant::Ghost,
            )
            .min_w(0.0)
            .max_w(136.0)
            .max_lines(1)
            .text_overflow(TextOverflow::Ellipsis)
            .tooltip("Model for the next turn")
        },
        choice_row,
    )
}

fn mode_picker(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    popover(
        "composer-mode",
        open.into(),
        Placement::ABOVE.fit(true),
        button(
            move |r: &mut ReadCx<'_>| mode_label(r.get(app.mode)).to_owned(),
            Size::Sm,
            ButtonVariant::Ghost,
        )
        .label("Mode")
        .tooltip("Permission mode for the next turn"),
        move |_| {
            col().children([Mode::Default, Mode::Plan].into_iter().map(|mode| {
                button(mode_label(mode), Size::Sm, ButtonVariant::Ghost)
                    .test_id(format!(
                        "composer-mode-{}",
                        mode_label(mode).to_ascii_lowercase().replace(' ', "-")
                    ))
                    .selected(move |r: &mut ReadCx<'_>| r.get(app.mode) == mode)
                    .on_press(move |w| {
                        w.set(app.mode, mode);
                        w.set(open, false);
                    })
            }))
        },
    )
}

fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Default => "Default",
        Mode::Plan => "Plan",
        Mode::Auto => "Auto",
        Mode::FullAccess => "Full access",
    }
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

fn ask_dock(b: &mut BuildCx<'_>, app: App, thread: &str, request: ApprovalRequest) -> El {
    let answer = b.signal(String::new());
    let thread = thread.to_owned();
    match request.kind {
        ApprovalKind::Question { prompt, .. } => {
            let deny = decision(app, &thread, &request.id, ApprovalDecision::Deny, None);
            let approve = decision(
                app,
                &thread,
                &request.id,
                ApprovalDecision::Approve,
                Some(answer),
            );
            let submit = decision(
                app,
                &thread,
                &request.id,
                ApprovalDecision::Approve,
                Some(answer),
            );
            ask_card(app, "Question", icons::MESSAGE_SQUARE)
                .child(
                    markdown(b, &prompt)
                        .test_id("ask-prompt")
                        .max_h(150.0)
                        .overflow_y(Overflow::Scroll),
                )
                .child(
                    text_area(answer.into())
                        .test_id("ask-answer")
                        .label("Answer")
                        .placeholder("Your answer")
                        .rows(1, 4)
                        .submit_on_enter()
                        .on_submit(move |w| {
                            if !w.get(answer).trim().is_empty() {
                                submit(w);
                            }
                        }),
                )
                .child(
                    row()
                        .justify(JustifyContent::End)
                        .gap(4.0)
                        .child(
                            button("Skip", Size::Sm, ButtonVariant::Ghost)
                                .test_id("ask-deny")
                                .on_press(deny),
                        )
                        .child(
                            button("Reply", Size::Sm, ButtonVariant::Primary)
                                .test_id("ask-allow")
                                .disabled(move |r: &mut ReadCx<'_>| {
                                    r.with(answer, |answer| answer.trim().is_empty())
                                })
                                .on_press(approve),
                        ),
                )
        }
        ApprovalKind::ToolCalls(calls) => {
            let deny = decision(
                app,
                &thread,
                &request.id,
                ApprovalDecision::Deny,
                Some(answer),
            );
            let approve = decision(app, &thread, &request.id, ApprovalDecision::Approve, None);
            let always = decision(app, &thread, &request.id, ApprovalDecision::Always, None);
            let for_thread = decision(app, &thread, &request.id, ApprovalDecision::ForThread, None);
            let more = b.signal(false);
            ask_card(app, "Permission required", icons::SHIELD_QUESTION_MARK)
                .child(
                    col()
                        .gap(3.0)
                        .max_h(180.0)
                        .overflow_y(Overflow::Scroll)
                        .children(calls.iter().enumerate().map(|(index, call)| {
                            let rendered = call
                                .call
                                .arguments
                                .get("command")
                                .or_else(|| call.call.arguments.get("line"))
                                .and_then(|arg| arg.as_str())
                                .map(str::to_owned)
                                .unwrap_or_else(|| call.call.arguments.to_string());
                            col()
                                .gap(3.0)
                                .child(
                                    text(&call.call.name)
                                        .text_size(FontSizeToken::Xs)
                                        .text_weight(600),
                                )
                                .child(
                                    code_block(app, rendered)
                                        .test_id(format!("ask-effect-{index}")),
                                )
                        })),
                )
                .children(request.review_reason.as_ref().map(|reason| {
                    col()
                        .gap(3.0)
                        .test_id("ask-review")
                        .max_h(100.0)
                        .overflow_y(Overflow::Scroll)
                        .child(
                            text("Auto Reviewer")
                                .text_size(FontSizeToken::Xs)
                                .text_weight(600),
                        )
                        .child(markdown(b, reason).text_color(ColorToken::TextMuted))
                }))
                .child(
                    text_field(answer.into())
                        .test_id("ask-deny-reason")
                        .label("What to do instead")
                        .placeholder("What to do instead (optional)"),
                )
                .child(
                    row()
                        .justify(JustifyContent::End)
                        .gap(4.0)
                        .child(popover(
                            "ask-more",
                            more.into(),
                            Placement::ABOVE.fit(true),
                            button("More", Size::Sm, ButtonVariant::Ghost),
                            move |_| {
                                let always = always.clone();
                                let for_thread = for_thread.clone();
                                col()
                                    .child(
                                        button(
                                            "Allow in this thread",
                                            Size::Sm,
                                            ButtonVariant::Ghost,
                                        )
                                        .test_id("ask-for-thread")
                                        .on_press(
                                            move |w| {
                                                w.set(more, false);
                                                for_thread(w);
                                            },
                                        ),
                                    )
                                    .child(
                                        button("Always allow", Size::Sm, ButtonVariant::Ghost)
                                            .test_id("ask-always")
                                            .on_press(move |w| {
                                                w.set(more, false);
                                                always(w);
                                            }),
                                    )
                            },
                        ))
                        .child(
                            button("Deny", Size::Sm, ButtonVariant::Ghost)
                                .test_id("ask-deny")
                                .on_press(deny),
                        )
                        .child(
                            button("Allow", Size::Sm, ButtonVariant::Primary)
                                .test_id("ask-allow")
                                .on_press(approve),
                        ),
                )
        }
    }
}

fn decision(
    app: App,
    thread: &str,
    id: &str,
    decision: ApprovalDecision,
    answer: Option<Signal<String>>,
) -> impl Fn(&mut WriteCx<'_>) + Clone + 'static {
    let thread = thread.to_owned();
    let id = id.to_owned();
    move |w| {
        let answer = answer.and_then(|answer| {
            w.read(|r| {
                r.with(answer, |answer| {
                    let answer = answer.trim();
                    (!answer.is_empty()).then(|| answer.to_owned())
                })
            })
        });
        app.resolve(
            w,
            &thread,
            ApprovalResolution {
                id: id.clone(),
                decision,
                answer,
            },
        );
    }
}

fn ask_card(app: App, title: &str, glyph: icons::LucideIcon) -> El {
    dock_card(app)
        .test_id("ask-dock")
        .role(Role::Group)
        .label(title)
        .border_color(ColorToken::Warning)
        .child(
            row()
                .align(AlignItems::Center)
                .gap(6.0)
                .child(
                    icon(glyph.into())
                        .size(15.0)
                        .text_color(ColorToken::Warning)
                        .a11y_hidden(),
                )
                .child(text(title).text_weight(600).text_size(FontSizeToken::Sm)),
        )
}
