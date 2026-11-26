mod evidence;

use std::cmp::Reverse;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Size as KitSize, icon_button, text_field};
use octoii_core::agent::{ApprovalDecision, ApprovalKind, ToolEffectInput};

use super::{RequestKey, answer_text, argument, can_always, shortcut_decision, tool_action};
use crate::{
    App, Section,
    bridge::thread_title_text,
    design::controls::{nav_row, quiet_text},
    theme::SELECTED,
};
use evidence::{effect_preview, evidence_context, load_workspace_evidence};

#[derive(Clone, Eq, PartialEq)]
struct QueueEntry {
    key: RequestKey,
    thread_title: String,
    summary: String,
}

pub(crate) fn triage(b: &mut BuildCx<'_>, app: App) -> El {
    let requests = b.memo(move |r| {
        app.data
            .approvals(r)
            .into_iter()
            .map(|(thread, request)| {
                let summary = match request.kind {
                    ApprovalKind::ToolCalls(calls) => approval_title(&calls),
                    ApprovalKind::Question { prompt, .. } => prompt,
                };
                (
                    RequestKey {
                        thread,
                        request: request.id,
                    },
                    summary,
                )
            })
            .collect::<Vec<_>>()
    });
    let entries = b.derive_list(move |r| queue_entries(r, app, requests));
    let selected = b.signal(None::<String>);
    let active = b.memo(move |r| {
        let selected = r.get(selected);
        let thread = selected
            .filter(|thread| r.rank(entries, thread).is_some())
            .or_else(|| r.row(entries, 0));
        thread
            .and_then(|thread| r.get_row(entries, &thread))
            .map(|entry| entry.key)
            .unwrap_or_default()
    });
    b.watch(
        move |r| r.get(active),
        move |w, key, _| {
            w.set_if_changed(
                selected,
                (!key.thread.is_empty()).then(|| key.thread.clone()),
            );
            match w.read(|r| key.with_current(r, app, |request| request.kind.clone())) {
                Some(ApprovalKind::ToolCalls(_)) => {
                    w.focus("triage-allow");
                    load_workspace_evidence(w, app, &key.thread);
                }
                Some(ApprovalKind::Question { .. }) => w.focus("triage-answer"),
                None => {}
            }
        },
    );

    col()
        .test_id("triage")
        .role(Role::Main)
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Surface))
        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
        .child(
            row()
                .shrink(0.0)
                .align(AlignItems::Center)
                .gap(8.0)
                .px(18.0)
                .min_h(48.0)
                .child(
                    text("Needs you")
                        .role(Role::Heading)
                        .text_size(17.0)
                        .text_weight(600)
                        .grow(1.0),
                )
                .child(
                    icon_button(icons::X, "Close Needs you")
                        .test_id("triage-close")
                        .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                        .on_key(move |w, event| {
                            let key = w.get(active);
                            approve_key(w, event, app, &key)
                        })
                        .on_press(move |w| app.navigate(w, Section::Thread)),
                ),
        )
        .child(show(
            move |r| r.len(entries) == 0,
            move |_| {
                quiet_text(app, "You’re all caught up.")
                    .test_id("triage-empty")
                    .p(18.0)
            },
        ))
        .child(show(
            move |r| r.len(entries) > 0,
            move |_| {
                row()
                    .grow(1.0)
                    .min_h(0.0)
                    .min_w(0.0)
                    .gap(14.0)
                    .px(12.0)
                    .when(Breakpoint::Compact, |style| {
                        style.direction(FlexDirection::Column)
                    })
                    .child(queue(app, entries, selected, active))
                    .child(
                        col()
                            .test_id("triage-detail")
                            .min_w(0.0)
                            .min_h(0.0)
                            .grow(1.0)
                            .child(keyed(
                                move |r| r.get(active),
                                move |b, key| decision_sheet(b, app, key),
                            )),
                    )
            },
        ))
}

