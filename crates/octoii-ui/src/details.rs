use std::{path::PathBuf, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Size, button, icon_button, progress, separator};
use octoii_core::{
    agent::ThreadEvent,
    catalog::{ThreadStatus, WorkspaceSpec},
    llm::Usage,
    view::ViewKind,
};
use octoii_runtime::{reactive::ThreadProjection, workspace::WorkspaceDiff};

use crate::{
    App, panel,
    thread::{SharedThread, keyed_by, thread_link, workspace},
};

pub(crate) fn float(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    col()
        .test_id("thread-details-float")
        .align_self(AlignItems::Start)
        .shrink(0.0)
        .w(280.0)
        .min_w(0.0)
        .max_h(rel(0.95))
        .mt(8.0)
        .mr(12.0)
        .rounded(RadiusToken::Lg)
        .shadow(ShadowToken::Lg)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border))
        .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Background))
        .p(8.0)
        .child(panel_content(b, app, thread, projection))
}

pub(crate) fn content(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let id = thread.to_owned();
    let projection = b.memo(move |r| SharedThread(app.data.thread(r, &id)));
    panel_content(b, app, thread, projection)
}

fn panel_content(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let workspace_id = thread.to_owned();
    let repo_id = thread.to_owned();
    let lineage_id = thread.to_owned();
    let mut cached = None;
    let mut spending_summary = None;
    let usage = b.memo(move |r| {
        r.with(projection, |projection| {
            let Some(thread) = &projection.0 else {
                cached = None;
                spending_summary = None;
                return None;
            };
            if !cached.as_ref().is_some_and(|(events, start)| {
                Arc::ptr_eq(events, &thread.events) && *start == thread.active_window_start
            }) {
                spending_summary = spending(thread);
                cached = Some((thread.events.clone(), thread.active_window_start));
            }
            spending_summary.clone()
        })
    });
    col()
        .test_id("thread-details-content")
        .label("Thread details")
        .w(264.0)
        .max_h(500.0)
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .gap(6.0)
        .child(
            row()
                .align(AlignItems::Center)
                .child(
                    text("Thread details")
                        .grow(1.0)
                        .min_w(0.0)
                        .text_size(FontSizeToken::Sm)
                        .text_weight(600),
                )
                .child(
                    icon_button(icons::X, "Close thread details")
                        .test_id("thread-details-close")
                        .on_press(move |w| w.set(app.details_open, false)),
                ),
        )
        .child(keyed_by(
            "workspace-details",
            move |r| workspace_details(r, app, &workspace_id),
            |_, info| info.as_ref().map_or_else(el, workspace_section),
        ))
        .child(extensions(b, app, &repo_id, projection))
        .child(keyed_by(
            "thread-lineage",
            move |r| lineage(r, app, &lineage_id),
            move |_, (parent, children)| {
                if parent.is_none() && children.is_empty() {
                    return el();
                }
                section("Lineage")
                    .children(
                        parent
                            .iter()
                            .map(|id| lineage_row(app, id, "Parent", icons::CORNER_LEFT_UP)),
                    )
                    .children(children.iter().map(|child| {
                        lineage_row(app, &child.id, status(child.status), icons::GIT_BRANCH)
                    }))
            },
        ))
        .child(keyed_by(
            "thread-spending",
            move |r| {
                let usage = r.get(usage)?;
                let model = r.with(projection, |projection| {
                    projection
                        .0
                        .as_ref()?
                        .meta
                        .as_ref()
                        .map(|meta| meta.model.clone())
                });
                let limit = r.with(app.models, |models| {
                    models
                        .iter()
                        .find(|model_info| Some(&model_info.id) == model.as_ref())?
                        .context_length
                });
                Some((usage, limit))
            },
            |b, usage| {
                usage
                    .as_ref()
                    .map_or_else(el, |(usage, limit)| usage_section(b, usage, *limit))
            },
        ))
}

