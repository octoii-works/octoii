use std::{collections::BTreeMap, path::Path, rc::Rc};

use octara::module::ModuleError;
use octara::prelude::*;
use octara_kit::icons;
use octara_kit::{ButtonVariant, button, disclosure, text_area, text_field};
use octara_modules::biometrics::{
    Authenticate, Authentication, BiometricCapability, GetBiometricCapability,
};
use octoii_client::{Error, ipc::ApprovalPresenceError};
use octoii_core::agent::{
    ApprovalDecision, ApprovalIntent, ApprovalKind, ApprovalOutcome, ApprovalRequest,
    ApprovalResolution, ChoiceOption, SecretRequestMode, ToolEffectInput,
};

use super::{
    ApprovalPresentation, RequestKey, answer_text, arguments_json, can_grant, nonblank_argument,
    shortcut_decision,
    surface::{ApprovalFold, escape_fold},
    tool_action,
};
use crate::App;

pub(crate) fn ask_dock(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    request: ApprovalRequest,
    inline: Option<(ApprovalFold, ApprovalPresentation)>,
) -> El {
    let request = Rc::new(request);
    let approval = Approval {
        app,
        key: RequestKey {
            thread: thread.to_owned(),
            request: request.id.clone(),
        },
        request: Rc::clone(&request),
        fold: inline.map(|(fold, _)| fold),
        text: b.signal(String::new()),
        collected: matches!(
            request.kind,
            ApprovalKind::SecretRequest {
                mode: SecretRequestMode::CollectNew,
                ..
            }
        )
        .then(|| b.signal(octara::Redacted::default())),
        submitting: b.signal(false),
        message: b.signal(match &request.kind {
            ApprovalKind::Harness(_) => request.review_reason.clone(),
            _ => None,
        }),
    };
    if let (Some((_, ApprovalPresentation::Command)), ApprovalKind::ToolCalls(calls)) =
        (inline, &request.kind)
        && let [call] = calls.as_slice()
    {
        return command(b, approval, call);
    }
    match &request.kind {
        ApprovalKind::Question {
            prompt,
            options,
            multi_select,
            allow_custom,
            ..
        } => question(b, approval, prompt, options, *multi_select, *allow_custom),
        ApprovalKind::Harness(interaction) => {
            let description = interaction.description();
            if request.kind.requires_presence() {
                provider_permission(approval, &description)
            } else {
                question(b, approval, &description, &[], false, true)
            }
        }
        ApprovalKind::ToolCalls(calls) if calls.len() > 1 => {
            batch_permission(b, approval, calls, request.review_reason.clone())
        }
        ApprovalKind::ToolCalls(calls) => {
            permission(b, approval, calls, request.review_reason.clone())
        }
        ApprovalKind::SecretRequest {
            call,
            label,
            purpose,
            consumer,
            mode,
        } => secret_request(
            b,
            approval,
            std::slice::from_ref(call),
            label,
            purpose,
            consumer,
            *mode,
        ),
    }
}

#[derive(Clone)]
struct Approval {
    app: App,
    key: RequestKey,
    request: Rc<ApprovalRequest>,
    fold: Option<ApprovalFold>,
    text: Signal<String>,
    collected: Option<Signal<octara::Redacted<String>>>,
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
    fn escape(&self, w: &mut WriteCx<'_>, key: &KeyEvent) -> bool {
        self.fold
            .is_some_and(|fold| escape_fold(w, key, fold, &self.key))
    }