fn queue_entries(
    r: &mut ReadCx<'_>,
    app: App,
    requests: ReadSignal<Vec<(RequestKey, String)>>,
) -> Vec<(String, QueueEntry)> {
    let mut rows = r
        .get(requests)
        .into_iter()
        .map(|(key, summary)| {
            let (updated, title) = r.with_row(app.data.summaries, &key.thread, |thread| {
                (
                    thread.map(|thread| thread.updated_hlc),
                    thread_title_text(thread).to_owned(),
                )
            });
            (
                Reverse(updated),
                (
                    key.thread.clone(),
                    QueueEntry {
                        key,
                        thread_title: title,
                        summary,
                    },
                ),
            )
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|(updated, _)| *updated);
    rows.into_iter().map(|(_, entry)| entry).collect()
}

fn queue(
    app: App,
    entries: ReadList<String, QueueEntry>,
    selected: Signal<Option<String>>,
    active: ReadSignal<RequestKey>,
) -> El {
    col()
        .test_id("triage-queue")
        .role(Role::Group)
        .label("Pending requests")
        .focus_group(FocusGroup::vertical())
        .gap(2.0)
        .w(216.0)
        .shrink(0.0)
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .when(Breakpoint::Compact, |style| style.w(rel(1.0)).max_h(162.0))
        .child(each(entries, move |_, thread, entry| {
            let choose = thread.clone();
            let access = thread.clone();
            let tint = thread.clone();
            let title = entry.clone();
            nav_row(
                app,
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text(move |r: &mut ReadCx<'_>| {
                            title.with(r, |entry| {
                                entry
                                    .map(|entry| entry.thread_title.clone())
                                    .unwrap_or_default()
                            })
                        })
                        .text_overflow(TextOverflow::Ellipsis),
                    )
                    .child(
                        quiet_text(app, move |r: &mut ReadCx<'_>| {
                            entry.with(r, |entry| {
                                entry.map(|entry| entry.summary.clone()).unwrap_or_default()
                            })
                        })
                        .text_overflow(TextOverflow::Ellipsis),
                    ),
            )
            .test_id(format!("triage-request-{thread}"))
            .py(8.0)
            .selected(move |r: &mut ReadCx<'_>| r.with(active, |key| key.thread == access))
            .bg(move |r: &mut ReadCx<'_>| {
                if r.with(active, |key| key.thread == tint) {
                    app.color(r, SELECTED)
                } else {
                    Color::TRANSPARENT
                }
            })
            .on_press(move |w| w.set(selected, Some(choose.clone())))
            .on_key(move |w, event| {
                let key = w.get(active);
                approve_key(w, event, app, &key)
            })
        }))
}

fn decision_sheet(b: &mut BuildCx<'_>, app: App, key: &RequestKey) -> El {
    let Some(request) = b.read(|r| key.with_current(r, app, Clone::clone)) else {
        return col();
    };
    let thread = key.thread.clone();
    let link = thread.clone();
    let open_key = key.clone();
    let title = text(move |r: &mut ReadCx<'_>| {
        r.with_row(app.data.summaries, &thread, |summary| {
            thread_title_text(summary).to_owned()
        })
    })
    .min_w(0.0)
    .text_overflow(TextOverflow::Ellipsis);
    let header = nav_row(
        app,
        row()
            .gap(6.0)
            .child(icon(icons::ARROW_UP_RIGHT.into()).size(13.0).a11y_hidden())
            .child(title),
    )
    .test_id("triage-open-thread")
    .on_press(move |w| app.select(w, &link))
    .on_key(move |w, event| approve_key(w, event, app, &open_key));
    let sheet = col()
        .test_id("triage-decision")
        .grow(1.0)
        .w(rel(1.0))
        .max_w(crate::design::tokens::TRIAGE_MAX_WIDTH)
        .align_self(AlignItems::Center)
        .min_w(0.0)
        .min_h(0.0)
        .gap(10.0)
        .px(12.0)
        .pt(6.0)
        .pb(12.0)
        .child(header);

    match request.kind {
        ApprovalKind::Question { prompt, .. } => question_sheet(b, app, key, sheet, prompt),
        ApprovalKind::ToolCalls(calls) => {
            approval_sheet(b, app, key, sheet, &calls, request.review_reason)
        }
    }
}

fn approval_sheet(
    b: &mut BuildCx<'_>,
    app: App,
    key: &RequestKey,
    sheet: El,
    calls: &[ToolEffectInput],
    review_reason: Option<String>,
) -> El {
    let title = approval_title(calls);
    let target = calls
        .iter()
        .find_map(|call| argument(call, "path"))
        .map(str::to_owned);
    let context = evidence_context(b, app, &key.thread, target);
    let mut effects = col().gap(12.0);
    for (index, call) in calls.iter().enumerate() {
        effects = effects.child(effect_preview(b, app, key, index, call));
    }
    sheet
        .child(card(
            app,
            col()
                .test_id("triage-evidence")
                .min_w(0.0)
                .min_h(0.0)
                .grow(1.0)
                .overflow_y(Overflow::Scroll)
                .gap(12.0)
                .child(
                    text(title)
                        .role(Role::Heading)
                        .text_size(18.0)
                        .text_weight(600),
                )
                .child(effects)
                .children(
                    review_reason
                        .filter(|reason| !reason.trim().is_empty())
                        .map(|reason| {
                            col()
                                .test_id("triage-review-reason")
                                .gap(4.0)
                                .child(text("Auto Reviewer").text_size(13.0).text_weight(600))
                                .child(
                                    quiet_text(app, reason)
                                        .text_size(12.0)
                                        .text_wrap(TextWrap::Words),
                                )
                        }),
                )
                .child(context),
        ))
        .child(actions(app, key, calls))
}

