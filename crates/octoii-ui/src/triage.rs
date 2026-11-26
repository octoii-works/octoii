use std::{cmp::Reverse, fmt};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Size as KitSize, button, icon_button, text_field};
use octoii_core::{
    agent::{ApprovalDecision, ApprovalKind, ApprovalRequest, ApprovalResolution, ToolEffectInput},
    routing::DeviceSelector,
    view::{ChecklistItem, ChecklistStatus, SurfaceContent, ViewPayload, ViewTarget},
};
use octoii_runtime::workspace::{DiffLineKind, DiffScope, WorkspaceDiff};
use serde_json::Value;

use crate::{
    App, Section,
    sidebar::{quiet_button, quiet_text, thread_title},
    theme::{DIFF_ADDED, DIFF_REMOVED, SELECTED, WELL},
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct RequestKey {
    thread: String,
    request: String,
}

impl fmt::Display for RequestKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.thread, self.request)
    }
}

#[derive(Clone, Eq, PartialEq)]
struct QueueEntry {
    key: RequestKey,
    thread_title: String,
    summary: String,
}

pub(crate) fn triage(b: &mut BuildCx<'_>, app: App) -> El {
    let entries = b.derive_list(move |r| queue_entries(r, app));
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
            match w
                .read(|r| current_request(r, app, key))
                .map(|request| request.kind)
            {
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

fn load_workspace_evidence(w: &mut WriteCx<'_>, app: App, thread: &str) {
    let has_workspace = w.with(app.data.catalog, |catalog| {
        catalog
            .threads
            .get(thread)
            .is_some_and(|summary| summary.workspace_id.is_some())
    });
    if !has_workspace
        || w.with(app.workspace_info, |workspaces| {
            workspaces.contains_key(thread)
        })
    {
        return;
    }
    let runtime = app.runtime(w);
    let thread = thread.to_owned();
    let target = thread.clone();
    app.run(
        w,
        "Load workspace evidence",
        async move {
            runtime
                .workspace_diff(&target, DiffScope::Uncommitted)
                .await
        },
        move |w, diff| {
            w.update(app.workspace_info, |workspaces| {
                workspaces.entry(thread).or_insert_with(|| diff.into());
            });
        },
    );
}

fn queue_entries(r: &mut ReadCx<'_>, app: App) -> Vec<(String, QueueEntry)> {
    let mut approvals = app.data.approvals(r);
    let catalog = r.get(app.data.catalog);
    approvals
        .sort_by_key(|(id, _)| Reverse(catalog.threads.get(id).map(|thread| thread.updated_hlc)));
    approvals
        .into_iter()
        .map(|(thread, request)| {
            let title = thread_title(catalog.threads.get(&thread));
            let summary = match request.kind {
                ApprovalKind::ToolCalls(calls) => match calls.as_slice() {
                    [call] => call_title(call),
                    calls => format!("Approve {} actions", calls.len()),
                },
                ApprovalKind::Question { prompt, .. } => prompt,
            };
            (
                thread.clone(),
                QueueEntry {
                    key: RequestKey {
                        thread,
                        request: request.id,
                    },
                    thread_title: title,
                    summary,
                },
            )
        })
        .collect()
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
            quiet_button(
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
    let Some(request) = b.read(|r| current_request(r, app, key)) else {
        return col();
    };
    let thread = key.thread.clone();
    let link = thread.clone();
    let open_key = key.clone();
    let title =
        text(move |r: &mut ReadCx<'_>| r.with_row(app.data.summaries, &thread, thread_title))
            .min_w(0.0)
            .text_overflow(TextOverflow::Ellipsis);
    let header = quiet_button(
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
        .max_w(680.0)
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
    let title = match calls {
        [call] => call_title(call),
        _ => format!("Approve {} actions", calls.len()),
    };
    let thread = key.thread.clone();
    let target = calls
        .iter()
        .find_map(|call| field(&call.call.arguments, "path"))
        .map(str::to_owned);
    let context = evidence_context(b, app, &thread, target);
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
    let answer = w.with(answer, |value| value.trim().to_owned());
    if !answer.is_empty() {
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

fn can_always(calls: &[ToolEffectInput]) -> bool {
    !calls.is_empty() && calls.iter().all(|call| call.workspace_id.is_some())
}

fn approve_key(w: &mut WriteCx<'_>, event: &KeyEvent, app: App, key: &RequestKey) -> bool {
    if event.repeat || !event.modifiers.difference(Modifiers::SHIFT).is_empty() {
        return false;
    }
    let decision = match event.key {
        Key::Char('y' | 'Y') => ApprovalDecision::Approve,
        Key::Char('n' | 'N') => ApprovalDecision::Deny,
        Key::Char('a' | 'A') => ApprovalDecision::ForThread,
        _ => return false,
    };
    let Some(ApprovalRequest {
        kind: ApprovalKind::ToolCalls(calls),
        ..
    }) = w.read(|r| current_request(r, app, key))
    else {
        return false;
    };
    if decision == ApprovalDecision::ForThread && calls.is_empty() {
        return false;
    }
    resolve(w, app, key, decision, None);
    true
}

fn current_request(r: &mut ReadCx<'_>, app: App, key: &RequestKey) -> Option<ApprovalRequest> {
    app.data
        .thread(r, &key.thread)?
        .pending_approval
        .as_ref()
        .filter(|request| request.id == key.request)
        .cloned()
}

fn resolve(
    w: &mut WriteCx<'_>,
    app: App,
    key: &RequestKey,
    decision: ApprovalDecision,
    answer: Option<String>,
) {
    let Some(request) = w.read(|r| current_request(r, app, key)) else {
        return;
    };
    app.resolve(
        w,
        &key.thread,
        ApprovalResolution {
            id: request.id,
            decision,
            answer,
        },
    );
}

fn decision_button(app: App, label: &'static str, variant: ButtonVariant) -> El {
    let element = button(label, KitSize::Md, variant);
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

fn call_title(input: &ToolEffectInput) -> String {
    let name = input.call.name.as_str();
    match (name, field(&input.call.arguments, "action")) {
        ("shell", Some("run")) => "Run a command".into(),
        ("terminal", Some("open")) => "Open a terminal".into(),
        ("terminal", Some("write")) => "Send input to a terminal".into(),
        ("write", _) => "Write a file".into(),
        ("edit", _) => "Edit a file".into(),
        (name, _) => format!("Use {name}"),
    }
}

fn effect_preview(
    b: &mut BuildCx<'_>,
    app: App,
    key: &RequestKey,
    index: usize,
    call: &ToolEffectInput,
) -> El {
    let args = &call.call.arguments;
    let id = format!("triage-effect-{index}");
    let host = execution_scope(b, app, call);
    let mut preview = col().test_id(id.clone()).min_w(0.0).gap(7.0).child(
        row()
            .gap(6.0)
            .wrap(FlexWrap::Wrap)
            .child(
                text(call.call.name.clone())
                    .text_size(12.0)
                    .text_family(FontFamilyToken::Mono),
            )
            .child(quiet_text(app, host)),
    );
    if let Some(path) = field(args, "path").or_else(|| field(args, "cwd")) {
        preview = preview.child(quiet_text(app, path.to_owned()).text_wrap(TextWrap::Words));
    }
    if let Some(command) = field(args, "command") {
        preview =
            preview.child(code_well(app, command.to_owned()).test_id(format!("{id}-command")));
    }
    match call.call.name.as_str() {
        "edit" => {
            if let (Some(old), Some(new)) = (field(args, "old"), field(args, "new")) {
                let patch = proposed_diff(old, new);
                preview = preview
                    .child(diff_well(app, move |_| patch.clone()).test_id(format!("{id}-diff")));
            }
        }
        "write" => {
            if let Some(content) = field(args, "content") {
                preview = preview
                    .child(code_well(app, content.to_owned()).test_id(format!("{id}-content")));
            }
        }
        _ => {}
    }
    let arguments = serde_json::to_string_pretty(args).expect("tool arguments are JSON");
    let expanded = b.signal(false);
    let shortcuts = key.clone();
    preview
        .child(
            quiet_button(app, text("Tool arguments"))
                .test_id(format!("{id}-arguments-toggle"))
                .expanded(expanded)
                .on_key(move |w, event| approve_key(w, event, app, &shortcuts))
                .on_press(move |w| {
                    let open = w.get(expanded);
                    w.set(expanded, !open);
                }),
        )
        .child(show(
            move |r| r.get(expanded),
            move |_| code_well(app, arguments.clone()).test_id(format!("{id}-arguments")),
        ))
}

fn execution_scope(b: &mut BuildCx<'_>, app: App, call: &ToolEffectInput) -> ReadSignal<String> {
    let selector = call.selector.clone();
    b.memo(move |r| match &selector {
        DeviceSelector::Local => "Local device".into(),
        DeviceSelector::WorkspaceHost(id) => r.with(app.data.catalog, |catalog| {
            catalog.workspaces.get(id).map_or_else(
                || "Workspace host".into(),
                |workspace| {
                    catalog
                        .devices
                        .values()
                        .find(|device| device.id == workspace.host_device_id)
                        .map(|host| format!("{} · {}", workspace.name, host.name))
                        .unwrap_or_else(|| workspace.name.clone())
                },
            )
        }),
        DeviceSelector::Capability(capability) => format!("{capability:?} device"),
        DeviceSelector::CloudEdge => "Cloud edge".into(),
    })
}

fn field<'a>(arguments: &'a Value, key: &str) -> Option<&'a str> {
    arguments.get(key)?.as_str()
}

fn evidence_context(b: &mut BuildCx<'_>, app: App, thread: &str, target: Option<String>) -> El {
    let id = thread.to_owned();
    let evidence = b.memo(move |r| {
        let Some(thread) = app.data.thread(r, &id) else {
            return (Vec::new(), None);
        };
        let checks: Vec<_> = thread
            .views
            .values()
            .filter_map(|view| {
                if let ViewPayload::Surface(SurfaceContent::Checklist { items }) = &view.content {
                    Some((view.title.clone(), items.clone()))
                } else {
                    None
                }
            })
            .collect();
        let patch = thread.views.values().find_map(|view| {
            if let ViewPayload::Target(ViewTarget::Diff {
                new: Some(diff), ..
            }) = &view.content
            {
                first_hunk(diff).map(|hunk| (view.title.clone(), hunk))
            } else {
                None
            }
        });
        (checks, patch)
    });
    let id = thread.to_owned();
    let workspace_hunk = b.memo(move |r| {
        r.with(app.workspace_info, |workspaces| {
            workspaces
                .get(&id)
                .and_then(|diff| workspace_preview(diff, target.as_deref()))
        })
    });
    let diff = b.memo(move |r| {
        r.get(workspace_hunk)
            .map(|hunk| ("Workspace diff".into(), hunk))
            .or_else(|| r.with(evidence, |evidence| evidence.1.clone()))
    });

    col()
        .gap(12.0)
        .child(keyed(
            move |r| r.with(evidence, |evidence| Checks(evidence.0.clone())),
            move |_, checks| {
                if checks.0.is_empty() {
                    return el();
                }
                let mut checked = col().test_id("triage-checks").gap(7.0);
                for (title, items) in &checks.0 {
                    checked = checked.child(text(title.clone()).text_size(13.0).text_weight(600));
                    for item in items {
                        checked = checked.child(check(app, item));
                    }
                }
                checked
            },
        ))
        .child(show(
            move |r| r.with(diff, Option::is_some),
            move |_| {
                col()
                    .test_id("triage-workspace-diff")
                    .gap(6.0)
                    .child(
                        text(move |r: &mut ReadCx<'_>| {
                            r.with(diff, |diff| {
                                diff.as_ref()
                                    .map(|(title, _)| title.clone())
                                    .unwrap_or_default()
                            })
                        })
                        .text_size(13.0)
                        .text_weight(600),
                    )
                    .child(
                        diff_well(app, move |r: &mut ReadCx<'_>| {
                            r.with(diff, |diff| {
                                diff.as_ref()
                                    .map(|(_, hunk)| hunk.clone())
                                    .unwrap_or_default()
                            })
                        })
                        .test_id("triage-workspace-diff-code"),
                    )
            },
        ))
}

#[derive(PartialEq)]
struct Checks(Vec<(String, Vec<ChecklistItem>)>);

impl fmt::Display for Checks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("checks")
    }
}

fn check(app: App, item: &ChecklistItem) -> El {
    let (status, token) = match item.status {
        ChecklistStatus::Pass => ("Passed", ColorToken::Success),
        ChecklistStatus::Fail => ("Failed", ColorToken::Danger),
        ChecklistStatus::Skipped => ("Skipped", ColorToken::TextMuted),
        ChecklistStatus::Pending => ("Pending", ColorToken::Warning),
    };
    let mut entry = col().gap(2.0).child(
        row()
            .gap(8.0)
            .child(
                text(item.label.clone())
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(12.0)
                    .text_wrap(TextWrap::Words),
            )
            .child(
                text(status)
                    .text_size(11.0)
                    .text_color(move |r: &mut ReadCx<'_>| app.color(r, token)),
            ),
    );
    if let Some(detail) = &item.detail {
        entry = entry.child(quiet_text(app, detail.clone()).text_wrap(TextWrap::Words));
    }
    entry
}

fn workspace_preview(diff: &WorkspaceDiff, target: Option<&str>) -> Option<String> {
    let available = || diff.files.iter().filter(|file| !file.lines.is_empty());
    let file = target
        .and_then(|path| available().find(|file| file.path == path))
        .or_else(|| available().next())?;
    let lines = file
        .lines
        .iter()
        .take(24)
        .enumerate()
        .take_while(|(index, line)| *index == 0 || line.kind != DiffLineKind::Header);
    let mut preview = file.path.clone();
    for (_, line) in lines {
        let marker = match line.kind {
            DiffLineKind::Added => "+",
            DiffLineKind::Removed => "-",
            DiffLineKind::Context => " ",
            DiffLineKind::Header => "",
        };
        preview.push('\n');
        preview.push_str(marker);
        preview.push_str(&line.text);
    }
    Some(preview)
}

fn first_hunk(diff: &str) -> Option<String> {
    let mut lines = diff.lines();
    let mut file = None;
    while let Some(line) = lines.next() {
        if let Some(name) = line.strip_prefix("+++ ") {
            file = Some(name);
        }
        if line.starts_with("@@ ") {
            let mut hunk = Vec::new();
            hunk.extend(file);
            hunk.push(line);
            hunk.extend(
                lines
                    .take_while(|line| !line.starts_with("@@ ") && !line.starts_with("diff --git "))
                    .take(24),
            );
            return Some(hunk.join("\n"));
        }
    }
    None
}

fn proposed_diff(old: &str, new: &str) -> String {
    [("-", old), ("+", new)]
        .into_iter()
        .flat_map(|(mark, value)| {
            value
                .lines()
                .take(15)
                .map(move |line| format!("{mark} {line}\n"))
        })
        .collect()
}

fn diff_well(app: App, mut patch: impl FnMut(&mut ReadCx<'_>) -> String + 'static) -> El {
    code_well(app, move |r: &mut ReadCx<'_>| {
        let text = patch(r);
        let added = app.color(r, DIFF_ADDED);
        let removed = app.color(r, DIFF_REMOVED);
        let mut body = rich();
        for line in text.split_inclusive('\n') {
            let color = if line.starts_with('+') {
                Some(added)
            } else if line.starts_with('-') {
                Some(removed)
            } else {
                None
            };
            body = match color {
                Some(color) => body.span(
                    line,
                    RichSpan {
                        color: Some(color.into()),
                        ..Default::default()
                    },
                ),
                None => body.text(line),
            };
        }
        body
    })
}

fn code_well(app: App, body: impl IntoText) -> El {
    col()
        .min_w(0.0)
        .max_h(195.0)
        .overflow_y(Overflow::Scroll)
        .p(8.0)
        .rounded(8.0)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, WELL))
        .child(
            text(body)
                .role(Role::Code)
                .text_family(FontFamilyToken::Mono)
                .text_size(12.0)
                .text_wrap(TextWrap::Words),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_preview_stops_before_the_next_hunk() {
        let patch = "diff --git a/test b/test\n--- a/test\n+++ b/test\n@@ -1 +1 @@\n-before\n+after\n@@ -30 +30 @@\n-elsewhere";
        assert_eq!(
            first_hunk(patch).as_deref(),
            Some("b/test\n@@ -1 +1 @@\n-before\n+after")
        );
        assert_eq!(first_hunk("diff --git a/test b/test"), None);
    }
}