#[derive(Clone, PartialEq)]
struct WorkspaceDetails {
    name: String,
    host: String,
    path: String,
    connection: Option<String>,
}

fn workspace_details(r: &mut ReadCx<'_>, app: App, thread: &str) -> Option<WorkspaceDetails> {
    let workspace = workspace(r, app, thread)?;
    let local = workspace.host_device_id == app.local_device(r);
    let host = host_name(r, app, &workspace);
    let connection = (!local)
        .then(|| {
            r.with(app.data.catalog, |catalog| {
                let (peer, _) = catalog
                    .devices
                    .iter()
                    .find(|(_, device)| device.id == workspace.host_device_id)?;
                let path = catalog.peer_paths.get(peer)?;
                Some(format!("{:?} · {} ms", path.via, path.rtt_ms))
            })
        })
        .flatten();
    let path = workspace_root(r, app, thread).unwrap_or(workspace.root_path);
    Some(WorkspaceDetails {
        name: workspace.name,
        host,
        path,
        connection,
    })
}

pub(crate) fn host_name(r: &mut ReadCx<'_>, app: App, workspace: &WorkspaceSpec) -> String {
    if workspace.host_device_id == app.local_device(r) {
        return "This device".into();
    }
    r.with(app.data.catalog, |catalog| {
        catalog
            .devices
            .values()
            .find(|device| device.id == workspace.host_device_id)
            .map(|device| device.name.clone())
            .unwrap_or_else(|| "Remote device".into())
    })
}

fn workspace_root(r: &mut ReadCx<'_>, app: App, thread: &str) -> Option<String> {
    r.with(app.workspace_info, |workspaces| {
        workspaces.get(thread)?.root.clone()
    })
}

pub(crate) fn local_workspace_path(r: &mut ReadCx<'_>, app: App, thread: &str) -> Option<PathBuf> {
    let workspace = workspace(r, app, thread)?;
    if workspace.host_device_id != app.local_device(r) {
        return None;
    }
    let root = workspace_root(r, app, thread).unwrap_or(workspace.root_path);
    Some(PathBuf::from(root))
}

fn workspace_section(info: &WorkspaceDetails) -> El {
    let path = info.path.clone();
    section("Workspace & host")
        .child(detail_row("Workspace", &info.name))
        .child(detail_row("Host", &info.host))
        .children(
            info.connection
                .as_ref()
                .map(|connection| detail_row("Connection", connection)),
        )
        .child(
            row()
                .gap(4.0)
                .align(AlignItems::Center)
                .child(
                    text(&path)
                        .test_id("thread-details-workspace-path")
                        .max_lines(2)
                        .text_overflow(TextOverflow::Ellipsis)
                        .text_size(FontSizeToken::Xs)
                        .text_color(ColorToken::TextMuted)
                        .min_w(0.0)
                        .grow(1.0),
                )
                .child(
                    icon_button(icons::COPY, "Copy workspace path")
                        .test_id("thread-details-copy-path")
                        .on_press(move |w| {
                            w.request_service(
                                ServiceRequest::WriteClipboardText { text: path.clone() },
                                |_, _| {},
                            );
                        }),
                ),
        )
}

pub(crate) fn change_counts(diff: &WorkspaceDiff) -> (usize, u64, u64) {
    let (added, removed) = diff
        .files
        .iter()
        .fold((0u64, 0u64), |(added, removed), file| {
            (
                added.saturating_add(file.added),
                removed.saturating_add(file.removed),
            )
        });
    (diff.files.len(), added, removed)
}

#[derive(Clone, PartialEq)]
struct Extensions {
    branch: Option<String>,
    changes: Option<(usize, u64, u64)>,
    terminals: Vec<(String, String)>,
    watches: Vec<(String, String)>,
}

