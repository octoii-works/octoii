use octara::prelude::*;
use octoii_core::{
    agent::ToolEffectInput,
    routing::DeviceSelector,
    view::{ChecklistItem, ChecklistStatus, SurfaceContent, ViewPayload, ViewTarget},
};
use octoii_runtime::workspace::DiffScope;

use super::{RequestKey, approve_key};
use crate::{
    App,
    approval::{argument, arguments_json, first_hunk, proposed_diff, workspace_preview},
    design::{
        controls::{nav_row, quiet_text},
        keyed_by,
    },
    panel,
    theme::{DIFF_ADDED, DIFF_REMOVED, WELL},
};

pub(super) fn load_workspace_evidence(w: &mut WriteCx<'_>, app: App, thread: &str) {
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

pub(super) fn effect_preview(
    b: &mut BuildCx<'_>,
    app: App,
    key: &RequestKey,
    index: usize,
    call: &ToolEffectInput,
) -> El {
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
    if let Some(path) = argument(call, "path").or_else(|| argument(call, "cwd")) {
        preview = preview.child(quiet_text(app, path.to_owned()).text_wrap(TextWrap::Words));
    }
    if let Some(command) = argument(call, "command") {
        preview =
            preview.child(code_well(app, command.to_owned()).test_id(format!("{id}-command")));
    }
    match call.call.name.as_str() {
        "edit" => {
            if let (Some(old), Some(new)) = (argument(call, "old"), argument(call, "new")) {
                let patch = proposed_diff(old, new);
                preview = preview
                    .child(diff_well(app, move |_| patch.clone()).test_id(format!("{id}-diff")));
            }
        }
        "write" => {
            if let Some(content) = argument(call, "content") {
                preview = preview
                    .child(code_well(app, content.to_owned()).test_id(format!("{id}-content")));
            }
        }
        _ => {}
    }
    let arguments = arguments_json(call);
    let expanded = b.signal(false);
    let shortcuts = key.clone();
    preview
        .child(
            nav_row(app, text("Tool arguments"))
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

pub(super) fn evidence_context(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    target: Option<String>,
) -> El {
    let views = panel::durable_views(b, app.data.threads, thread);
    let evidence = b.memo(move |r| {
        r.with(views, |views| {
            let Some(views) = views else {
                return (Vec::new(), None);
            };
            let checks = views
                .0
                .values()
                .filter_map(|view| {
                    if let ViewPayload::Surface(SurfaceContent::Checklist { items }) = &view.content
                    {
                        Some((view.title.clone(), items.clone()))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            let patch = views.0.values().find_map(|view| {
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
        })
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
        .child(keyed_by(
            "checks",
            move |r| r.with(evidence, |evidence| evidence.0.clone()),
            move |_, checks| {
                if checks.is_empty() {
                    return el();
                }
                let mut checked = col().test_id("triage-checks").gap(7.0);
                for (title, items) in checks {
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
