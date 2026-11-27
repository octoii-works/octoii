use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, ComboboxOptions, PopupOptions, Size, button, choice_row, combobox,
    headless::{Choice, ComboboxState, Selection},
    parts::button_part,
    popover,
};
use octoii_core::{llm::ReasoningEffort, permissions::Mode};

use crate::{
    App,
    design::{
        keyed_by,
        surface::{hairline_divider, popover_frame, themed_color},
        tokens::{RADIUS_SM, SPACE_1, SPACE_2},
    },
    details,
    theme::SELECTED,
};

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

fn split_model_id(id: &str) -> (Option<&str>, &str) {
    match id.split_once('/') {
        Some((provider, rest)) => (Some(provider), rest.rsplit('/').next().unwrap_or(rest)),
        None => (None, id),
    }
}

fn compact_context(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        if (millions - millions.round()).abs() < 0.06 {
            format!("{}M", millions.round() as u64)
        } else {
            format!("{millions:.1}M")
        }
    } else if tokens >= 1_000 {
        format!("{}K", (tokens + 500) / 1_000)
    } else {
        tokens.to_string()
    }
}

pub(super) fn model_picker(b: &mut BuildCx<'_>, app: App, model: Signal<String>) -> View {
    let choices = b.derive_list(move |r| {
        r.with(app.composer.models, |models| {
            models
                .iter()
                .map(|entry| {
                    let mut choice = Choice::new(&entry.id);
                    if let Some(tokens) = entry.context_length {
                        choice = choice.description(compact_context(tokens));
                    }
                    (entry.id.clone(), choice)
                })
                .collect()
        })
    });
    let selected = b.binding(
        move |r| r.with(model, |model| (!model.is_empty()).then(|| model.clone())),
        move |w, choice| w.set(model, choice.unwrap_or_default()),
    );
    let label = b.memo(move |r| {
        let id = r.get(model);
        split_model_id(&id).1.to_owned()
    });
    scope("Combobox[composer-model]", move |b| {
        let state = ComboboxState::new(b, choices, Selection::Single(selected));
        let trigger = picker_button(
            app,
            None,
            "Model for the next turn",
            label,
            ColorToken::TextMuted,
        )
        .test_id("composer-model")
        .label("Model")
        .a11y_value(label)
        .style_with(move |r, p| {
            p.max_w(if r.get(app.layout.compact) {
                148.0
            } else {
                196.0
            })
        });
        state.anchored_overlay(
            trigger,
            Placement::ABOVE.align(Align::Start).fit(true),
            move |b, state| {
                let collection = state.collection();
                let list = col()
                    .test_id("composer-model-list")
                    .label("Model")
                    .max_h(256.0)
                    .shrink(1.0)
                    .min_h(0.0)
                    .overflow_y(Overflow::Scroll);
                let list = state.virtual_options(
                    b,
                    list,
                    VirtualOptions {
                        estimated_row_height: 32.0,
                        overscan: 6,
                        ..VirtualOptions::default()
                    },
                    move |_, key, choice| {
                        let row_key = key.clone();
                        let active_key = key.clone();
                        let selected_key = key.clone();
                        let (provider, short_name) = split_model_id(&row_key);
                        let provider_name = provider.map(provider_label).map(str::to_owned);
                        let short_name = short_name.to_owned();
                        row()
                            .test_id(format!("composer-model-option-{row_key}"))
                            .w(rel(1.0))
                            .h(32.0)
                            .min_w(0.0)
                            .shrink(0.0)
                            .px(SPACE_2)
                            .gap(SPACE_2)
                            .align(AlignItems::Center)
                            .rounded(RADIUS_SM)
                            .when(State::HOVER, |p| p.bg(ColorToken::SurfaceHover))
                            .style_with(move |r, p| {
                                if collection.active(r).as_ref() == Some(&active_key) {
                                    p.bg(app.color(r, SELECTED))
                                } else {
                                    p
                                }
                            })
                            .child(
                                text(short_name)
                                    .grow(1.0)
                                    .basis(0.0)
                                    .min_w(0.0)
                                    .max_lines(1)
                                    .text_overflow(TextOverflow::Ellipsis)
                                    .text_size(13.0)
                                    .text_weight(450)
                                    .text_color(themed_color(app, ColorToken::Text)),
                            )
                            .child(
                                text(move |r: &mut ReadCx<'_>| {
                                    let ctx = choice.with(r, |item| {
                                        item.and_then(|item| {
                                            (!item.description.is_empty())
                                                .then(|| item.description.clone())
                                        })
                                    });
                                    match (&provider_name, ctx) {
                                        (Some(provider), Some(ctx)) => {
                                            format!("{provider} · {ctx}")
                                        }
                                        (Some(provider), None) => provider.clone(),
                                        (None, Some(ctx)) => ctx,
                                        (None, None) => String::new(),
                                    }
                                })
                                .shrink(0.0)
                                .text_size(11.5)
                                .text_color(
                                    move |r: &mut ReadCx<'_>| {
                                        app.color(r, ColorToken::TextMuted).multiply_alpha(0.75)
                                    },
                                ),
                            )
                            .child(
                                row()
                                    .w(14.0)
                                    .shrink(0.0)
                                    .justify(JustifyContent::Center)
                                    .align(AlignItems::Center)
                                    .child(show(
                                        move |r| r.with(model, |current| *current == selected_key),
                                        move |_| {
                                            icon(icons::CHECK.into())
                                                .size(13.0)
                                                .text_color(themed_color(app, ColorToken::Accent))
                                                .a11y_hidden()
                                        },
                                    )),
                            )
                    },
                );
                popover_frame(app)
                    .test_id("composer-model-popover")
                    .w(320.0)
                    .p(0.0)
                    .gap(0.0)
                    .child(
                        row()
                            .h(38.0)
                            .px(12.0)
                            .gap(SPACE_2)
                            .align(AlignItems::Center)
                            .child(
                                icon(icons::SEARCH.into())
                                    .size(13.5)
                                    .shrink(0.0)
                                    .text_color(move |r: &mut ReadCx<'_>| {
                                        app.color(r, ColorToken::TextMuted).multiply_alpha(0.7)
                                    })
                                    .a11y_hidden(),
                            )
                            .child(
                                state.input(
                                    input()
                                        .test_id("composer-model-search")
                                        .label("Search models")
                                        .placeholder("Search models…")
                                        .w(rel(1.0))
                                        .min_w(0.0)
                                        .grow(1.0)
                                        .text_size(13.0)
                                        .text_color(themed_color(app, ColorToken::Text))
                                        .bg(Color::TRANSPARENT)
                                        .border(0.0)
                                        .px(0.0)
                                        .py(4.0)
                                        .autofocus(),
                                ),
                            ),
                    )
                    .child(hairline_divider(app))
                    .child(col().p(6.0).shrink(1.0).min_h(0.0).child(list).child(show(
                        move |r| r.len(collection.rows()) == 0,
                        move |_| {
                            row()
                                .test_id("composer-model-empty")
                                .w(rel(1.0))
                                .justify(JustifyContent::Center)
                                .py(16.0)
                                .child(
                                    text("No matching models")
                                        .text_size(12.0)
                                        .text_color(themed_color(app, ColorToken::TextMuted)),
                                )
                        },
                    )))
            },
        )
    })
}