    fn is_active(&self, w: &mut WriteCx<'_>) -> bool {
        w.try_get(self.submitting).is_some()
            && w.read(|r| {
                self.key.is_current(r, self.app)
                    && self.key.with_current(r, self.app, |current| {
                        current
                            .digest()
                            .ok()
                            .zip(self.request.digest().ok())
                            .is_some_and(|(current, shown)| current == shown)
                    }) == Some(true)
                    && match self.fold {
                        Some(fold) => {
                            r.with(self.app.security, Option::is_none) && fold.is_open(r, &self.key)
                        }
                        None => self.key.is_presented(r, self.app),
                    }
            })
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
        let value = self
            .collected
            .filter(|_| intent.approves())
            .map(|signal| super::surface::vault_input(w.update(signal, std::mem::take)));
        self.key
            .dispatch(w, self.app, intent, value, move |w, error| {
                let message = match error {
                    Error::ApprovalPresence(ApprovalPresenceError::Cancelled) => None,
                    Error::ApprovalPresence(error) => Some(error.to_string()),
                    Error::SecretLabelTaken => Some(error.to_string()),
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
        self.submit_intent(w, ApprovalIntent::respond(&self.request, decision, answer))
    }

    fn submit_intent(
        &self,
        w: &mut WriteCx<'_>,
        intent: Result<ApprovalIntent, octoii_core::agent::ApprovalError>,
    ) -> bool {
        if !self.is_active(w) || w.get(self.submitting) {
            return false;
        }
        let intent = match intent {
            Ok(intent) => intent,
            Err(_) => {
                w.set(
                    self.message,
                    Some("The request changed. Review the current request.".into()),
                );
                return false;
            }
        };
        if intent.approves()
            && self
                .collected
                .is_some_and(|signal| w.with(signal, super::surface::empty_secret))
        {
            w.set(
                self.message,
                Some("Enter the new credential to continue.".into()),
            );
            return false;
        }
        w.set(self.submitting, true);
        w.set(self.message, None);
        if intent.approves() && self.request.kind.requires_presence() {
            self.authenticate(w, intent);
        } else {
            self.send(w, intent);
        }
        true
    }

    fn action(
        &self,
        label: &'static str,
        variant: ButtonVariant,
        decision: ApprovalDecision,
        content: Answer,
    ) -> El {
        let approval = self.clone();
        let keyboard = self.clone();
        let submitting = self.submitting;
        let answer = self.text;
        let collected = self.collected;
        let id = match decision {
            ApprovalDecision::Approve => "ask-allow",
            ApprovalDecision::Deny => "ask-deny",
            ApprovalDecision::ForThread => "ask-for-thread",
            ApprovalDecision::Always => "ask-always",
        };
        button(label)
            .sm()
            .variant(variant)
            .test_id(id)
            .shrink(0.0)
            .disabled(move |r: &mut ReadCx<'_>| {
                r.get(submitting)
                    || (decision.approves()
                        && collected
                            .is_some_and(|secret| r.with(secret, super::surface::empty_secret)))
                    || (matches!(content, Answer::Required)
                        && r.with(answer, |answer| answer.trim().is_empty()))
            })
            .on_press(move |w| {
                approval.submit(w, decision, content);
            })
            .build()
            .on_key(move |w, event| keyboard.escape(w, event))
    }
}

#[ui]
fn command(b: &mut BuildCx<'_>, approval: Approval, call: &ToolEffectInput) -> El {
    let subject = ["command", "path", "pattern", "query", "id"]
        .into_iter()
        .find_map(|key| nonblank_argument(call, key));
    let title = subject.map_or_else(
        || call.call.name.clone(),
        |subject| format!("{}  {subject}", call.call.name),
    );
    let cwd = working_directory(b, approval.app, call);
    let calls = std::slice::from_ref(call);
    let actions = row()
        .test_id("ask-actions")
        .gap(4.0)
        .child(
            approval
                .action(
                    "Deny",
                    ButtonVariant::Secondary,
                    ApprovalDecision::Deny,
                    Answer::Omit,
                )
                .on_key(shortcuts(&approval, calls)),
        )
        .child(
            approval
                .action(
                    "Allow",
                    ButtonVariant::Primary,
                    ApprovalDecision::Approve,
                    Answer::Omit,
                )
                .tooltip("Allow with device authentication")
                .on_key(shortcuts(&approval, calls)),
        );
    col()
        .test_id("ask-dock")
        .role(Role::Group)
        .label("Tool approval")
        .min_w(0.0)
        .gap(3.0)
        .child(
            row().align(AlignItems::Center).gap_2().min_w(0.0).child((
                icon(icons::TERMINAL.into())
                    .size(14.0)
                    .shrink(0.0)
                    .text_color(ColorToken::Warning)
                    .a11y_hidden(),
                text(&title)
                    .test_id("ask-effect-0-command")
                    .tooltip(cwd.map_or_else(|| title.clone(), |cwd| format!("{title}\n{cwd}")))
                    .text_family(FontFamilyToken::Mono)
                    .grow(1.0)
                    .min_w(0.0)
                    .max_lines(1)
                    .text_size(12.0)
                    .text_overflow(TextOverflow::Ellipsis),
                actions,
            )),
        )
        .child(approval.feedback())
}

fn question(
    b: &mut BuildCx<'_>,
    approval: Approval,
    prompt: &str,
    options: &[ChoiceOption],
    multi_select: bool,
    allow_custom: bool,
) -> El {
    let submitting = approval.submitting;
    let submit = approval.clone();
    let keyboard = approval.clone();
    let selected_ids = b.signal(std::collections::BTreeSet::<String>::new());
    let options_bar = (!options.is_empty()).then(|| {
        let mut list = col().test_id("ask-options").w(rel(1.0)).min_w(0.0).gap(4.0);
        for (idx, opt) in options.iter().enumerate() {
            let opt_id = opt.id.clone();
            let opt_label = opt.label.clone();
            let opt_desc = opt.description.clone();
            let answer_sig = approval.text;
            let all_options: Vec<(String, String)> = options
                .iter()
                .map(|o| (o.id.clone(), o.label.clone()))
                .collect();
            let selected_check = opt_id.clone();
            let badge_num = (idx + 1).to_string();
            let row_btn = crate::design::motion::interactive_hand(
                row()
                    .w(rel(1.0))
                    .min_w(0.0)
                    .px(10.0)
                    .py(8.0)
                    .gap(10.0)
                    .align(AlignItems::Center)
                    .rounded(10.0)
                    .role(Role::Button)
                    .focusable()
                    .test_id(format!("ask-option-{opt_id}"))
                    .style_with(move |r, style| {
                        if r.with(selected_ids, |set| set.contains(&selected_check)) {
                            style.bg(ColorToken::Accent.alpha(0.12))
                        } else {
                            style.bg(ColorToken::SurfaceHover.alpha(0.42))
                        }
                    })
                    .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover))
                    .child(
                        row()
                            .size(20.0)
                            .shrink(0.0)
                            .align(AlignItems::Center)
                            .justify(JustifyContent::Center)
                            .rounded(Radius::Full)
                            .bg(ColorToken::Surface)
                            .child(
                                crate::design::stream::mono_meta(badge_num)
                                    .text_color(ColorToken::TextMuted),
                            ),
                    )
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(1.0)
                            .child(
                                text(opt_label.clone())
                                    .text_sm()
                                    .text_weight(500)
                                    .text_color(ColorToken::Text),
                            )
                            .children(opt_desc.map(|desc| {
                                text(desc)
                                    .text_xs()
                                    .text_color(ColorToken::TextMuted)
                                    .text_wrap(TextWrap::Words)
                            })),
                    )
                    .on_press(move |w| {
                        if w.get(submitting) {
                            return;
                        }
                        let mut next = w.get(selected_ids);
                        if multi_select {
                            if !next.remove(&opt_id) {
                                next.insert(opt_id.clone());
                            }
                        } else {
                            next.clear();
                            next.insert(opt_id.clone());
                        }
                        let summary = all_options
                            .iter()
                            .filter(|(id, _)| next.contains(id))
                            .map(|(_, label)| label.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        w.set(selected_ids, next);
                        w.set(answer_sig, summary);
                    }),
            );
            list = list.child(row_btn);
        }
        list
    });
    let show_input = allow_custom || options.is_empty();
    card("Agent question", icons::CHAT_CIRCLE)
        .child(
            text(prompt)
                .test_id("ask-prompt")
                .text_wrap(TextWrap::Words)
                .max_h(150.0)
                .overflow_y(Overflow::Scroll),
        )
        .children(options_bar)
        .child(
            text("Your answer is shared with the agent.")
                .text_size(12.0)
                .text_color(ColorToken::TextMuted),
        )
        .child(approval.feedback())
        .children(show_input.then(|| {
            text_area(approval.text.into())
                .test_id("ask-answer")
                .label("Answer")
                .placeholder("Your answer")
                .rows(1, 4)
                .configure_editor(move |editor| {
                    editor.on_key(move |w, event| keyboard.escape(w, event))
                })
                .disabled(move |r: &mut ReadCx<'_>| r.get(submitting))
                .submit_on_enter()
                .on_submit(move |w| {
                    submit.submit(w, ApprovalDecision::Approve, Answer::Required);
                })
        }))
        .child(
            row()
                .justify(JustifyContent::Start)
                .gap(6.0)
                .child(approval.action(
                    "Skip",
                    ButtonVariant::Secondary,
                    ApprovalDecision::Deny,
                    Answer::Omit,
                ))
                .child(approval.action(
                    "Reply",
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
    let title = calls
        .first()
        .map_or_else(|| "Allow this request?".to_owned(), prompt);
    let preview = calls
        .first()
        .map(|call| effect(b, &approval, 0, call, None));
    let submitting = approval.submitting;
    card(title, icons::SHIELD_WARNING)
        .children(preview)
        .children(
            review
                .filter(|reason| !reason.trim().is_empty())
                .map(review_feedback),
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
                        .grow(1.0),
                )
                .child(
                    approval
                        .action(
                            "Deny",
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
                            ButtonVariant::Primary,
                            ApprovalDecision::Approve,
                            Answer::Omit,
                        )
                        .tooltip("Allow once (Y)")
                        .on_key(shortcuts(&approval, calls)),
                ),
        )
        .children(can_grant(calls, ApprovalDecision::ForThread).then(|| more(b, &approval, calls)))
}

fn secret_request(
    b: &mut BuildCx<'_>,
    approval: Approval,
    calls: &[ToolEffectInput],
    label: &str,
    purpose: &str,
    consumer: &str,
    mode: SecretRequestMode,
) -> El {
    let review = approval.request.review_reason.clone();
    let submitting = approval.submitting;
    let title = match mode {
        SecretRequestMode::AuthorizeExisting => format!("Octoii Security · Use {label}"),
        SecretRequestMode::CollectNew => format!("Octoii Security · Save {label}"),
    };
    let detail = if consumer.is_empty() {
        purpose.to_owned()
    } else if purpose.is_empty() {
        format!("Consumer: {consumer}")
    } else {
        format!("{purpose} · {consumer}")
    };
    card(title, icons::LOCK_SIMPLE)
        .child(
            text(detail)
                .test_id("ask-secret-detail")
                .text_wrap(TextWrap::Words)
                .text_sm(),
        )
        .children(
            review
                .filter(|reason| !reason.trim().is_empty())
                .map(review_feedback),
        )
        .child(
            text("Device authentication is required. Secret values stay out of model context.")
                .text_size(12.0)
                .text_color(ColorToken::TextMuted),
        )
        .children(approval.collected.map(|signal| {
            text_field(super::surface::secure_binding(b, signal))
                .test_id("ask-secret-value")
                .label("New secret value")
                .secure(true)
                .disabled(move |r: &mut ReadCx<'_>| r.get(submitting))
        }))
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
                        .grow(1.0),
                )
                .child(
                    approval
                        .action(
                            "Deny",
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
                            "Authorize",
                            ButtonVariant::Primary,
                            ApprovalDecision::Approve,
                            Answer::Omit,
                        )
                        .tooltip("Authorize with device authentication (Y)")
                        .on_key(shortcuts(&approval, calls)),
                ),
        )
}

type ToolDecisions = BTreeMap<String, ApprovalDecision>;

fn batch_permission(
    b: &mut BuildCx<'_>,
    approval: Approval,
    calls: &[ToolEffectInput],
    review: Option<String>,
) -> El {
    let decisions = b.signal(ToolDecisions::new());
    let submitting = approval.submitting;
    let count = calls.len();
    let mut rows = col()
        .gap_2()
        .min_w(0.0)
        .max_h(320.0)
        .overflow_y(Overflow::Scroll);
    for (index, call) in calls.iter().enumerate() {
        let mut actions = row().wrap(FlexWrap::Wrap).gap(4.0);
        for (label, decision) in [
            ("Deny", ApprovalDecision::Deny),
            ("Approve", ApprovalDecision::Approve),
            ("Allow in this thread", ApprovalDecision::ForThread),
            ("Always allow", ApprovalDecision::Always),
        ] {
            if !call.grant().permits(decision) {
                continue;
            }
            actions = actions.child(row_decision(
                &approval,
                decisions,
                index,
                &call.call.id,
                label,
                decision,
            ));
        }
        rows = rows.child(effect(b, &approval, index, call, Some(prompt(call))).child(actions));
    }
    let apply = approval.clone();
    card(format!("Review {count} actions"), icons::SHIELD_WARNING)
        .child(rows)
        .children(
            review
                .filter(|reason| !reason.trim().is_empty())
                .map(review_feedback),
        )
        .child(approval.feedback())
        .child(
            row()
                .test_id("ask-actions")
                .wrap(FlexWrap::Wrap)
                .justify(JustifyContent::Start)
                .gap(6.0)
                .child(approval.action(
                    "Deny all",
                    ButtonVariant::Secondary,
                    ApprovalDecision::Deny,
                    Answer::Omit,
                ))
                .child(
                    button("Apply decisions")
                        .sm()
                        .variant(ButtonVariant::Primary)
                        .test_id("ask-apply-decisions")
                        .disabled(move |r: &mut ReadCx<'_>| {
                            r.get(submitting) || r.with(decisions, |choices| choices.len() != count)
                        })
                        .on_press(move |w| {
                            let intent = ApprovalIntent::new(
                                &apply.request,
                                ApprovalResolution {
                                    id: apply.request.id.clone(),
                                    outcome: ApprovalOutcome::ToolCalls {
                                        decisions: w.get(decisions),
                                        requested_instead: None,
                                    },
                                },
                            );
                            apply.submit_intent(w, intent);
                        })
                        .build(),
                )
                .child(approval.action(
                    "Approve all",
                    ButtonVariant::Secondary,
                    ApprovalDecision::Approve,
                    Answer::Omit,
                )),
        )
}

fn row_decision(
    approval: &Approval,
    decisions: Signal<ToolDecisions>,
    index: usize,
    call_id: &str,
    label: &'static str,
    decision: ApprovalDecision,
) -> El {
    let selected_id = call_id.to_owned();
    let call_id = call_id.to_owned();
    let submitting = approval.submitting;
    let action = match decision {
        ApprovalDecision::Deny => "deny",
        ApprovalDecision::Approve => "approve",
        ApprovalDecision::ForThread => "for-thread",
        ApprovalDecision::Always => "always",
    };
    button(label)
        .sm()
        .variant(ButtonVariant::Secondary)
        .test_id(format!("ask-effect-{index}-{action}"))
        .selected(move |r: &mut ReadCx<'_>| {
            r.with(decisions, |choices| {
                choices.get(&selected_id) == Some(&decision)
            })
        })
        .disabled(move |r: &mut ReadCx<'_>| r.get(submitting))
        .on_press(move |w| {
            w.update(decisions, |choices| {
                choices.insert(call_id.clone(), decision);
            })
        })
        .build()
        .when(State::SELECTED, |style| {
            style
                .bg(ColorToken::Accent)
                .border_color(ColorToken::Accent)
                .text_color(ColorToken::AccentText)
        })
}

fn review_feedback(reason: String) -> El {
    col()
        .test_id("ask-review")
        .gap(2.0)
        .text_color(ColorToken::TextMuted)
        .max_h(92.0)
        .overflow_y(Overflow::Scroll)
        .child(text("Auto Reviewer").text_size(11.0).text_weight(500))
        .child(text(reason).text_wrap(TextWrap::Words).text_size(12.0))
}

fn provider_permission(approval: Approval, description: &str) -> El {
    card("Provider approval", icons::SHIELD_WARNING)
        .child(
            text(description)
                .text_wrap(TextWrap::Words)
                .max_h(180.0)
                .overflow_y(Overflow::Scroll),
        )
        .child(approval.feedback())
        .child(
            row()
                .justify(JustifyContent::Start)
                .gap(6.0)
                .child(approval.action(
                    "Deny",
                    ButtonVariant::Secondary,
                    ApprovalDecision::Deny,
                    Answer::Omit,
                ))
                .child(approval.action(
                    "Allow once",
                    ButtonVariant::Primary,
                    ApprovalDecision::Approve,
                    Answer::Omit,
                )),
        )
}

fn more(b: &mut BuildCx<'_>, approval: &Approval, calls: &[ToolEffectInput]) -> El {
    let open = b.signal(false);
    let submitting = approval.submitting;
    let approval = approval.clone();
    let in_project = can_grant(calls, ApprovalDecision::Always);
    col()
        .gap_2()
        .align(AlignItems::Start)
        .child(
            button("More approval options")
                .sm()
                .ghost()
                .test_id("ask-more")
                .align_self(AlignItems::Start)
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
                    .justify(JustifyContent::Start)
                    .gap_2()
                    .child(approval.action(
                        "Allow in this thread",
                        ButtonVariant::Secondary,
                        ApprovalDecision::ForThread,
                        Answer::Omit,
                    ))
                    .children(in_project.then(|| {
                        approval.action(
                            "Always allow",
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
    let allows_thread_grant = can_grant(calls, ApprovalDecision::ForThread);
    move |w, event| {
        if approval.escape(w, event) {
            return true;
        }
        match shortcut_decision(event) {
            Some(ApprovalDecision::Approve) => {
                approval.submit(w, ApprovalDecision::Approve, Answer::Omit)
            }
            Some(ApprovalDecision::Deny) => {
                approval.submit(w, ApprovalDecision::Deny, Answer::Optional)
            }
            Some(ApprovalDecision::ForThread) if allows_thread_grant => {
                approval.submit(w, ApprovalDecision::ForThread, Answer::Omit)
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
    let command = nonblank_argument(input, "command").or_else(|| nonblank_argument(input, "line"));
    let target = ["path", "url", "target", "title", "id", "query"]
        .into_iter()
        .find_map(|key| nonblank_argument(input, key));
    let cwd = working_directory(b, approval.app, input);
    let expanded = b.signal(false);
    let mut preview = col()
        .test_id(format!("ask-effect-{index}"))
        .min_w(0.0)
        .gap(2.0);
    if index > 0 {
        preview = preview
            .pt(6.0)
            .child(el().h(1.0).mb(3.0).bg(ColorToken::Border).a11y_hidden());
    }
    if let Some(title) = title {
        let packet = serde_json::json!({
            "format": octara::declarative::SCENE_FORMAT,
            "nodes": [{ "content": { "kind": "text", "value": title } }],
        });
        preview = preview.child(
            col()
                .text_size(12.0)
                .text_weight(500)
                .child(octoii_ui_views::views::read_only_scene(&packet.to_string())),
        );
    }
    if input.call.name == "secret.request" {
        for (field, label) in [
            ("label", "Vault key"),
            ("purpose", "Purpose"),
            ("consumer", "HTTPS MCP consumer"),
        ] {
            if let Some(value) = nonblank_argument(input, field) {
                preview = preview.child(
                    col()
                        .min_w(0.0)
                        .gap(2.0)
                        .child(text(label).text_size(11.0).text_weight(500))
                        .child(
                            text(value)
                                .test_id(format!("secret-request-{field}"))
                                .text_size(12.0)
                                .text_wrap(TextWrap::Words),
                        ),
                );
            }
        }
        return preview.child(
            text("This grants one authenticated call within five minutes.")
                .text_size(12.0)
                .text_color(ColorToken::TextMuted),
        );
    }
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
    let request = approval.request.clone();
    preview.child(
        disclosure(expanded)
            .id(format!("ask-effect-{index}-details"))
            .header(text("Details"))
            .style_trigger(|style| style.justify(JustifyContent::Start).px(0.0))
            .align_self(AlignItems::Start)
            .content(move |_| {
                let ApprovalKind::ToolCalls(calls) = &request.kind else {
                    return el();
                };
                col()
                    .child(
                        text(tool.clone())
                            .text_size(11.0)
                            .text_color(ColorToken::TextMuted),
                    )
                    .child(
                        text(arguments_json(&calls[index]))
                            .text_family(FontFamilyToken::Mono)
                            .text_size(12.0)
                            .text_wrap(TextWrap::Words),
                    )
            }),
    )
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
        ("secret.request", _) => "Authorize this vault credential?".into(),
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

#[ui]
fn card(title: impl Into<String>, glyph: icons::PhosphorIcon) -> El {
    let title = title.into();
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .px(14.0)
        .py(12.0)
        .rounded(14.0)
        .border(0.0)
        .bg(ColorToken::SurfaceElevated)
        .shadow(ShadowToken::Md)
        .test_id("ask-dock")
        .role(Role::Group)
        .label(title.clone())
        .gap_2()
        .child(
            row()
                .align(AlignItems::Center)
                .gap_2()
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
                        .text_sm()
                        .text_weight(500),
                ),
        )
}