fn question_sheet(
    b: &mut BuildCx<'_>,
    app: App,
    key: &RequestKey,
    sheet: El,
    prompt: String,
) -> El {
    let answer = b.signal(String::new());
    let submit = key.clone();
    let editor = key.clone();
    let dismiss = key.clone();
    sheet
        .child(card(
            app,
            col()
                .test_id("triage-question")
                .min_w(0.0)
                .min_h(0.0)
                .overflow_y(Overflow::Scroll)
                .grow(1.0)
                .gap(14.0)
                .child(text(prompt).text_size(16.0).text_wrap(TextWrap::Words))
                .child(
                    text_field(answer.into())
                        .test_id("triage-answer")
                        .label("Your answer")
                        .placeholder("Type your answer")
                        .submit_on_enter()
                        .on_submit(move |w| send_answer(w, app, &editor, answer)),
                ),
        ))
        .child(
            row()
                .justify(JustifyContent::End)
                .gap(6.0)
                .child(
                    decision_button(app, "Dismiss", ButtonVariant::Ghost)
                        .test_id("triage-dismiss")
                        .on_press(move |w| resolve(w, app, &dismiss, ApprovalDecision::Deny, None)),
                )
                .child(
                    decision_button(app, "Send answer", ButtonVariant::Primary)
                        .test_id("triage-send-answer")
                        .disabled(move |r: &mut ReadCx<'_>| {
                            r.with(answer, |value| value.trim().is_empty())
                        })
                        .on_press(move |w| send_answer(w, app, &submit, answer)),
                ),
        )
}

fn send_answer(w: &mut WriteCx<'_>, app: App, key: &RequestKey, answer: Signal<String>) {
    if let Some(answer) = w.with(answer, |value| answer_text(value)) {
        resolve(w, app, key, ApprovalDecision::Approve, Some(answer));
    }
}

fn actions(app: App, key: &RequestKey, calls: &[ToolEffectInput]) -> El {
    let pull = |label, id, variant, decision| {
        let press = key.clone();
        let keyboard = key.clone();
        decision_button(app, label, variant)
            .test_id(id)
            .on_press(move |w| resolve(w, app, &press, decision, None))
            .on_key(move |w, event| approve_key(w, event, app, &keyboard))
    };
    let mut row = row()
        .test_id("triage-actions")
        .wrap(FlexWrap::Wrap)
        .justify(JustifyContent::End)
        .gap(6.0)
        .child(pull(
            "Deny  N",
            "triage-deny",
            ButtonVariant::Ghost,
            ApprovalDecision::Deny,
        ));
    if !calls.is_empty() {
        row = row.child(
            pull(
                "Allow for thread  A",
                "triage-allow-thread",
                ButtonVariant::Ghost,
                ApprovalDecision::ForThread,
            )
            .tooltip("Save matching permissions for this thread"),
        );
    }
    if can_always(calls) {
        row = row.child(
            pull(
                "Always",
                "triage-always",
                ButtonVariant::Ghost,
                ApprovalDecision::Always,
            )
            .tooltip("Save matching permissions for this project"),
        );
    }
    row.child(pull(
        "Allow  Y",
        "triage-allow",
        ButtonVariant::Primary,
        ApprovalDecision::Approve,
    ))
}

fn approve_key(w: &mut WriteCx<'_>, event: &KeyEvent, app: App, key: &RequestKey) -> bool {
    let Some(decision) = shortcut_decision(event) else {
        return false;
    };
    let allowed = w.read(|r| {
        key.with_current(r, app, |request| match &request.kind {
            ApprovalKind::ToolCalls(calls) => {
                decision != ApprovalDecision::ForThread || !calls.is_empty()
            }
            ApprovalKind::Question { .. } => false,
        })
        .unwrap_or(false)
    });
    if !allowed {
        return false;
    }
    key.dispatch(w, app, decision, None, |_| {});
    true
}

fn resolve(
    w: &mut WriteCx<'_>,
    app: App,
    key: &RequestKey,
    decision: ApprovalDecision,
    answer: Option<String>,
) {
    if w.read(|r| key.is_current(r, app)) {
        key.dispatch(w, app, decision, answer, |_| {});
    }
}

fn decision_button(app: App, label: &'static str, variant: ButtonVariant) -> El {
    let element = crate::design::controls::label_button(label, KitSize::Md, variant)
        .px(12.0)
        .min_h(32.0);
    if matches!(variant, ButtonVariant::Primary) {
        element
            .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Accent))
            .border_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Accent))
            .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::AccentText))
    } else {
        element.text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
    }
}

fn card(app: App, element: El) -> El {
    element
        .p(14.0)
        .rounded(12.0)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border))
}

fn approval_title(calls: &[ToolEffectInput]) -> String {
    let [call] = calls else {
        return format!("Approve {} actions", calls.len());
    };
    match tool_action(call) {
        ("shell", Some("run")) => "Run a command".into(),
        ("terminal", Some("open")) => "Open a terminal".into(),
        ("terminal", Some("write")) => "Send input to a terminal".into(),
        ("write", _) => "Write a file".into(),
        ("edit", _) => "Edit a file".into(),
        (name, _) => format!("Use {name}"),
    }
}
