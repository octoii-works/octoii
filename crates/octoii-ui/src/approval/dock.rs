use std::path::Path;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Size, button, parts::button_part, text_area, text_field};
use octara_markdown::{MarkdownConfig, markdown_with};
use octoii_core::agent::{ApprovalDecision, ApprovalKind, ApprovalRequest, ToolEffectInput};

use super::{
    RequestKey, answer_text, arguments_json, can_always, nonblank_argument, shortcut_decision,
    tool_action,
};
use crate::{
    App,
    design::{
        code::code_block,
        popups::popover,
        tokens::{CONTROL_SM, RADIUS_COMPOSER, SPACE_2, SPACE_4},
    },
    theme::WELL,
};

pub(crate) fn ask_dock(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    request: ApprovalRequest,
) -> El {
    let approval = Approval {
        app,
        key: RequestKey {
            thread: thread.to_owned(),
            request: request.id,
        },
        text: b.signal(String::new()),
        submitting: b.signal(false).into(),
    };
    match request.kind {
        ApprovalKind::Question { prompt, .. } => question(b, approval, &prompt),
        ApprovalKind::ToolCalls(calls) => permission(b, approval, &calls, request.review_reason),
    }
}

#[derive(Clone)]
struct Approval {
    app: App,
    key: RequestKey,
    text: Signal<String>,
    submitting: Binding<bool>,
}

#[derive(Clone, Copy)]
enum Answer {
    Omit,
    Optional,
    Required,
}

impl Approval {
    fn submit(&self, w: &mut WriteCx<'_>, decision: ApprovalDecision, content: Answer) -> bool {
        let current = w.read(|r| !self.submitting.get(r) && self.key.is_current(r, self.app));
        if !current {
            return false;
        }
        let answer = match content {
            Answer::Omit => None,
            Answer::Optional | Answer::Required => w.with(self.text, |text| answer_text(text)),
        };
        if matches!(content, Answer::Required) && answer.is_none() {
            return false;
        }
        self.submitting.set(w, true);
        let submitting = self.submitting;
        self.key.dispatch(w, self.app, decision, answer, move |w| {
            if submitting.is_alive(w) {
                submitting.set(w, false);
            }
        });
        true
    }

    fn action(
        &self,
        label: &'static str,
        id: &'static str,
        variant: ButtonVariant,
        decision: ApprovalDecision,
        content: Answer,
    ) -> El {
        let approval = self.clone();
        let submitting = self.submitting;
        let answer = self.text;
        button(label, Size::Sm, variant)
            .test_id(id)
            .px(11.0)
            .py(0.0)
            .min_h(CONTROL_SM)
            .shrink(0.0)
            .text_size(12.0)
            .disabled(move |r: &mut ReadCx<'_>| {
                submitting.get(r)
                    || (matches!(content, Answer::Required)
                        && r.with(answer, |answer| answer.trim().is_empty()))
            })
            .on_press(move |w| {
                approval.submit(w, decision, content);
            })
    }
}

