use std::sync::Arc;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, PopupOptions, combobox,
    headless::{Choice, ComboboxState, SelectionModel},
    icon_button, popover,
};
use octoii_client::workspace::DiffScope;
use octoii_core::{llm::ReasoningEffort, permissions::Mode};

use crate::{
    App,
    design::{
        controls::nav_row,
        keyed_by,
        popups::{choice_details, picker_option, picker_popup},
        surface::{hairline_divider, picker_trigger, popover_frame},
        tokens::{RADIUS_SM, SPACE_2},
    },
    details,
};

use super::{
    toolbar::ControlSize,
    utility::{BELT_HEIGHT, belt_control},
};

pub(super) const MODEL_MAX_WIDTH: f32 = 196.0;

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

pub(super) fn model_label(b: &mut BuildCx<'_>, model: Signal<String>) -> ReadSignal<String> {
    b.memo(move |r| r.with(model, |id| split_model_id(id).1.to_owned()))
}

pub(super) fn model_picker(
    b: &mut BuildCx<'_>,
    app: App,
    model: Signal<String>,
    label: ReadSignal<String>,
    size: ControlSize,
) -> View {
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
    scope("Combobox[composer-model]", move |b| {
        let selection = SelectionModel::single(b, selected);
        let state = ComboboxState::new(b, choices, selection);
        let trigger = match size {
            ControlSize::Label => picker_trigger(None, label, ButtonVariant::Ghost)
                .text_family(FontFamilyToken::Mono)
                .max_w(MODEL_MAX_WIDTH),
            ControlSize::Icon => compact_trigger(icons::CPU),
        }
        .test_id("composer-model")
        .label("Model")
        .tooltip("Model for the next turn")
        .a11y_value(label)
        .text_color(ColorToken::TextMuted);
        state.anchored_overlay(
            trigger,
            Placement::ABOVE.align(Align::Start).fit(true),
            None,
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
                                    p.bg(ColorToken::SurfaceSelected)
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
                                    .text_color(ColorToken::Text),
                            )
                            .child(
                                text(move |r: &mut ReadCx<'_>| {
                                    let ctx = r
                                        .try_with(choice, |item| {
                                            (!item.description.is_empty())
                                                .then(|| item.description.clone())
                                        })
                                        .flatten();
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
                                .text_color(ColorToken::TextMuted.alpha(0.75)),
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
                                                .text_color(ColorToken::Accent)
                                                .a11y_hidden()
                                        },
                                    )),
                            )
                    },
                );
                popover_frame()
                    .test_id("composer-model-popover")
                    .w(320.0)
                    .max_h(310.0)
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
                                    .text_color(ColorToken::TextMuted.alpha(0.7))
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
                                        .text_color(ColorToken::Text)
                                        .bg(Color::TRANSPARENT)
                                        .border(0.0)
                                        .px(0.0)
                                        .py(4.0)
                                        .autofocus(),
                                ),
                            ),
                    )
                    .child(hairline_divider())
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
                                        .text_color(ColorToken::TextMuted),
                                )
                        },
                    )))
            },
        )
    })
}

pub(super) fn effort_selection(
    b: &mut BuildCx<'_>,
    app: App,
    model: Signal<String>,
) -> ReadSignal<Option<ReasoningEffort>> {
    b.memo(move |r| {
        let model = r.get(model);
        r.with(app.data.catalog, |catalog| {
            catalog.preferences.reasoning_for(&model)
        })
    })
}

pub(super) fn effort_caption(
    b: &mut BuildCx<'_>,
    effort: ReadSignal<Option<ReasoningEffort>>,
) -> ReadSignal<String> {
    b.memo(move |r| r.get(effort).map_or("Effort", effort_label).to_owned())
}

