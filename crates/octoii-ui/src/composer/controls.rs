use std::sync::Arc;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopupOptions, popover};
use octoii_client::workspace::DiffScope;
use octoii_core::{llm::ReasoningEffort, permissions::Mode};

use crate::{
    App, bridge,
    design::{
        keyed_by,
        menus::{ChoiceItem, ChoiceMenu, style_overlay_panel},
        primitives::{GhostTrigger, Pill, PillRow},
    },
};

use super::utility::{BELT_HEIGHT, belt_control};

pub(super) const MODEL_MAX_WIDTH: f32 = 180.0;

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
) -> El {
    let items = b.memo(move |r| {
        r.with(app.composer.models, |models| {
            models
                .iter()
                .map(|entry| {
                    let provider = split_model_id(&entry.id).0.map(provider_label);
                    let context = entry.context_length.map(compact_context);
                    let detail = match (provider, context) {
                        (Some(provider), Some(context)) => Some(format!("{provider} · {context}")),
                        (Some(provider), None) => Some(provider.to_owned()),
                        (None, Some(context)) => Some(context),
                        (None, None) => None,
                    };
                    let mut item = ChoiceItem::new(entry.id.clone(), entry.id.clone());
                    if let Some(detail) = detail {
                        item = item.detail(detail);
                    }
                    item
                })
                .collect::<Vec<_>>()
        })
    });
    let selected = b.binding(
        move |r| r.with(model, |model| (!model.is_empty()).then(|| model.clone())),
        move |w, choice| w.set(model, choice.unwrap_or_default()),
    );
    ChoiceMenu::reactive(
        "composer-model",
        "Model",
        move |_| {
            belt_control(GhostTrigger::new(label).mono().build())
                .px_0()
                .max_w(MODEL_MAX_WIDTH)
                .label("Model")
                .tooltip("Model for the next turn")
                .a11y_value(label)
        },
        items,
        selected,
    )
    .placement(Placement::ABOVE.align(Align::End).fit(true))
    .placeholder("Search models…")
    .width(380.0)
    .max_height(310.0)
    .build(b)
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
    b.memo(move |r| r.get(effort).map_or("auto", effort_short_label).to_owned())
}

pub(super) fn effort_picker(
    b: &mut BuildCx<'_>,
    app: App,
    model: Signal<String>,
    effort: ReadSignal<Option<ReasoningEffort>>,
    label: ReadSignal<String>,
) -> El {
    let hint = "Reasoning effort for the default model";
    let items = [
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::Max,
    ]
    .into_iter()
    .map(|option| ChoiceItem::new(effort_key(option), effort_label(option)))
    .collect::<Vec<_>>();
    let selected = b.binding(
        move |r| r.get(effort).map(effort_key),
        move |w, choice: Option<&'static str>| {
            if let Some(option) = choice.and_then(effort_from_key) {
                let model = w.get(model);
                app.set_effort(w, model, option);
            }
        },
    );
    ChoiceMenu::new(
        "composer-effort",
        "Reasoning effort",
        move |_| {
            belt_control(GhostTrigger::new(label).mono().build())
                .px_0()
                .label(hint)
                .tooltip(hint)
                .a11y_value(label)
        },
        items,
        selected,
    )
    .placement(Placement::ABOVE.align(Align::End).fit(true))
    .width(148.0)
    .build(b)
}

fn effort_key(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
        ReasoningEffort::Max => "max",
    }
}

fn effort_from_key(key: &str) -> Option<ReasoningEffort> {
    match key {
        "none" => Some(ReasoningEffort::None),
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" => Some(ReasoningEffort::Xhigh),
        "max" => Some(ReasoningEffort::Max),
        _ => None,
    }
}

fn effort_short_label(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal => "min",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "med",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
        ReasoningEffort::Max => "max",
    }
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
    let label = b.memo(move |r| mode_short_label(r.get(mode)).to_owned());
    let items = [Mode::Default, Mode::Auto, Mode::FullAccess, Mode::Plan]
        .into_iter()
        .map(|option| ChoiceItem::new(mode_key(option), mode_label(option)))
        .collect::<Vec<_>>();
    let selected = b.binding(
        move |r| Some(mode_key(r.get(mode))),
        move |w, choice: Option<&'static str>| {
            if let Some(option) = choice.and_then(mode_from_key) {
                w.set(mode, option);
            }
        },
    );
    ChoiceMenu::new(
        "composer-mode",
        "Permission mode",
        move |_| {
            belt_control(GhostTrigger::new(label).mono().build())
                .px_0()
                .text_color(move |r: &mut ReadCx<'_>| mode_tone(r.get(mode)))
                .label("Permission mode")
                .tooltip("Permission mode")
                .a11y_value(label)
        },
        items,
        selected,
    )
    .placement(Placement::ABOVE.align(Align::End).fit(true))
    .width(148.0)
    .build(b)
}