fn question(b: &mut BuildCx<'_>, approval: Approval, prompt: &str) -> El {
    let submitting = approval.submitting;
    let submit = approval.clone();
    card("Question", icons::MESSAGE_SQUARE)
        .child(
            markdown_with(
                b,
                prompt,
                MarkdownConfig::document().parse_options(crate::prose::parse_options()),
            )
            .test_id("ask-prompt")
            .max_h(150.0)
            .overflow_y(Overflow::Scroll),
        )
        .child(
            text_area(approval.text.into())
                .test_id("ask-answer")
                .label("Answer")
                .placeholder("Your answer")
                .rows(1, 4)
                .disabled(move |r: &mut ReadCx<'_>| submitting.get(r))
                .submit_on_enter()
                .on_submit(move |w| {
                    submit.submit(w, ApprovalDecision::Approve, Answer::Required);
                }),
        )
        .child(
            row()
                .justify(JustifyContent::End)
                .gap(6.0)
                .child(approval.action(
                    "Skip",
                    "ask-deny",
                    ButtonVariant::Secondary,
                    ApprovalDecision::Deny,
                    Answer::Omit,
                ))
                .child(approval.action(
                    "Reply",
                    "ask-allow",
                    ButtonVariant::Primary,
                    ApprovalDecision::Approve,
                    Answer::Required,
                )),
        )
}

fn permission(
    b: &mut BuildCx<'_>,
    approval: Approval,
    calls: &[ToolEffectInput],
    review: Option<String>,
) -> El {
    let title = match calls {
        [] => "Allow this request?".to_owned(),
        [call] => prompt(call),
        _ => format!("Allow these {} actions?", calls.len()),
    };
    let mut preview = col()
        .gap(7.0)
        .min_w(0.0)
        .max_h(180.0)
        .overflow_y(Overflow::Scroll);
    for (index, call) in calls.iter().enumerate() {
        let title = (calls.len() > 1).then(|| prompt(call));
        preview = preview.child(effect(b, &approval, index, call, title));
    }
    let submitting = approval.submitting;
    card(title, icons::SHIELD_QUESTION_MARK)
        .child(preview)
        .children(
            review
                .filter(|reason| !reason.trim().is_empty())
                .map(|reason| {
                    col()
                        .test_id("ask-review")
                        .gap(2.0)
                        .text_color(ColorToken::TextMuted)
                        .max_h(92.0)
                        .overflow_y(Overflow::Scroll)
                        .child(text("Auto Reviewer").text_size(11.0).text_weight(500))
                        .child(
                            markdown_with(
                                b,
                                &reason,
                                MarkdownConfig::document()
                                    .parse_options(crate::prose::parse_options()),
                            )
                            .text_size(12.0),
                        )
                }),
        )
        .child(
            row()
                .test_id("ask-actions")
                .align(AlignItems::Center)
                .gap(6.0)
                .min_w(0.0)
                .child(
                    text_field(approval.text.into())
                        .test_id("ask-deny-reason")
                        .label("What to do instead")
                        .placeholder("What to do instead (optional)")
                        .disabled(move |r: &mut ReadCx<'_>| submitting.get(r))
                        .min_w(0.0)
                        .basis(0.0)
                        .grow(1.0)
                        .min_h(CONTROL_SM)
                        .text_size(12.0)
                        .px(10.0)
                        .py(5.0)
                        .bg(WELL),
                )
                .child(
                    approval
                        .action(
                            "Deny",
                            "ask-deny",
                            ButtonVariant::Secondary,
                            ApprovalDecision::Deny,
                            Answer::Optional,
                        )
                        .tooltip("Deny (N)")
                        .on_key(shortcuts(&approval, calls)),
                )
                .child(
                    approval
                        .action(
                            "Allow",
                            "ask-allow",
                            ButtonVariant::Primary,
                            ApprovalDecision::Approve,
                            Answer::Omit,
                        )
                        .tooltip("Allow once (Y)")
                        .on_key(shortcuts(&approval, calls)),
                )
                .children((!calls.is_empty()).then(|| more(b, &approval, calls))),
        )
}

fn more(b: &mut BuildCx<'_>, approval: &Approval, calls: &[ToolEffectInput]) -> El {
    let open = b.signal(false);
    let submitting = approval.submitting;
    let approval = approval.clone();
    let in_project = can_always(calls);
    let trigger = button_part(
        el().child(icon(icons::ELLIPSIS.into()).size(14.0).a11y_hidden()),
        Size::Sm,
        ButtonVariant::Secondary,
    )
    .size(CONTROL_SM)
    .min_h(CONTROL_SM)
    .shrink(0.0)
    .p(0.0)
    .label("More ways to answer")
    .tooltip("More ways to answer")
    .disabled(move |r: &mut ReadCx<'_>| submitting.get(r))
    .on_key(shortcuts(&approval, calls));
    popover(
        "ask-more",
        open.into(),
        Placement::ABOVE.align(Align::End).fit(true),
        trigger,
        move |_| {
            col()
                .child(
                    approval
                        .action(
                            "Allow in this thread",
                            "ask-for-thread",
                            ButtonVariant::Ghost,
                            ApprovalDecision::ForThread,
                            Answer::Omit,
                        )
                        .tooltip("Allow in this thread (A)")
                        .on_press(move |w| w.set(open, false)),
                )
                .children(in_project.then(|| {
                    approval
                        .action(
                            "Always allow",
                            "ask-always",
                            ButtonVariant::Ghost,
                            ApprovalDecision::Always,
                            Answer::Omit,
                        )
                        .on_press(move |w| w.set(open, false))
                }))
        },
    )
}

fn shortcuts(
    approval: &Approval,
    calls: &[ToolEffectInput],
) -> impl Fn(&mut WriteCx<'_>, &KeyEvent) -> bool + 'static {
    let approval = approval.clone();
    let has_calls = !calls.is_empty();
    move |w, event| match shortcut_decision(event) {
        Some(ApprovalDecision::Approve) => {
            approval.submit(w, ApprovalDecision::Approve, Answer::Omit)
        }
        Some(ApprovalDecision::Deny) => {
            approval.submit(w, ApprovalDecision::Deny, Answer::Optional)
        }
        Some(ApprovalDecision::ForThread) if has_calls => {
            approval.submit(w, ApprovalDecision::ForThread, Answer::Omit)
        }
        _ => false,
    }
}

fn effect(
    b: &mut BuildCx<'_>,
    approval: &Approval,
    index: usize,
    input: &ToolEffectInput,
    title: Option<String>,
) -> El {
    let command = nonblank_argument(input, "command").or_else(|| nonblank_argument(input, "line"));
    let target = ["path", "url", "target", "title", "id", "query"]
        .into_iter()
        .find_map(|key| nonblank_argument(input, key));
    let cwd = working_directory(b, approval.app, input);
    let expanded = b.signal(false);
    let details_id = format!("ask-effect-{index}-details");
    let arguments = arguments_json(input);
    let mut preview = col()
        .test_id(format!("ask-effect-{index}"))
        .min_w(0.0)
        .gap(2.0);
    if index > 0 {
        preview = preview
            .pt(6.0)
            .child(el().h(1.0).mb(3.0).bg(ColorToken::Border).a11y_hidden());
    }
    preview = preview.children(title.map(|title| text(title).text_size(12.0).text_weight(500)));
    let terminal_input = match tool_action(input) {
        ("terminal", Some("write")) => nonblank_argument(input, "data"),
        _ => None,
    };
    if let Some(command) = command.or(terminal_input) {
        preview = preview.child(
            text(command)
                .test_id(format!("ask-effect-{index}-command"))
                .text_family(FontFamilyToken::Mono)
                .text_size(12.0)
                .max_lines(2)
                .text_wrap(TextWrap::Words),
        );
    }
    if let Some(target) = target {
        preview = preview.child(
            text(target)
                .test_id(format!("ask-effect-{index}-target"))
                .text_size(12.0)
                .max_lines(2)
                .text_wrap(TextWrap::Words),
        );
    }
    if let Some(cwd) = cwd {
        preview = preview.child(
            text(cwd)
                .test_id(format!("ask-effect-{index}-cwd"))
                .text_size(12.0)
                .text_color(ColorToken::TextMuted)
                .text_overflow(TextOverflow::Ellipsis),
        );
    }
    let app = approval.app;
    let tool = input.call.name.clone();
    preview
        .child(
            button_part(
                row()
                    .align(AlignItems::Center)
                    .gap(4.0)
                    .child(keyed(
                        move |r| r.get(expanded),
                        |_, expanded| {
                            let glyph = if *expanded {
                                icons::CHEVRON_DOWN
                            } else {
                                icons::CHEVRON_RIGHT
                            };
                            icon(glyph.into()).size(11.0).a11y_hidden()
                        },
                    ))
                    .child(text("Details")),
                Size::Sm,
                ButtonVariant::Ghost,
            )
            .test_id(format!("{details_id}-toggle"))
            .controls(details_id.clone())
            .expanded(expanded)
            .align_self(AlignItems::Start)
            .min_h(22.0)
            .pl(0.0)
            .pr(6.0)
            .py(0.0)
            .text_size(12.0)
            .text_color(ColorToken::TextMuted)
            .on_press(move |w| w.update(expanded, |value| *value = !*value)),
        )
        .child(show(
            move |r| r.get(expanded),
            move |_| {
                col()
                    .id(details_id.clone())
                    .test_id(details_id.clone())
                    .child(
                        text(tool.clone())
                            .text_size(11.0)
                            .text_color(ColorToken::TextMuted),
                    )
                    .child(code_block(app, arguments.clone()))
            },
        ))
}

fn working_directory(b: &mut BuildCx<'_>, app: App, input: &ToolEffectInput) -> Option<String> {
    let cwd = nonblank_argument(input, "cwd");
    let root = input.workspace_id.as_ref().and_then(|id| {
        b.read(|r| {
            r.with(app.data.catalog, |catalog| {
                catalog
                    .workspaces
                    .get(id)
                    .map(|workspace| workspace.root_path.clone())
            })
        })
    });
    match (root, cwd) {
        (Some(root), Some(cwd)) => Some(Path::new(&root).join(cwd).display().to_string()),
        (Some(root), None) => Some(root),
        (None, cwd) => cwd.map(str::to_owned),
    }
}

fn prompt(input: &ToolEffectInput) -> String {
    match tool_action(input) {
        ("shell", Some("run") | None) => "Run this command?".into(),
        ("shell", Some("cancel")) => "Cancel this command?".into(),
        ("terminal", Some("open")) => "Open a terminal?".into(),
        ("terminal", Some("write")) => "Send input to this terminal?".into(),
        ("terminal", Some("resize")) => "Resize this terminal?".into(),
        ("terminal", Some("close")) => "Close this terminal?".into(),
        ("read", _) => "Read this file?".into(),
        ("write", _) => "Write this file?".into(),
        ("edit", _) => "Edit this file?".into(),
        ("web_fetch", _) => "Fetch this page?".into(),
        ("web_search", _) => "Search the web?".into(),
        (name, Some(action)) => format!("Allow {name} to {}?", action.replace('_', " ")),
        (name, None) => format!("Allow {name}?"),
    }
}

fn card(title: impl Into<String>, glyph: icons::LucideIcon) -> El {
    let title = title.into();
    let light_shadow = BoxShadow::new(0.0, 2.0, Color::new([0.0, 0.0, 0.0, 0.05]))
        .blur_radius(12.0)
        .spread_radius(-2.0);
    let dark_shadow = BoxShadow::new(0.0, 4.0, Color::new([0.0, 0.0, 0.0, 0.22]))
        .blur_radius(18.0)
        .spread_radius(-4.0);
    col()
        .test_id("ask-dock")
        .role(Role::Group)
        .label(title.clone())
        .min_w(0.0)
        .gap(SPACE_2)
        .p(SPACE_4)
        .rounded(RADIUS_COMPOSER)
        .border(1.0)
        .bg(ColorToken::Surface)
        .border_color(ColorToken::Border.alpha(0.72))
        .shadow(vec![light_shadow])
        .when(When::Dark, |style| {
            style
                .bg(WELL)
                .border_color(ColorToken::Border.alpha(0.55))
                .shadow(vec![dark_shadow])
        })
        .child(
            row()
                .align(AlignItems::Center)
                .gap(SPACE_2)
                .child(
                    icon(glyph.into())
                        .size(15.0)
                        .shrink(0.0)
                        .text_color(ColorToken::Warning)
                        .a11y_hidden(),
                )
                .child(
                    text(title)
                        .min_w(0.0)
                        .text_wrap(TextWrap::Words)
                        .text_size(13.5)
                        .text_weight(500),
                ),
        )
}