fn extensions(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let id = thread.to_owned();
    let terminals = b.memo(move |r| {
        r.with(projection, |projection| {
            projection
                .0
                .iter()
                .flat_map(|thread| thread.views.values())
                .filter(|view| view.open && view.kind() == ViewKind::Terminal)
                .map(|view| (view.id.clone(), view.title.clone()))
                .collect::<Vec<_>>()
        })
    });
    let watches = b.memo(move |r| {
        r.with(projection, |projection| {
            projection
                .0
                .iter()
                .flat_map(|thread| thread.active_watches.values())
                .map(|watch| (watch.id.clone(), watch.reason.clone()))
                .collect::<Vec<_>>()
        })
    });
    let terminal_thread = thread.to_owned();
    el().child(keyed_by(
        "thread-extensions",
        move |r| {
            let (branch, changes) = r.with(app.workspace_info, |workspaces| {
                workspaces
                    .get(&id)
                    .map(|diff| (diff.branch.clone(), Some(change_counts(diff))))
                    .unwrap_or_default()
            });
            Extensions {
                branch,
                changes,
                terminals: r.get(terminals),
                watches: r.get(watches),
            }
        },
        move |_, extensions| {
            if extensions.branch.is_none()
                && extensions.changes.is_none()
                && extensions.terminals.is_empty()
                && extensions.watches.is_empty()
            {
                return el();
            }
            section("Extensions")
                .children(
                    extensions
                        .branch
                        .as_ref()
                        .map(|branch| detail_row("Branch", branch)),
                )
                .children(extensions.changes.filter(|(files, _, _)| *files > 0).map(
                    |(files, added, removed)| {
                        button(
                            format!("{files} files changed · +{added} −{removed}"),
                            Size::Sm,
                            ButtonVariant::Ghost,
                        )
                        .test_id("thread-details-changes")
                        .align_self(AlignItems::Start)
                        .on_press(move |w| panel::open_changes(w, &app, None))
                    },
                ))
                .children(extensions.terminals.iter().map(|(id, title)| {
                    let thread = terminal_thread.clone();
                    let view = id.clone();
                    button(title, Size::Sm, ButtonVariant::Ghost)
                        .test_id(format!("thread-details-terminal-{id}"))
                        .align_self(AlignItems::Start)
                        .on_press(move |w| panel::open_view(w, &app, &thread, &view))
                }))
                .children(extensions.watches.iter().map(|(id, reason)| {
                    detail_row("Watch", reason).test_id(format!("thread-details-watch-{id}"))
                }))
        },
    ))
}

#[derive(Clone, PartialEq)]
struct Child {
    id: String,
    status: ThreadStatus,
}

fn lineage(r: &mut ReadCx<'_>, app: App, thread: &str) -> (Option<String>, Vec<Child>) {
    r.with(app.data.catalog, |catalog| {
        let parent = catalog
            .threads
            .get(thread)
            .and_then(|thread| thread.parent_thread_id.clone());
        let children = catalog
            .threads
            .values()
            .filter(|summary| summary.parent_thread_id.as_deref() == Some(thread))
            .map(|summary| Child {
                id: summary.id.clone(),
                status: summary.status,
            })
            .collect();
        (parent, children)
    })
}

pub(crate) fn now(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let id = thread.to_owned();
    let children = b.memo(move |r| {
        lineage(r, app, &id)
            .1
            .into_iter()
            .filter(|child| {
                matches!(
                    child.status,
                    ThreadStatus::Running | ThreadStatus::WaitingApproval
                )
            })
            .collect::<Vec<_>>()
    });
    el().child(keyed_by(
        "active-children",
        move |r| r.get(children),
        move |_, children| {
            if children.is_empty() {
                return el();
            }
            row()
                .test_id("thread-now")
                .align(AlignItems::Center)
                .wrap(FlexWrap::Wrap)
                .gap(5.0)
                .py(6.0)
                .child(
                    text("Now")
                        .text_size(FontSizeToken::Xs)
                        .text_color(ColorToken::TextMuted),
                )
                .children(children.iter().map(|child| {
                    lineage_row(app, &child.id, status(child.status), icons::ACTIVITY)
                }))
        },
    ))
}