fn mode_key(mode: Mode) -> &'static str {
    match mode {
        Mode::Default => "default",
        Mode::Auto => "auto",
        Mode::FullAccess => "full",
        Mode::Plan => "plan",
    }
}

fn mode_from_key(key: &str) -> Option<Mode> {
    match key {
        "default" => Some(Mode::Default),
        "auto" => Some(Mode::Auto),
        "full" => Some(Mode::FullAccess),
        "plan" => Some(Mode::Plan),
        _ => None,
    }
}

fn mode_short_label(mode: Mode) -> &'static str {
    mode_key(mode)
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
    let items = b.memo(move |r| {
        let local = app.local_device(r);
        let mut choices = vec![ChoiceItem::new(String::new(), "Personal")];
        r.with(app.data.catalog, |catalog| {
            choices.extend(catalog.workspaces.values().filter_map(|workspace| {
                let (host, checkout) = workspace.select_checkout(local)?;
                let place = if host == local { "Local" } else { "Remote" };
                Some(
                    ChoiceItem::new(workspace.id.clone(), workspace.name.clone())
                        .detail(format!("{place} · {}", checkout.root_path)),
                )
            }));
        });
        choices
    });
    let caption = b.memo(move |r| {
        let current = r.get(app.composer.workspace);
        match current {
            None => "Personal".to_owned(),
            Some(id) => r.with(app.data.catalog, |catalog| {
                catalog
                    .workspaces
                    .get(&id)
                    .map(|ws| ws.name.clone())
                    .unwrap_or_else(|| "Personal".to_owned())
            }),
        }
    });
    let selected = b.binding(
        move |r| Some(r.get(app.composer.workspace).unwrap_or_default()),
        move |w, choice| w.set(app.composer.workspace, choice.filter(|id| !id.is_empty())),
    );
    ChoiceMenu::reactive(
        "new-thread-workspace",
        "Workspace",
        move |_| {
            Pill::chrome(caption)
                .leading_icon(icons::FOLDER)
                .trailing_icon(icons::CHEVRON_DOWN)
                .build()
                .label("Project or workspace")
                .a11y_value(caption)
        },
        items,
        selected,
    )
    .placement(Placement::BELOW.align(Align::Start).fit(true))
    .placeholder("Search workspaces…")
    .width(320.0)
    .build(b)
    .into_view()
}

pub(super) fn branch_status(b: &mut BuildCx<'_>, app: App) -> El {
    let info = b.memo(move |r| {
        let thread = r.get(app.layout.current)?;
        let workspace = app.data.workspace(r, &thread)?;
        let this_device = app.local_device(r);
        let (host_device, _) = workspace.select_checkout(this_device)?;
        let local = host_device == this_device;
        let branch = r.with(app.workspace_info, |workspaces| {
            workspaces.get(&thread).and_then(|diff| diff.branch.clone())
        });
        let host = (!local).then(|| bridge::host_name(r, app, &workspace));
        Some((thread, branch, host))
    });
    el().min_w(0.0).child(keyed_by(
        "workspace-environment",
        move |r| r.get(info),
        move |b, info| {
            let Some((thread, branch, host)) = info else {
                return el();
            };
            row()
                .test_id("composer-environment")
                .align(AlignItems::Center)
                .gap(5.0)
                .min_w(0.0)
                .h(BELT_HEIGHT)
                .children(host.as_ref().map(|host| {
                    text(format!("{host} ·"))
                        .text_xs()
                        .text_family(FontFamilyToken::Mono)
                        .text_color(ColorToken::TextMuted)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                }))
                .child(branch_picker(b, app, thread, branch.as_deref()))
        },
    ))
}

fn toolbar_popup() -> PopupOptions {
    PopupOptions::default()
        .placement(Placement::ABOVE.align(Align::Start).fit(true))
        .width(265.0)
        .max_height(240.0)
}

fn branch_picker(b: &mut BuildCx<'_>, app: App, thread: &str, branch: Option<&str>) -> El {
    let open = b.signal(false);
    let thread = thread.to_owned();
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("composer-branches")
        .popup(toolbar_popup())
        .style_panel(style_overlay_panel)
        .trigger(
            belt_control(
                GhostTrigger::new(branch.unwrap_or("branch").to_owned())
                    .mono()
                    .build(),
            )
            .px_0()
            .max_w(160.0)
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
                        .p_2()
                        .text_color(ColorToken::TextMuted)
                    },
                ))
                .child(each(rows, move |_, name, _| {
                    let target = target.clone();
                    let name = name.clone();
                    PillRow::new(text(&name).text_sm())
                        .inset_plumb(false)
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
                        .build()
                }))
        })
        .build(b)
}
