use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, PickerOptions, Size, button, button_part, choice_row, combobox,
    headless::{Choice, Selection},
    popover,
};
use octoii_core::{llm::ReasoningEffort, permissions::Mode};

use crate::{App, design::keyed_by, details};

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

pub(super) fn model_picker(b: &mut BuildCx<'_>, app: App, model: Signal<String>) -> View {
    let choices = b.derive_list(move |r| {
        r.with(app.composer.models, |models| {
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
        let compact = r.get(app.layout.compact);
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
            .style_with(move |r, p| {
                p.max_w(if r.get(app.layout.compact) {
                    121.0
                } else {
                    173.0
                })
            })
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
                move |r| matches!(visibility, PickerLabels::Always) || !r.get(app.layout.compact),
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

pub(super) fn mode_picker(b: &mut BuildCx<'_>, app: App, mode: Signal<Mode>) -> El {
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
