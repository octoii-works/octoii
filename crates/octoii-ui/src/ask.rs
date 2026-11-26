use std::path::Path;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, Size, button, button_part, markdown::markdown, popover, text_area, text_field,
};
use octoii_core::{
    agent::{ApprovalDecision, ApprovalKind, ApprovalRequest, ApprovalResolution, ToolEffectInput},
    llm::ToolCall,
};

use crate::{App, theme::WELL, thread::code_block};

pub(crate) fn ask_dock(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    request: ApprovalRequest,
) -> El {
    let approval = Approval {
        app,
        thread: thread.to_owned(),
        request: request.id,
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
    thread: String,
    request: String,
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
        let current = w.read(|r| {
            !self.submitting.get(r)
                && self.app.data.thread(r, &self.thread).is_some_and(|thread| {
                    thread
                        .pending_approval
                        .as_ref()
                        .is_some_and(|request| request.id == self.request)
                })
        });
        if !current {
            return false;
        }
        let answer = match content {
            Answer::Omit => None,
            Answer::Optional | Answer::Required => w.with(self.text, |text| {
                let text = text.trim();
                (!text.is_empty()).then(|| text.to_owned())
            }),
        };
        if matches!(content, Answer::Required) && answer.is_none() {
            return false;
        }
        self.submitting.set(w, true);
        let runtime = self.app.runtime(w);
        let resolution = ApprovalResolution {
            id: self.request.clone(),
            decision,
            answer,
        };
        let thread = self.thread.clone();
        let app = self.app;
        let submitting = self.submitting;
        w.spawn_in(app.scope, "Resolve approval", move |task| async move {
            if let Err(error) = runtime.resolve_approval(&thread, resolution).await {
                task.write(|w| {
                    if submitting.is_alive(w) {
                        submitting.set(w, false);
                    }
                    app.report(w, error);
                });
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
            .px(7.0)
            .py(1.0)
            .min_h(24.0)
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
            markdown(b, prompt)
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
        [call] => prompt(&call.call),
        _ => format!("Allow these {} actions?", calls.len()),
    };
    let mut preview = col()
        .gap(7.0)
        .min_w(0.0)
        .max_h(180.0)
        .overflow_y(Overflow::Scroll);
    for (index, call) in calls.iter().enumerate() {
        let title = (calls.len() > 1).then(|| prompt(&call.call));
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
                        .child(markdown(b, &reason).text_size(12.0))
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
                        .text_size(12.0)
                        .px(10.0)
                        .py(6.0)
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
    let in_project = calls.iter().all(|call| call.workspace_id.is_some());
    let trigger = button_part(
        el().child(icon(icons::ELLIPSIS.into()).size(14.0).a11y_hidden()),
        Size::Sm,
        ButtonVariant::Secondary,
    )
    .size(24.0)
    .min_h(24.0)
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
    let thread = (!calls.is_empty()).then_some(ApprovalDecision::ForThread);
    move |w, event| {
        if event.repeat || !event.modifiers.difference(Modifiers::SHIFT).is_empty() {
            return false;
        }
        match event.key {
            Key::Char('y' | 'Y') => approval.submit(w, ApprovalDecision::Approve, Answer::Omit),
            Key::Char('n' | 'N') => approval.submit(w, ApprovalDecision::Deny, Answer::Optional),
            Key::Char('a' | 'A') => {
                thread.is_some_and(|decision| approval.submit(w, decision, Answer::Omit))
            }
            _ => false,
        }
    }
}

fn effect(
    b: &mut BuildCx<'_>,
    approval: &Approval,
    index: usize,
    input: &ToolEffectInput,
    title: Option<String>,
) -> El {
    let call = &input.call;
    let command = call_field(call, "command").or_else(|| call_field(call, "line"));
    let target = ["path", "url", "target", "title", "id", "query"]
        .into_iter()
        .find_map(|key| call_field(call, key));
    let cwd = working_directory(b, approval.app, input);
    let expanded = b.signal(false);
    let details_id = format!("ask-effect-{index}-details");
    let arguments = serde_json::to_string_pretty(&call.arguments).expect("tool arguments are JSON");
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
    let terminal_input = match (call.name.as_str(), call_field(call, "action")) {
        ("terminal", Some("write")) => call_field(call, "data"),
        _ => None,
    };
    if let Some(command) = command.or(terminal_input) {
        let app = approval.app;
        preview = preview.child(
            text(command)
                .test_id(format!("ask-effect-{index}-command"))
                .style_with(move |r, style| style.text_family(app.code_family(r)))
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
    let tool = call.name.clone();
    preview
        .child(
            button_part(
                row()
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

fn call_field<'a>(call: &'a ToolCall, key: &str) -> Option<&'a str> {
    call.arguments
        .get(key)?
        .as_str()
        .filter(|value| !value.trim().is_empty())
}

fn working_directory(b: &mut BuildCx<'_>, app: App, input: &ToolEffectInput) -> Option<String> {
    let call = &input.call;
    let cwd = call_field(call, "cwd");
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

fn prompt(call: &ToolCall) -> String {
    let name = call.name.as_str();
    match (name, call_field(call, "action")) {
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
    col()
        .test_id("ask-dock")
        .role(Role::Group)
        .label(title.clone())
        .min_w(0.0)
        .gap(7.0)
        .p(16.0)
        .rounded(RadiusToken::Lg)
        .border(1.0)
        .border_color(ColorToken::Border)
        .bg(WELL)
        .child(
            row()
                .align(AlignItems::Center)
                .gap(8.0)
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
                        .text_size(13.0)
                        .text_weight(500),
                ),
        )
}