fn lineage_row(app: App, id: &str, status: &str, glyph: icons::LucideIcon) -> El {
    row()
        .align(AlignItems::Center)
        .gap(4.0)
        .min_w(0.0)
        .child(
            icon(glyph.into())
                .size(13.0)
                .text_color(ColorToken::TextMuted)
                .a11y_hidden(),
        )
        .child(thread_link(app, id).shrink(1.0))
        .child(
            text(status)
                .shrink(0.0)
                .text_size(FontSizeToken::Xs)
                .text_color(ColorToken::TextMuted),
        )
}

fn status(status: ThreadStatus) -> &'static str {
    match status {
        ThreadStatus::Running => "Running",
        ThreadStatus::WaitingApproval => "Needs you",
        ThreadStatus::Idle => "Idle",
        ThreadStatus::Dormant => "Dormant",
    }
}

#[derive(Clone, PartialEq)]
struct Spending {
    context: Option<u64>,
    usage: Usage,
}

fn spending(thread: &ThreadProjection) -> Option<Spending> {
    let mut total = Usage::default();
    let mut context = None;
    let mut found = false;
    let mut complete_cost = true;
    for (&seq, event) in thread.events.iter() {
        let ThreadEvent::AssistantTurn(reply) = event.as_ref() else {
            continue;
        };
        found = true;
        if seq >= thread.active_window_start {
            context = reply.context_tokens.or(Some(reply.usage.input_tokens));
        }
        let usage = reply.usage;
        total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
        total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
        total.cached_tokens = total.cached_tokens.saturating_add(usage.cached_tokens);
        complete_cost &= usage.cost_nanodollars.is_some();
        if let Some(cost) = usage.cost_nanodollars {
            total.cost_nanodollars = Some(total.cost_nanodollars.unwrap_or(0).saturating_add(cost));
        }
    }
    if !complete_cost {
        total.cost_nanodollars = None;
    }
    found.then_some(Spending {
        context,
        usage: total,
    })
}

fn usage_section(b: &mut BuildCx<'_>, spending: &Spending, limit: Option<u64>) -> El {
    let usage = spending.usage;
    let mut body = section("Context & spending").test_id("thread-details-usage");
    if let (Some(used), Some(limit)) = (spending.context, limit.filter(|limit| *limit > 0)) {
        body = body
            .child(detail_row("Context", &format!("{used} / {limit} tokens")))
            .child(
                progress(b.signal(Some(used as f64)), limit as f64)
                    .test_id("thread-details-context"),
            );
    } else if let Some(used) = spending.context {
        body = body.child(detail_row("Context", &format!("{used} tokens")));
    }
    body = body.child(detail_row(
        "Usage",
        &format!("{} in · {} out", usage.input_tokens, usage.output_tokens),
    ));
    if usage.cached_tokens > 0 {
        body = body.child(detail_row(
            "Cached",
            &format!("{} tokens", usage.cached_tokens),
        ));
    }
    if let Some(cost) = usage.cost_nanodollars {
        body = body.child(detail_row("Cost", &format!("${:.4}", cost as f64 / 1e9)));
    }
    body
}

fn section(label: &str) -> El {
    col().gap(5.0).pb(3.0).min_w(0.0).child(separator()).child(
        text(label)
            .text_size(FontSizeToken::Xs)
            .text_color(ColorToken::TextMuted)
            .text_weight(600),
    )
}

fn detail_row(label: &str, value: &str) -> El {
    row()
        .align(AlignItems::Start)
        .gap(6.0)
        .min_w(0.0)
        .child(
            text(label)
                .grow(1.0)
                .min_w(0.0)
                .text_size(FontSizeToken::Xs)
                .text_color(ColorToken::TextMuted),
        )
        .child(
            text(value)
                .min_w(0.0)
                .max_lines(2)
                .text_overflow(TextOverflow::Ellipsis)
                .text_size(FontSizeToken::Xs),
        )
}
