use std::{path::Path, rc::Rc};

use octara::module::ModuleError;
use octara::prelude::*;
use octara_biometrics::{
    Authenticate, Authentication, BiometricCapability, GetBiometricCapability,
};
use octara_icons as icons;
use octara_kit::{ButtonVariant, button, text_area, text_field};
use octoii_client::{Error, ipc::ApprovalPresenceError};
use octoii_core::agent::{
    ApprovalDecision, ApprovalIntent, ApprovalKind, ApprovalRequest, ApprovalResolution,
    ToolEffectInput,
};

use super::{
    RequestKey, answer_text, arguments_json, can_always, nonblank_argument, shortcut_decision,
    tool_action,
};
use crate::{
    App,
    design::tokens::{CONTROL_SM, SPACE_2, SPACE_4},
    theme::WELL,
};

pub(crate) fn ask_dock(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    request: ApprovalRequest,
) -> El {
    let request = Rc::new(request);
    let approval = Approval {
        app,
        key: RequestKey {
            thread: thread.to_owned(),
            request: request.id.clone(),
        },
        request: Rc::clone(&request),
        text: b.signal(String::new()),
        submitting: b.signal(false),
        message: b.signal(None),
    };
    match &request.kind {
        ApprovalKind::Question { prompt, .. } => question(approval, prompt),
        ApprovalKind::ToolCalls(calls) => {
            permission(b, approval, calls, request.review_reason.clone())
        }
    }
}

#[derive(Clone)]
struct Approval {
    app: App,
    key: RequestKey,
    request: Rc<ApprovalRequest>,
    text: Signal<String>,
    submitting: Signal<bool>,
    message: Signal<Option<String>>,
}

#[derive(Clone, Copy)]
enum Answer {
    Omit,
    Optional,
    Required,
}

impl Approval {
    fn is_active(&self, w: &mut WriteCx<'_>) -> bool {
        w.try_get(self.submitting).is_some()
            && w.read(|r| self.key.is_presented(r, self.app) && self.key.is_current(r, self.app))
    }

    fn feedback(&self) -> View {
        let message = self.message;
        show(
            move |r| r.get(message).is_some(),
            move |_| {
                text(bind(move |r| r.get(message).unwrap_or_default()))
                    .test_id("ask-feedback")
                    .role(Role::Status)
                    .live(Live::Polite)
                    .text_size(12.0)
                    .text_color(ColorToken::TextMuted)
            },
        )
    }

    fn end_submission(&self, w: &mut WriteCx<'_>, message: Option<String>) {
        if w.try_get(self.submitting).is_some() {
            w.set(self.submitting, false);
            w.set(self.message, message);
        }
    }

    fn send(&self, w: &mut WriteCx<'_>, intent: ApprovalIntent) {
        let approval = self.clone();
        self.key.dispatch(w, self.app, intent, move |w, error| {
            let message = match error {
                Error::ApprovalPresence(ApprovalPresenceError::Cancelled) => None,
                Error::ApprovalPresence(error) => Some(error.to_string()),
                _ => Some("Could not send the decision. Try again.".into()),
            };
            approval.end_submission(w, message);
        });
    }

    fn authenticate(&self, w: &mut WriteCx<'_>, intent: ApprovalIntent) {
        let approval = self.clone();
        w.call_module(GetBiometricCapability, move |w, result| {
            if !approval.is_active(w) {
                return;
            }
            let message = match result {
                Ok(BiometricCapability::Available(_))
                    if approval.app.runtime(w).uses_resident_daemon() =>
                {
                    approval.send(w, intent);
                    return;
                }
                Ok(BiometricCapability::Available(_)) => {
                    w.call_module(
                        Authenticate::Native {
                            reason: "Confirm this Octoii tool approval".into(),
                        },
                        move |w, result| {
                            if !approval.is_active(w) {
                                return;
                            }
                            match result {
                                Ok(Authentication::NativeVerified) => approval.send(w, intent),
                                Err(ModuleError::Cancelled) => approval.end_submission(w, None),
                                _ => approval.end_submission(
                                    w,
                                    Some(ApprovalPresenceError::Rejected.to_string()),
                                ),
                            }
                        },
                    );
                    return;
                }
                Ok(BiometricCapability::NotEnrolled(_)) => {
                    "Enroll in device biometrics to allow this action."
                }
                Ok(BiometricCapability::LockedOut(_)) => "Device biometrics are locked.",
                _ => "Device biometrics are unavailable on this host.",
            };
            approval.end_submission(w, Some(message.into()));
        });
    }

