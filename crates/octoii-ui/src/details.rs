use std::{path::PathBuf, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{ButtonVariant, Size, button_part, icon_button, progress, separator};
use octoii_core::{
    agent::ThreadEvent,
    catalog::{ThreadStatus, WorkspaceSpec},
    llm::Usage,
    view::ViewKind,
};
use octoii_runtime::{
    reactive::ThreadProjection,
    workspace::{DiffScope, WorkspaceDiff},
};

use crate::{
    App, panel,
    theme::{DIFF_ADDED, DIFF_REMOVED, POPOVER},
    thread::{SharedThread, keyed_by, thread_link, workspace},
};

pub(crate) fn float(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
    open: Signal<bool>,
) -> El {
    col()
        .test_id("thread-details-float")
        .align_self(AlignItems::Start)
        .shrink(0.0)
        .w(280.0)
        .min_w(0.0)
        .max_h(rel(0.95))
        .mt(12.0)
        .mx(12.0)
        .overflow_y(Overflow::Scroll)
        .rounded(RadiusToken::Lg)
        .shadow(ShadowToken::Lg)
        .border(1.0)
        .border_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Border))
        .bg(move |r: &mut ReadCx<'_>| app.color(r, POPOVER))
        .style_with(move |r, style| style.opacity(if r.get(app.settings_open) { 0.0 } else { 1.0 }))
        .child(panel_content(b, app, thread, projection, open))
}

pub(crate) fn content(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
    open: Signal<bool>,
) -> El {
    panel_content(b, app, thread, projection, open)
        .w(264.0)
        .max_h(500.0)
        .overflow_y(Overflow::Scroll)
}