fn picker_button(
    app: App,
    glyph: Option<icons::LucideIcon>,
    hint: &'static str,
    label: ReadSignal<String>,
    tone: ColorToken,
) -> El {
    button_part(
        row()
            .gap(4.0)
            .align(AlignItems::Center)
            .min_w(0.0)
            .children(glyph.map(|glyph| {
                icon(glyph.into())
                    .size(12.0)
                    .shrink(0.0)
                    .text_color(move |r: &mut ReadCx<'_>| app.color(r, tone).multiply_alpha(0.8))
                    .a11y_hidden()
            }))
            .child(
                text(bind(move |r| r.get(label)))
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            )
            .child(
                icon(icons::CHEVRON_DOWN.into())
                    .size(10.0)
                    .shrink(0.0)
                    .text_color(move |r: &mut ReadCx<'_>| {
                        app.color(r, ColorToken::TextMuted).multiply_alpha(0.55)
                    })
                    .a11y_hidden(),
            ),
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .min_w(0.0)
    .h(26.0)
    .px(6.0)
    .rounded(RADIUS_SM)
    .text_weight(450)
    .text_size(12.0)
    .text_color(move |r: &mut ReadCx<'_>| app.color(r, tone))
    .label(hint)
    .tooltip(hint)
}

pub(super) fn effort_picker(b: &mut BuildCx<'_>, app: App, model: Signal<String>) -> El {
    let open = b.signal(false);
    let effort = b.memo(move |r| {
        let model = r.get(model);
        r.with(app.data.catalog, |catalog| {
            catalog.preferences.reasoning_for(&model)
        })
    });
    let label = b.memo(move |r| r.get(effort).map_or("Effort", effort_label).to_owned());
    popover(
        b,
        "composer-effort",
        open.into(),
        PopupOptions::default().placement(Placement::ABOVE.fit(true)),
        picker_button(
            app,
            Some(icons::BRAIN),
            "Reasoning effort for the default model",
            label,
            ColorToken::TextMuted,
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

pub(super) fn mode_picker(b: &mut BuildCx<'_>, app: App, mode: Signal<Mode>) -> El {
    let open = b.signal(false);
    let label = b.memo(move |r| mode_label(r.get(mode)).to_owned());
    let trigger = button_part(
        row()
            .gap(4.0)
            .align(AlignItems::Center)
            .min_w(0.0)
            .child(
                icon(icons::SHIELD.into())
                    .size(11.5)
                    .shrink(0.0)
                    .a11y_hidden(),
            )
            .child(
                text(bind(move |r| r.get(label)))
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            )
            .child(
                icon(icons::CHEVRON_DOWN.into())
                    .size(10.0)
                    .shrink(0.0)
                    .text_color(move |r: &mut ReadCx<'_>| {
                        app.color(r, ColorToken::TextMuted).multiply_alpha(0.55)
                    })
                    .a11y_hidden(),
            ),
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .min_w(0.0)
    .h(22.0)
    .px(5.0)
    .rounded(RADIUS_SM)
    .text_weight(450)
    .text_size(11.5)
    .text_color(move |r: &mut ReadCx<'_>| {
        let tone = mode_tone(r.get(mode));
        app.color(r, tone)
    })
    .label("Permission mode")
    .tooltip("Permission mode");
    popover(
        b,
        "composer-mode",
        open.into(),
        PopupOptions::default().placement(Placement::ABOVE.fit(true)),
        trigger,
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

fn mode_tone(mode: Mode) -> ColorToken {
    match mode {
        Mode::Default => ColorToken::TextMuted,
        Mode::Auto => ColorToken::Success,
        Mode::FullAccess => ColorToken::Warning,
        Mode::Plan => ColorToken::Accent,
    }
}

fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Default => "Default",
        Mode::Auto => "Auto",
        Mode::FullAccess => "Full",
        Mode::Plan => "Plan",
    }
}

pub(super) fn project_picker(b: &mut BuildCx<'_>, app: App) -> View {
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
        move |r| Some(r.get(app.composer.workspace).unwrap_or_default()),
        move |w, choice| w.set(app.composer.workspace, choice.filter(|id| !id.is_empty())),
    );
    combobox(
        "new-thread-workspace",
        "Project or workspace",
        Selection::Single(selected),
        choices,
        ComboboxOptions::default()
            .popup(
                PopupOptions::default()
                    .placement(Placement::BELOW.fit(true))
                    .width(320.0),
            )
            .placeholder("Search workspaces…"),
        move |label| {
            button_part(
                row()
                    .gap(SPACE_1 + 2.0)
                    .align(AlignItems::Center)
                    .child(
                        icon(icons::FOLDER.into())
                            .size(12.5)
                            .shrink(0.0)
                            .text_color(move |r: &mut ReadCx<'_>| {
                                app.color(r, ColorToken::TextMuted).multiply_alpha(0.75)
                            })
                            .a11y_hidden(),
                    )
                    .child(text(bind(move |r| r.get(label))))
                    .child(
                        icon(icons::CHEVRON_DOWN.into())
                            .size(10.5)
                            .shrink(0.0)
                            .text_color(move |r: &mut ReadCx<'_>| {
                                app.color(r, ColorToken::TextMuted).multiply_alpha(0.55)
                            })
                            .a11y_hidden(),
                    ),
                Size::Sm,
                ButtonVariant::Ghost,
            )
            .max_w(320.0)
            .h(26.0)
            .px(SPACE_2)
            .rounded(RADIUS_SM)
            .text_size(12.5)
            .text_weight(450)
            .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
        },
        choice_row,
    )
}

pub(super) fn environment(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = thread.to_owned();
    let info = b.memo(move |r| {
        let workspace = app.data.workspace(r, &thread)?;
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
    el().min_w(0.0).child(keyed_by(
        "workspace-environment",
        move |r| r.get(info),
        move |_, info| {
            let Some((environment, branch, host)) = info else {
                return el();
            };
            row()
                .test_id("composer-environment")
                .align(AlignItems::Center)
                .gap(6.0)
                .px(2.0)
                .min_w(0.0)
                .text_size(11.5)
                .text_color(move |r: &mut ReadCx<'_>| {
                    app.color(r, ColorToken::TextMuted).multiply_alpha(0.85)
                })
                .child(icon(icons::MONITOR.into()).size(12.0).a11y_hidden())
                .child(text(*environment))
                .children(branch.as_ref().map(|branch| {
                    row()
                        .min_w(0.0)
                        .align(AlignItems::Center)
                        .gap(4.0)
                        .child(icon(icons::GIT_BRANCH.into()).size(11.5).a11y_hidden())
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