pub(super) fn effort_picker(
    b: &mut BuildCx<'_>,
    app: App,
    model: Signal<String>,
    effort: ReadSignal<Option<ReasoningEffort>>,
    label: ReadSignal<String>,
    size: ControlSize,
) -> El {
    let open = b.signal(false);
    let hint = "Reasoning effort for the default model";
    let brain = icon(icons::BRAIN.into())
        .size(12.0)
        .shrink(0.0)
        .text_color(ColorToken::TextMuted)
        .a11y_hidden();
    let trigger = match size {
        ControlSize::Label => picker_trigger(Some(brain), label, ButtonVariant::Ghost),
        ControlSize::Icon => compact_trigger(icons::BRAIN),
    };
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("composer-effort")
        .popup(picker_popup().placement(Placement::ABOVE.fit(true)))
        .trigger(trigger.label(hint).tooltip(hint).a11y_value(label))
        .content(move |_| {
            col().children(
                [
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                    ReasoningEffort::Max,
                ]
                .into_iter()
                .map(|option| {
                    picker_option(effort_label(option))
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
        })
        .build(b)
}

fn compact_trigger(glyph: icons::LucideIcon) -> El {
    icon_button(glyph)
        .build()
        .size(26.0)
        .shrink(0.0)
        .rounded(RADIUS_SM)
        .text_color(ColorToken::TextMuted)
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

pub(super) fn mode_picker(b: &mut BuildCx<'_>, mode: Signal<Mode>) -> El {
    let open = b.signal(false);
    let label = b.memo(move |r| mode_label(r.get(mode)).to_owned());
    let shield = icon(icons::SHIELD.into())
        .size(11.5)
        .shrink(0.0)
        .a11y_hidden();
    let trigger = belt_control(picker_trigger(Some(shield), label, ButtonVariant::Ghost))
        .px(5.0)
        .text_size(11.5)
        .text_color(move |r: &mut ReadCx<'_>| mode_tone(r.get(mode)))
        .label("Permission mode")
        .tooltip("Permission mode")
        .a11y_value(label);
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("composer-mode")
        .popup(picker_popup().placement(Placement::ABOVE.fit(true)))
        .trigger(trigger)
        .content(move |_| {
            col().children(
                [Mode::Default, Mode::Auto, Mode::FullAccess, Mode::Plan]
                    .into_iter()
                    .map(|option| {
                        picker_option(mode_label(option))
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
        })
        .build(b)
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
            choices.extend(catalog.workspaces.values().filter_map(|workspace| {
                let (host, checkout) = workspace.select_checkout(local)?;
                let place = if host == local { "Local" } else { "Remote" };
                Some((
                    workspace.id.clone(),
                    Choice::new(&workspace.name)
                        .description(format!("{place} · {}", checkout.root_path)),
                ))
            }));
        });
        choices
    });
    let selected = b.binding(
        move |r| Some(r.get(app.composer.workspace).unwrap_or_default()),
        move |w, choice| w.set(app.composer.workspace, choice.filter(|id| !id.is_empty())),
    );
    let selection = SelectionModel::single(b, selected);
    combobox(ComboboxState::new(b, choices, selection))
        .test_id("new-thread-workspace")
        .label("Project or workspace")
        .placeholder("Search workspaces…")
        .popup(picker_popup().width(320.0))
        .trigger(move |label| {
            let folder = icon(icons::FOLDER.into())
                .size(12.5)
                .shrink(0.0)
                .text_color(ColorToken::TextMuted)
                .a11y_hidden();
            picker_trigger(Some(folder), label, ButtonVariant::Ghost)
                .max_w(320.0)
                .px(SPACE_2)
                .text_size(12.5)
        })
        .render(choice_details(selected))
        .build(b)
        .into_view()
}

pub(super) fn environment(b: &mut BuildCx<'_>, app: App) -> El {
    let info = b.memo(move |r| {
        let thread = r.get(app.layout.current)?;
        let workspace = app.data.workspace(r, &thread)?;
        let this_device = app.local_device(r);
        let (host_device, _) = workspace.select_checkout(this_device)?;
        let local = host_device == this_device;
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
        Some((thread, environment, branch, host))
    });
    el().min_w(0.0).child(keyed_by(
        "workspace-environment",
        move |r| r.get(info),
        move |b, info| {
            let Some((thread, environment, branch, host)) = info else {
                return el();
            };
            row()
                .test_id("composer-environment")
                .align(AlignItems::Center)
                .gap(6.0)
                .px(2.0)
                .min_w(0.0)
                .text_size(11.5)
                .h(BELT_HEIGHT)
                .text_color(ColorToken::TextMuted.alpha(0.85))
                .child(environment_picker(b, app, environment))
                .child(branch_picker(b, app, thread, branch.as_deref()))
                .children(host.as_ref().map(|host| {
                    text(host)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                }))
        },
    ))
}

fn toolbar_popup() -> PopupOptions {
    PopupOptions::default()
        .placement(Placement::ABOVE.align(Align::Start).fit(true))
        .width(265.0)
        .max_height(240.0)
}

fn environment_picker(b: &mut BuildCx<'_>, app: App, environment: &'static str) -> El {
    let open = b.signal(false);
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("composer-hosts")
        .popup(toolbar_popup())
        .trigger(
            belt_control(picker_trigger(
                Some(icon(icons::MONITOR.into()).size(12.0).a11y_hidden()),
                environment,
                ButtonVariant::Ghost,
            ))
            .text_size(11.5)
            .label("New thread in workspace"),
        )
        .content(move |b| {
            let choices = b.derive_list(move |r| {
                let local = app.local_device(r);
                r.with(app.data.catalog, |catalog| {
                    catalog
                        .workspaces
                        .values()
                        .filter_map(|workspace| {
                            let (host, _) = workspace.select_checkout(local)?;
                            let location = if host == local { "Local" } else { "Remote" };
                            Some((
                                workspace.id.clone(),
                                format!("{} · {location}", workspace.name),
                            ))
                        })
                        .collect()
                })
            });
            col()
                .overflow_y(Overflow::Scroll)
                .child(each(choices, move |_, id, label| {
                    let id = id.clone();
                    nav_row(text(move |r: &mut ReadCx<'_>| {
                        r.try_get(label).unwrap_or_default()
                    }))
                    .on_press(move |w| {
                        w.set(open, false);
                        app.begin_new_in(w, id.clone());
                    })
                }))
        })
        .build(b)
}

fn branch_picker(b: &mut BuildCx<'_>, app: App, thread: &str, branch: Option<&str>) -> El {
    let open = b.signal(false);
    let thread = thread.to_owned();
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("composer-branches")
        .popup(toolbar_popup())
        .trigger(
            belt_control(picker_trigger(
                Some(icon(icons::GIT_BRANCH.into()).size(12.0).a11y_hidden()),
                branch.unwrap_or("Branch").to_owned(),
                ButtonVariant::Ghost,
            ))
            .text_size(11.5)
            .text_family(FontFamilyToken::Mono)
            .max_w(140.0)
            .label("Switch branch"),
        )
        .content(move |b| {
            let branches = b.signal(None::<Vec<String>>);
            let id = thread.clone();
            b.spawn("List git branches", move |task| async move {
                let Some(fetch) = task.write(|w| app.runtime(w)) else {
                    return;
                };
                let result = fetch.workspace_branches(&id).await;
                task.write(|w| match result {
                    Ok(names) => w.set(branches, Some(names)),
                    Err(error) => {
                        w.set(branches, Some(Vec::new()));
                        app.report(w, error);
                    }
                });
            });
            let rows = b.derive_list(move |r| {
                r.with(branches, |branches| {
                    branches
                        .iter()
                        .flatten()
                        .map(|name| (name.clone(), name.clone()))
                        .collect()
                })
            });
            let target = thread.clone();
            col()
                .overflow_y(Overflow::Scroll)
                .child(show(
                    move |r| r.len(rows) == 0,
                    move |_| {
                        text(move |r: &mut ReadCx<'_>| {
                            if r.with(branches, Option::is_none) {
                                "Loading branches…"
                            } else {
                                "No local branches"
                            }
                        })
                        .p(SPACE_2)
                        .text_color(ColorToken::TextMuted)
                    },
                ))
                .child(each(rows, move |_, name, _| {
                    let target = target.clone();
                    let name = name.clone();
                    nav_row(text(&name))
                        .test_id(format!("composer-branch-option-{name}"))
                        .on_press(move |w| {
                            let runtime = app.runtime(w);
                            let id = target.clone();
                            let name = name.clone();
                            w.set(open, false);
                            app.run(
                                w,
                                "Switch branch",
                                async move {
                                    runtime.switch_workspace_branch(&id, name).await?;
                                    let diff =
                                        runtime.workspace_diff(&id, DiffScope::Uncommitted).await?;
                                    Ok::<_, octoii_client::Error>((id, diff))
                                },
                                move |w, (id, diff)| {
                                    w.update(app.workspace_info, |known| {
                                        known.insert(id, Arc::new(diff));
                                    });
                                },
                            );
                        })
                }))
        })
        .build(b)
}