fn panel_content(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
    open: Signal<bool>,
) -> El {
    let workspace_id = thread.to_owned();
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
        .role(Role::Group)
        .label("Thread details")
        .min_w(0.0)
        .min_h(0.0)
        .child(keyed_by(
            "workspace-details",
            move |r| workspace_details(r, app, &workspace_id),
            move |b, info| workspace_section(b, info.as_ref(), open),
        ))
        .child(repository(app, thread))
        .child(activities(app, thread, projection))
        .child(keyed_by(
            "thread-lineage",
            move |r| {
                let (parent, children) = lineage(r, app, &lineage_id);
                let updated = r.with_row(app.data.summaries, &lineage_id, |row| {
                    row.map(|summary| summary.updated_hlc.physical_ms)
                });
                let span = updated.and_then(|updated| {
                    r.with(projection, |p| {
                        let start = p.0.as_ref()?.meta.as_ref()?.created_hlc.physical_ms;
                        updated.checked_sub(start).filter(|span| *span >= 1000)
                    })
                });
                (parent, children, span)
            },
            move |_, (parent, children, span)| {
                if parent.is_none() && children.is_empty() && span.is_none() {
                    return el();
                }
                section("Lineage and timing")
                    .children(
                        parent
                            .iter()
                            .map(|id| lineage_row(app, id, "Parent", icons::CORNER_LEFT_UP)),
                    )
                    .children(children.iter().map(|child| {
                        lineage_row(app, &child.id, status(child.status), icons::GIT_BRANCH)
                    }))
                    .children(span.map(|span| {
                        let span = duration(span);
                        detail_row(icons::CLOCK, "Activity span", Some(aside(&span)))
                            .label(format!("Time from creation to last activity, {span}"))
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

fn workspace_section(
    b: &mut BuildCx<'_>,
    info: Option<&WorkspaceDetails>,
    open: Signal<bool>,
) -> El {
    let close = icon_button(icons::X, "Close thread details")
        .test_id("thread-details-close")
        .on_press(move |w| w.set(open, false));
    let header = row()
        .min_w(0.0)
        .align(AlignItems::Center)
        .gap(4.0)
        .pl(12.0)
        .pr(5.0);
    let Some(info) = info else {
        return header
            .child(
                text("Thread details")
                    .min_w(0.0)
                    .grow(1.0)
                    .text_size(FontSizeToken::Sm),
            )
            .child(close);
    };
    let host = info.connection.as_ref().map_or_else(
        || info.host.clone(),
        |connection| format!("{} · {connection}", info.host),
    );
    let path = info.path.clone();
    let path_open = b.signal(false);
    col()
        .role(Role::Group)
        .label("Workspace and host")
        .py(4.0)
        .child(
            header
                .child(
                    button_part(
                        detail_row(icons::LAPTOP, info.name.clone(), Some(aside(host)))
                            .grow(1.0)
                            .child(icon(icons::CHEVRON_DOWN.into()).size(12.0).a11y_hidden()),
                        Size::Sm,
                        ButtonVariant::Ghost,
                    )
                    .test_id("thread-details-workspace")
                    .label("Workspace path")
                    .px(0.0)
                    .text_weight(400)
                    .grow(1.0)
                    .min_w(0.0)
                    .expanded(path_open)
                    .on_press(move |w| w.update(path_open, |open| *open = !*open)),
                )
                .child(close),
        )
        .child(show(
            move |r| r.get(path_open),
            move |_| {
                let copy = path.clone();
                row()
                    .min_w(0.0)
                    .pl(12.0)
                    .pr(5.0)
                    .gap(4.0)
                    .align(AlignItems::Center)
                    .child(
                        detail_row(icons::FOLDER, path.clone(), None)
                            .test_id("thread-details-workspace-path")
                            .text_color(ColorToken::TextMuted)
                            .grow(1.0),
                    )
                    .child(
                        icon_button(icons::COPY, "Copy workspace path")
                            .test_id("thread-details-copy-path")
                            .on_press(move |w| {
                                w.request_service(
                                    ServiceRequest::WriteClipboardText { text: copy.clone() },
                                    |_, _| {},
                                );
                            }),
                    )
            },
        ))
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

pub(crate) fn changed_files(files: usize) -> String {
    if files == 1 {
        "1 changed file".to_owned()
    } else {
        format!("{files} changed files")
    }
}

pub(crate) fn diff_counts(added: u64, removed: u64) -> El {
    row()
        .shrink(0.0)
        .gap(4.0)
        .text_size(FontSizeToken::Xs)
        .children(
            (added > 0 || removed == 0).then(|| text(format!("+{added}")).text_color(DIFF_ADDED)),
        )
        .children((removed > 0).then(|| text(format!("−{removed}")).text_color(DIFF_REMOVED)))
}

fn repository(app: App, thread: &str) -> View {
    let id = thread.to_owned();
    let owner = id.clone();
    keyed_by(
        "thread-repository",
        move |r| {
            r.with(app.workspace_info, |workspaces| {
                let diff = workspaces.get(&id)?;
                let branch = diff
                    .branch
                    .clone()
                    .or_else(|| diff.worktree.then(|| "Detached HEAD".to_owned()));
                Some((branch, change_counts(diff)))
            })
        },
        move |_, repository| {
            let Some((branch, (files, added, removed))) = repository else {
                return el();
            };
            if branch.is_none() && *files == 0 {
                return el();
            }
            let owner = owner.clone();
            section("Repository")
                .children(
                    branch
                        .as_ref()
                        .map(|branch| detail_row(icons::GIT_BRANCH, branch.clone(), None)),
                )
                .children((*files > 0).then(|| {
                    let title = changed_files(*files);
                    detail_button(detail_row(
                        icons::FILE_DIFF,
                        "Changes",
                        Some(diff_counts(*added, *removed)),
                    ))
                    .test_id("thread-details-changes")
                    .label(format!("Review {title}, +{added} −{removed}"))
                    .on_press(move |w| {
                        app.panel
                            .set_change_scope(w, &owner, DiffScope::Uncommitted);
                        panel::open_changes(w, &app, None);
                    })
                }))
        },
    )
}

fn activities(app: App, thread: &str, projection: ReadSignal<SharedThread>) -> View {
    let owner = thread.to_owned();
    keyed_by(
        "thread-activities",
        move |r| {
            r.with(projection, |projection| {
                let Some(thread) = &projection.0 else {
                    return (Vec::new(), Vec::new());
                };
                let terminals = thread
                    .views
                    .values()
                    .filter(|view| view.open && view.kind() == ViewKind::Terminal)
                    .map(|view| (view.id.clone(), view.title.clone()))
                    .collect::<Vec<_>>();
                let watches = thread
                    .active_watches
                    .values()
                    .map(|watch| (watch.id.clone(), watch.reason.clone()))
                    .collect::<Vec<_>>();
                (terminals, watches)
            })
        },
        move |_, (terminals, watches)| {
            if terminals.is_empty() && watches.is_empty() {
                return el();
            }
            section("Terminals and watches")
                .children(terminals.iter().map(|(id, title)| {
                    let view = id.clone();
                    let owner = owner.clone();
                    detail_button(detail_row(
                        icons::SQUARE_TERMINAL,
                        title.clone(),
                        Some(aside("Terminal")),
                    ))
                    .test_id(format!("thread-details-terminal-{id}"))
                    .label(format!("Open terminal {title}"))
                    .on_press(move |w| {
                        panel::open_view(w, &app, &owner, &view);
                    })
                }))
                .children(watches.iter().map(|(id, reason)| {
                    detail_row(icons::RADIO, reason.clone(), Some(aside("Watch")))
                        .test_id(format!("thread-details-watch-{id}"))
                }))
        },
    )
}

fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{}d {}h", seconds / 86400, seconds % 86400 / 3600),
    }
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
        ThreadStatus::WaitingApproval => "Waiting for you",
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
    let mut body = section("Context and spending").test_id("thread-details-usage");
    if let (Some(used), Some(limit)) = (spending.context, limit.filter(|limit| *limit > 0)) {
        body = body
            .child(detail_row(
                icons::GAUGE,
                "Context",
                Some(aside(format!(
                    "{} / {}",
                    token_count(used),
                    token_count(limit)
                ))),
            ))
            .child(
                progress(b.signal(Some(used as f64)), limit as f64)
                    .test_id("thread-details-context")
                    .label("Context window")
                    .w(rel(1.0))
                    .min_h(8.0),
            );
    } else if let Some(used) = spending.context {
        body = body.child(detail_row(
            icons::GAUGE,
            "Context",
            Some(aside(format!("{} tokens", token_count(used)))),
        ));
    }
    let tokens = format!(
        "{} in · {} out",
        token_count(usage.input_tokens),
        token_count(usage.output_tokens)
    );
    let label = usage.cost_nanodollars.map_or_else(
        || "Usage".to_owned(),
        |cost| format!("${:.4}", cost as f64 / 1e9),
    );
    body = body.child(detail_row(icons::COINS, label, Some(aside(tokens))));
    if usage.cached_tokens > 0 {
        body = body.child(detail_row(
            icons::LAYERS,
            "Cached",
            Some(aside(format!(
                "{} tokens",
                token_count(usage.cached_tokens)
            ))),
        ));
    }
    body
}

fn token_count(tokens: u64) -> String {
    let (scale, suffix, precision) = match tokens {
        0..=999 => return tokens.to_string(),
        1_000..=999_999 => (1_000.0, 'K', 1),
        _ => (1_000_000.0, 'M', 2),
    };
    let scaled = format!("{:.*}", precision, tokens as f64 / scale);
    format!(
        "{}{suffix}",
        scaled.trim_end_matches('0').trim_end_matches('.')
    )
}

fn section(label: &str) -> El {
    col()
        .role(Role::Group)
        .label(label)
        .min_w(0.0)
        .px(12.0)
        .pb(5.0)
        .child(separator().mb(5.0))
}

fn detail_row(glyph: icons::LucideIcon, label: impl IntoText, end: Option<El>) -> El {
    row()
        .min_h(25.0)
        .min_w(0.0)
        .align(AlignItems::Center)
        .gap(8.0)
        .child(
            icon(glyph.into())
                .size(14.0)
                .shrink(0.0)
                .text_color(ColorToken::TextMuted)
                .a11y_hidden(),
        )
        .child(
            text(label)
                .min_w(0.0)
                .grow(1.0)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis)
                .text_size(FontSizeToken::Sm),
        )
        .children(end)
}

fn aside(value: impl IntoText) -> El {
    text(value)
        .min_w(0.0)
        .max_w(rel(0.54))
        .max_lines(1)
        .text_overflow(TextOverflow::Ellipsis)
        .text_size(FontSizeToken::Xs)
        .text_color(ColorToken::TextMuted)
}

fn detail_button(content: El) -> El {
    button_part(content, Size::Sm, ButtonVariant::Ghost)
        .px(0.0)
        .py(0.0)
        .min_w(0.0)
        .justify(JustifyContent::Start)
        .text_weight(400)
}
