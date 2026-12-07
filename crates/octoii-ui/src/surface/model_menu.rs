//! The Composer's model picker displays choices from the daemon's authorized
//! provider catalogue and sends selections for the exact idle Proc.

use std::fmt;

use octara::prelude::*;
use octara_kit::{ControlSize, OverlayExt, button, text_field};
use octoii_client::rpc::{ModelInfo, ModelSelection};
use octoii_core::{ProcInstance, llm::ReasoningEffort};

use crate::{
    chrome::{Intent, Shell},
    design::tokens::{CLAMPED_SCROLL_X, CLAMPED_SCROLL_Y},
};

pub(super) fn view(
    b: &mut BuildCx<'_>,
    shell: Shell,
    instance: ProcInstance,
    provider: ReadSignal<String>,
    builtin: ReadSignal<bool>,
    idle: ReadSignal<bool>,
    editable: ReadSignal<bool>,
) -> El {
    b.watch(
        move |r| r.get(builtin) && r.get(idle),
        move |w, ready, _| {
            if *ready {
                shell.post(w, Intent::InspectModel { instance });
            }
        },
    );
    let visible = b.signal(false);
    let open = b.binding(
        move |r| r.get(visible),
        move |w, open| {
            if !open || shell.post(w, Intent::InspectModel { instance }) {
                w.set_if_changed(visible, open);
            }
        },
    );
    let label = move |r: &mut ReadCx<'_>| {
        shell.model_info(r, instance).map_or_else(
            || r.get(provider),
            |info| {
                let mut label = info.selected.reference.split_once('/').map_or_else(
                    || info.selected.reference.clone(),
                    |(provider, model)| format!("{provider} · {model}"),
                );
                if let Some(effort) = info.selected.effort {
                    label.push_str(" · ");
                    label.push_str(effort_label(effort));
                }
                label
            },
        )
    };
    let context_usage = move |r: &mut ReadCx<'_>| {
        shell
            .model_info(r, instance)
            .and_then(|info| info.context_percent)
    };
    let picker = button(label)
        .label("Model and effort")
        .ghost()
        .pill()
        .control_size(ControlSize::Small)
        .test_id("agent-provider")
        .build()
        .min_height(24)
        .padding(Edges::xy(8, 0))
        .font(Font::Caption)
        .font_weight(Weight::Regular)
        .foreground(ColorToken::LabelSecondary)
        .hover(|style| {
            style
                .background(ColorToken::FillHover)
                .foreground(ColorToken::Label)
        })
        .popover(open, move |popover| {
            popover.content(move |b| contents(b, shell, instance, visible, editable))
        });
    let ctx_badge = text(move |r: &mut ReadCx<'_>| {
        context_usage(r).map_or_else(String::new, |percent| format!("{percent}% ctx"))
    })
    .font(Font::Caption)
    .monospaced_digits(true)
    .style_with(move |r, style| {
        style.foreground(if context_usage(r).is_some_and(|percent| percent >= 80) {
            ColorToken::Warning
        } else {
            ColorToken::LabelTertiary
        })
    })
    .select_none()
    .visible_when(move |r: &mut ReadCx<'_>| r.get(builtin) && context_usage(r).is_some());
    hstack()
        .min_width(0)
        .align(Align::Center)
        .spacing(6)
        .child(picker.visible_when(move |r: &mut ReadCx<'_>| r.get(builtin)))
        .child(ctx_badge)
        .child(
            text(provider)
                .font(Font::Caption)
                .foreground(ColorToken::LabelSecondary)
                .truncate()
                .visible_when(move |r: &mut ReadCx<'_>| !r.get(builtin)),
        )
}

fn contents(
    b: &mut BuildCx<'_>,
    shell: Shell,
    instance: ProcInstance,
    visible: Signal<bool>,
    editable: ReadSignal<bool>,
) -> El {
    let query = b.signal(String::new());
    let select = move |w: &mut WriteCx<'_>, selection| {
        if w.get(editable)
            && shell.post(
                w,
                Intent::SelectModel {
                    instance,
                    selection,
                },
            )
        {
            w.set(visible, false);
        }
    };
    vstack()
        .child(
            text_field(query.into())
                .label("Find model")
                .placeholder("Find model"),
        )
        .child(keyed(
            move |r| Models {
                info: shell.model_info(r, instance),
                query: r.get(query).to_lowercase(),
            },
            move |_, view| {
                let Some(info) = &view.info else {
                    return text("Model details unavailable");
                };
                let mut contents = vstack()
                    .min_width(0)
                    .scroll(Axis::Vertical)
                    .scroll_policy(CLAMPED_SCROLL_Y);
                let selected = info.selected.reference.clone();
                if let Some(choice) = info
                    .choices
                    .iter()
                    .find(|choice| choice.reference == selected)
                    && !choice.efforts.is_empty()
                {
                    let reference = selected.clone();
                    contents = contents.child(
                        hstack()
                            .scroll(Axis::Horizontal)
                            .scroll_policy(CLAMPED_SCROLL_X)
                            .child(
                                button("Default effort")
                                    .ghost()
                                    .control_size(ControlSize::Small)
                                    .disabled(move |r: &mut ReadCx<'_>| !r.get(editable))
                                    .on_tap(move |w| {
                                        select(
                                            w,
                                            ModelSelection {
                                                reference: reference.clone(),
                                                effort: None,
                                            },
                                        )
                                    }),
                            )
                            .children(choice.efforts.iter().copied().map(|effort| {
                                let reference = selected.clone();
                                button(effort_label(effort))
                                    .ghost()
                                    .control_size(ControlSize::Small)
                                    .disabled(move |r: &mut ReadCx<'_>| !r.get(editable))
                                    .on_tap(move |w| {
                                        select(
                                            w,
                                            ModelSelection {
                                                reference: reference.clone(),
                                                effort: Some(effort),
                                            },
                                        )
                                    })
                            })),
                    );
                }
                contents.children(
                    info.choices
                        .iter()
                        .filter(|choice| {
                            view.query.is_empty()
                                || choice.reference.to_lowercase().contains(&view.query)
                                || choice.label.to_lowercase().contains(&view.query)
                        })
                        .map(|choice| {
                            let reference = choice.reference.clone();
                            let label = if reference == selected {
                                format!("✓ {}", choice.label)
                            } else {
                                choice.label.clone()
                            };
                            button(label)
                                .ghost()
                                .control_size(ControlSize::Small)
                                .disabled(move |r: &mut ReadCx<'_>| !r.get(editable))
                                .on_tap(move |w| {
                                    select(
                                        w,
                                        ModelSelection {
                                            reference: reference.clone(),
                                            effort: None,
                                        },
                                    )
                                })
                        }),
                )
            },
        ))
}

#[derive(PartialEq)]
struct Models {
    info: Option<ModelInfo>,
    query: String,
}

impl fmt::Display for Models {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("authorized-models")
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