    fn submit(&self, w: &mut WriteCx<'_>, decision: ApprovalDecision, content: Answer) -> bool {
        if !self.is_active(w) || w.get(self.submitting) {
            return false;
        }
        let answer = match content {
            Answer::Omit => None,
            Answer::Optional | Answer::Required => w.with(self.text, |text| answer_text(text)),
        };
        if matches!(content, Answer::Required) && answer.is_none() {
            return false;
        }
        let intent = match ApprovalIntent::new(
            &self.request,
            ApprovalResolution {
                id: self.request.id.clone(),
                decision,
                answer,
            },
        ) {
            Ok(intent) => intent,
            Err(_) => {
                w.set(
                    self.message,
                    Some("The request changed. Review the current request.".into()),
                );
                return false;
            }
        };
        w.set(self.submitting, true);
        w.set(self.message, None);
        // The projected request does not carry effect risk. Authenticate every tool allow.
        if decision.approves() && matches!(&self.request.kind, ApprovalKind::ToolCalls(_)) {
            self.authenticate(w, intent);
        } else {
            self.send(w, intent);
        }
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
        button(label)
            .sm()
            .variant(variant)
            .test_id(id)
            .px(11.0)
            .py(0.0)
            .min_h(CONTROL_SM)
            .shrink(0.0)
            .text_size(12.0)
            .disabled(move |r: &mut ReadCx<'_>| {
                r.get(submitting)
                    || (matches!(content, Answer::Required)
                        && r.with(answer, |answer| answer.trim().is_empty()))
            })
            .on_press(move |w| {
                approval.submit(w, decision, content);
            })
            .build()
    }
}

fn question(approval: Approval, prompt: &str) -> El {
    let submitting = approval.submitting;
    let submit = approval.clone();
    card("Agent question", icons::MESSAGE_SQUARE)
        .child(
            text(prompt)
                .test_id("ask-prompt")
                .text_wrap(TextWrap::Words)
                .max_h(150.0)
                .overflow_y(Overflow::Scroll),
        )
        .child(
            text("Your answer is shared with the agent.")
                .text_size(12.0)
                .text_color(ColorToken::TextMuted),
        )
        .child(approval.feedback())
        .child(
            text_area(approval.text.into())
                .test_id("ask-answer")
                .label("Answer")
                .placeholder("Your answer")
                .rows(1, 4)
                .disabled(move |r: &mut ReadCx<'_>| r.get(submitting))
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
                        .child(text(reason).text_wrap(TextWrap::Words).text_size(12.0))
                }),
        )
        .child(
            text("Device authentication is required to allow tools.")
                .text_size(12.0)
                .text_color(ColorToken::TextMuted),
        )
        .child(approval.feedback())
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
                        .disabled(move |r: &mut ReadCx<'_>| r.get(submitting))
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
                ),
        )
        .children((!calls.is_empty()).then(|| more(b, &approval, calls)))
}

fn more(b: &mut BuildCx<'_>, approval: &Approval, calls: &[ToolEffectInput]) -> El {
    let open = b.signal(false);
    let submitting = approval.submitting;
    let approval = approval.clone();
    let in_project = can_always(calls);
    col()
        .gap(SPACE_2)
        .child(
            button("More approval options")
                .sm()
                .ghost()
                .test_id("ask-more")
                .align_self(AlignItems::End)
                .disabled(move |r: &mut ReadCx<'_>| r.get(submitting))
                .on_press(move |w| w.update(open, |value| *value = !*value))
                .build()
                .expanded(open)
                .on_key(shortcuts(&approval, calls)),
        )
        .child(show(
            move |r| r.get(open),
            move |_| {
                row()
                    .wrap(FlexWrap::Wrap)
                    .justify(JustifyContent::End)
                    .gap(SPACE_2)
                    .child(approval.action(
                        "Allow in this thread",
                        "ask-for-thread",
                        ButtonVariant::Secondary,
                        ApprovalDecision::ForThread,
                        Answer::Omit,
                    ))
                    .children(in_project.then(|| {
                        approval.action(
                            "Always allow",
                            "ask-always",
                            ButtonVariant::Secondary,
                            ApprovalDecision::Always,
                            Answer::Omit,
                        )
                    }))
            },
        ))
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
    let tool = input.call.name.clone();
    preview
        .child(
            button("Details")
                .sm()
                .ghost()
                .leading(keyed(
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
                .test_id(format!("{details_id}-toggle"))
                .align_self(AlignItems::Start)
                .on_press(move |w| w.update(expanded, |value| *value = !*value))
                .build()
                .controls(details_id.clone())
                .expanded(expanded),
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
                    .child(
                        text(arguments.clone())
                            .text_family(FontFamilyToken::Mono)
                            .text_size(12.0)
                            .text_wrap(TextWrap::Words),
                    )
            },
        ))
}

fn working_directory(b: &mut BuildCx<'_>, app: App, input: &ToolEffectInput) -> Option<String> {
    let cwd = nonblank_argument(input, "cwd");
    let root = input.workspace_id.as_ref().and_then(|id| {
        b.read(|r| {
            let local = app.local_device(r);
            r.with(app.data.catalog, |catalog| {
                catalog
                    .workspaces
                    .get(id)
                    .and_then(|workspace| workspace.select_checkout(local))
                    .map(|(_, checkout)| checkout.root_path.clone())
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
    col()
        .bg(ColorToken::Surface)
        .border(1.0)
        .border_color(ColorToken::Border)
        .rounded(12.0)
        .test_id("ask-dock")
        .role(Role::Group)
        .label(title.clone())
        .gap(SPACE_2)
        .p(SPACE_4)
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
