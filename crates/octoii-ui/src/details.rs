use std::{path::PathBuf, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{button, headless::DisclosureState, icon_button, progress};
use octoii_client::{
    reactive::ThreadProjection,
    workspace::{DiffScope, WorkspaceDiff},
};
use octoii_core::{
    agent::ThreadEvent,
    catalog::{ThreadStatus, ThreadSummary, WorkspaceSpec},
    llm::Usage,
    view::ViewKind,
};

use octoii_ui_views::panel::PanelState;

use crate::{
    App,
    bridge::{EventChanges, SharedEvents, SharedThread, SharedWatches},
    design::{
        controls::{diff_badge, thread_link},
        keyed_by,
        navigation::history_controls,
        surface::{hairline_divider, inspector_surface},
        tokens::{DETAILS_FLOAT_WIDTH, HEADER_HEIGHT, SPACE_1, SPACE_2, SPACE_3, SPACE_4},
    },
    panel,
};

pub(crate) fn float(
    b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
    open: Signal<bool>,
) -> El {
    inspector_surface(DETAILS_FLOAT_WIDTH)
        .test_id("thread-details-float")
        .max_h(rel(0.92))
        .mt(SPACE_4)
        .mr(SPACE_4)
        .ml(SPACE_3)
        .overflow_y(Overflow::Scroll)
        .contain_content()
        .child(panel_content(b, app, projection, Some(open)))
}

pub(crate) fn content(
    b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
    open: Signal<bool>,
) -> El {
    panel_content(b, app, projection, Some(open))
        .w(264.0)
        .max_h(500.0)
        .overflow_y(Overflow::Scroll)
}

#[ui]
pub(crate) fn compact(b: &mut BuildCx<'_>, app: App) -> El {
    let projection = b.memo(move |r| {
        SharedThread(
            r.get(app.layout.current)
                .and_then(|id| app.data.thread(r, &id)),
        )
    });
    col()
        .test_id("thread-details-page")
        .size(rel(1.0))
        .min_w(0.0)
        .min_h(0.0)
        .child(
            row()
                .window_drag_region(true)
                .align(AlignItems::Center)
                .shrink(0.0)
                .gap(SPACE_2)
                .style_with(move |r, style| {
                    let chrome = r.get(app.layout.chrome_padding);
                    style
                        .min_h(HEADER_HEIGHT.max(chrome.bottom))
                        .pl(SPACE_3 + chrome.left)
                        .pr(SPACE_3 + chrome.right)
                })
                .child(history_controls(
                    "navigation",
                    app.layout.workspace,
                    move |w, step| app.travel(w, step),
                ))
                .child(
                    text("Thread details")
                        .id("workbench-route-focus")
                        .focusable()
                        .tab_index(-1)
                        .role(Role::Heading)
                        .level(1),
                ),
        )
        .child(hairline_divider())
        .child(
            panel_content(b, app, projection, None)
                .grow(1.0)
                .overflow_y(Overflow::Scroll),
        )
}

fn panel_content(
    b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
    open: Option<Signal<bool>>,
) -> El {
    let mut spending = SpendingCache::default();
    let mut spending_thread = None;
    let usage = b.memo(move |r| {
        let thread = r.get(app.layout.current);
        if spending_thread != thread {
            spending_thread = thread;
            spending = SpendingCache::default();
        }
        r.with(projection, |projection| {
            let Some(thread) = &projection.0 else {
                spending = SpendingCache::default();
                return None;
            };
            spending.update(thread)
        })
    });
    let model = b.memo_with(None::<Arc<str>>, move |r, cached_model| {
        r.with(projection, |projection| {
            let model = projection
                .0
                .as_ref()
                .and_then(|thread| thread.meta.as_ref())
                .map(|meta| meta.model.as_str());
            if cached_model.as_deref() == model {
                return false;
            }
            *cached_model = model.map(Arc::from);
            true
        })
    });
    let created = b.memo(move |r| {
        r.with(projection, |projection| {
            Some(
                projection
                    .0
                    .as_ref()?
                    .meta
                    .as_ref()?
                    .created_hlc
                    .physical_ms,
            )
        })
    });
    let children =
        app.data
            .summaries
            .read_only()
            .filter_with(b, app.layout.current, |summary, thread| {
                thread.is_some() && &summary.parent_thread_id == thread
            });
    let children = children.map(b, Child::from_summary);
    let children = b.memo(move |r| child_rows(r, children));
    let path = DisclosureState::new(b, false);
    b.watch(
        move |r| r.get(app.layout.current),
        move |w, _, _| {
            path.set_open(w, false);
        },
    );
    col()
        .test_id("thread-details-content")
        .role(Role::Group)
        .label("Thread details")
        .min_w(0.0)
        .min_h(0.0)
        .child(keyed_by(
            "workspace-details",
            move |r| {
                let id = r.get(app.layout.current)?;
                workspace_details(r, app, &id)
            },
            move |_, info| workspace_section(info.as_ref(), open, path),
        ))
        .child(repository(app, PanelState::from_context(b)))
        .child(activities(b, app, projection))
        .child(keyed_by(
            "thread-lineage",
            move |r| {
                let (parent, updated) = r
                    .get(app.layout.current)
                    .and_then(|id| {
                        r.with_row(app.data.summaries, &id, |row| {
                            row.map(|summary| {
                                (
                                    summary.parent_thread_id.clone(),
                                    Some(summary.updated_hlc.physical_ms),
                                )
                            })
                        })
                    })
                    .unwrap_or_default();
                let span = updated
                    .and_then(|updated| updated.checked_sub(r.get(created)?))
                    .filter(|span| *span >= 1000);
                (parent, r.get(children), span)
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
                let model = r.get(model);
                let limit = r.with(app.composer.models, |models| {
                    models
                        .iter()
                        .find(|model_info| Some(model_info.id.as_str()) == model.as_deref())?
                        .context_length
                });
                Some((usage, limit))
            },
            move |b, usage| {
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
    let workspace = app.data.workspace(r, thread)?;
    let this_device = app.local_device(r);
    let (host_device, checkout) = workspace.select_checkout(this_device)?;
    let local = host_device == this_device;
    let host = host_name(r, app, &workspace);
    let connection = (!local)
        .then(|| {
            r.with(app.data.catalog, |catalog| {
                let (peer, _) = catalog
                    .devices
                    .iter()
                    .find(|(_, device)| device.id == host_device)?;
                let path = catalog.peer_paths.get(peer)?;
                Some(format!("{:?} · {} ms", path.via, path.rtt_ms))
            })
        })
        .flatten();
    let path = workspace_root(r, app, thread).unwrap_or_else(|| checkout.root_path.clone());
    Some(WorkspaceDetails {
        name: workspace.name,
        host,
        path,
        connection,
    })
}

pub(crate) fn host_name(r: &mut ReadCx<'_>, app: App, workspace: &WorkspaceSpec) -> String {
    let local = app.local_device(r);
    let Some((host, _)) = workspace.select_checkout(local) else {
        return "No ready checkout".into();
    };
    if host == local {
        return "This device".into();
    }
    r.with(app.data.catalog, |catalog| {
        catalog
            .devices
            .values()
            .find(|device| device.id == host)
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
    let workspace = app.data.workspace(r, thread)?;
    let checkout = workspace.checkout(app.local_device(r))?;
    let root = workspace_root(r, app, thread).unwrap_or_else(|| checkout.root_path.clone());
    Some(PathBuf::from(root))
}

fn workspace_section(
    info: Option<&WorkspaceDetails>,
    open: Option<Signal<bool>>,
    disclosure: DisclosureState,
) -> El {
    let close = open.map(|open| {
        icon_button(icons::X)
            .label("Close thread details")
            .build()
            .test_id("thread-details-close")
            .on_press(move |w| w.set(open, false))
    });
    let header = row()
        .min_w(0.0)
        .align(AlignItems::Center)
        .gap(SPACE_2)
        .pl(SPACE_4)
        .pr(SPACE_2);
    let Some(info) = info else {
        if close.is_none() {
            return el();
        }
        return header
            .py(SPACE_2)
            .child(
                text("Thread details")
                    .min_w(0.0)
                    .grow(1.0)
                    .text_size(13.0)
                    .text_weight(500),
            )
            .children(close);
    };
    let host = info.connection.as_ref().map_or_else(
        || info.host.clone(),
        |connection| format!("{} · {connection}", info.host),
    );
    let path = info.path.clone();
    col()
        .role(Role::Group)
        .label("Workspace and host")
        .py(SPACE_2)
        .child(
            header
                .child(
                    disclosure.button(
                        button("")
                            .sm()
                            .ghost()
                            .build()
                            .child(
                                detail_row(icons::LAPTOP, info.name.clone(), Some(aside(host)))
                                    .grow(1.0)
                                    .child(
                                        icon(icons::CHEVRON_DOWN.into()).size(12.0).a11y_hidden(),
                                    ),
                            )
                            .test_id("thread-details-workspace")
                            .label("Workspace path")
                            .px(0.0)
                            .text_weight(400)
                            .grow(1.0)
                            .min_w(0.0),
                    ),
                )
                .children(close),
        )
        .child(disclosure.panel(move |_| {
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
                    icon_button(icons::COPY)
                        .label("Copy workspace path")
                        .build()
                        .test_id("thread-details-copy-path")
                        .on_press(move |w| {
                            w.request_service(
                                ServiceRequest::WriteClipboard {
                                    items: vec![ClipboardItem::Text(copy.clone())],
                                },
                                |_, _| {},
                            );
                        }),
                )
        }))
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
    diff_badge(added, removed)
}

fn repository(app: App, panel: PanelState) -> View {
    keyed_by(
        "thread-repository",
        move |r| {
            let id = r.get(app.layout.current)?;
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
                        if let Some(thread) = w.get(app.layout.current) {
                            panel.set_change_scope(w, &thread, DiffScope::Uncommitted);
                            panel::open_changes(w, &app, panel, None);
                        }
                    })
                }))
        },
    )
}

fn activities(b: &mut BuildCx<'_>, app: App, projection: ReadSignal<SharedThread>) -> View {
    let panel = PanelState::from_context(b);
    let views = b.memo(move |r| {
        r.with(projection, |projection| {
            Some(panel::SharedRows(projection.0.as_ref()?.views.clone()))
        })
    });
    let terminals = b.memo(move |r| {
        r.with(views, |views| {
            views
                .iter()
                .flat_map(|views| views.0.values())
                .filter(|view| view.open && view.kind() == ViewKind::Terminal)
                .map(|view| (view.id.clone(), view.title.clone()))
                .collect::<Vec<_>>()
        })
    });
    let active_watches = b.memo(move |r| {
        r.with(projection, |projection| {
            projection
                .0
                .as_ref()
                .map(|thread| SharedWatches(thread.active_watches.clone()))
        })
    });
    let watches = b.memo(move |r| {
        r.with(active_watches, |watches| {
            watches
                .iter()
                .flat_map(|watches| watches.0.values())
                .filter(|watch| watch.is_armed())
                .map(|watch| (watch.id.clone(), watch.reason.clone()))
                .collect::<Arc<[_]>>()
        })
    });
    keyed_by(
        "thread-activities",
        move |r| (r.get(terminals), r.get(watches)),
        move |_, (terminals, watches)| {
            if terminals.is_empty() && watches.is_empty() {
                return el();
            }
            section("Terminals and watches")
                .children(terminals.iter().map(|(id, title)| {
                    let view = id.clone();
                    detail_button(detail_row(
                        icons::SQUARE_TERMINAL,
                        title.clone(),
                        Some(aside("Terminal")),
                    ))
                    .test_id(format!("thread-details-terminal-{id}"))
                    .label(format!("Open terminal {title}"))
                    .on_press(move |w| {
                        if let Some(thread) = w.get(app.layout.current) {
                            panel::open_view(w, &app, panel, &thread, &view);
                        }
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

impl Child {
    fn from_summary(summary: &ThreadSummary) -> Self {
        Self {
            id: summary.id.clone(),
            status: summary.status,
        }
    }
}

fn child_threads(b: &mut BuildCx<'_>, app: App, thread: &str) -> ReadList<String, Child> {
    let id = thread.to_owned();
    let children = app.data.summaries.read_only().filter(b, move |summary| {
        summary.parent_thread_id.as_deref() == Some(id.as_str())
    });
    children.map(b, Child::from_summary)
}

fn child_rows(r: &mut ReadCx<'_>, children: ReadList<String, Child>) -> Vec<Child> {
    let mut keys = r.keys(children);
    // Catalog order is by key. The source list can receive appended rows.
    keys.sort_unstable();
    keys.into_iter()
        .filter_map(|key| r.get_row(children, &key))
        .collect()
}

pub(crate) fn now(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let children = child_threads(b, app, thread).filter(b, |child| {
        matches!(
            child.status,
            ThreadStatus::Running | ThreadStatus::WaitingApproval
        )
    });
    el().child(keyed_by(
        "active-children",
        move |r| child_rows(r, children),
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
        ThreadStatus::Failed => "Failed",
    }
}

#[derive(Clone, PartialEq)]
struct Spending {
    context: Option<u64>,
    usage: Usage,
    partial: bool,
}

#[derive(Default)]
struct SpendingCache {
    source: Option<SharedEvents>,
    total: Option<Usage>,
    latest_context: Option<(u64, u64)>,
}

impl SpendingCache {
    fn update(&mut self, thread: &ThreadProjection) -> Option<Spending> {
        let events = SharedEvents::from(thread);
        if let Some(changes) = events.changes_since(self.source.as_ref()) {
            let range = match changes {
                EventChanges::Append(range) => range,
                EventChanges::Reset(range) => {
                    self.total = None;
                    self.latest_context = None;
                    range
                }
            };
            for (&seq, event) in range {
                let ThreadEvent::AssistantTurn(reply) = event.as_ref() else {
                    continue;
                };
                let usage = reply.usage;
                self.latest_context =
                    Some((seq, reply.context_tokens.unwrap_or(usage.input_tokens)));
                let total = self.total.get_or_insert(Usage {
                    cost_nanodollars: Some(0),
                    ..Usage::default()
                });
                total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
                total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
                total.cached_tokens = total.cached_tokens.saturating_add(usage.cached_tokens);
                total.cost_nanodollars = total
                    .cost_nanodollars
                    .zip(usage.cost_nanodollars)
                    .map(|(left, right)| left.saturating_add(right));
            }
            self.source = Some(events);
        }
        Some(Spending {
            context: self
                .latest_context
                .and_then(|(seq, context)| (seq >= thread.active_window_start).then_some(context)),
            usage: self.total?,
            partial: thread.history_before.is_some(),
        })
    }
}

fn usage_section(b: &mut BuildCx<'_>, spending: &Spending, limit: Option<u64>) -> El {
    let usage = spending.usage;
    let title = if spending.partial {
        "Context and loaded usage"
    } else {
        "Context and spending"
    };
    let mut body = section(title).test_id("thread-details-usage");
    if let (Some(used), Some(limit)) = (spending.context, limit.filter(|limit| *limit > 0)) {
        let used_signal = b.signal(Some(used as f64));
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
                progress(used_signal)
                    .max(limit as f64)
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
        .px(SPACE_4)
        .pb(SPACE_3)
        .gap(SPACE_1)
        .child(hairline_divider().mb(SPACE_2))
}

fn detail_row(glyph: icons::LucideIcon, label: impl IntoText, end: Option<El>) -> El {
    row()
        .min_h(28.0)
        .min_w(0.0)
        .align(AlignItems::Center)
        .gap(SPACE_2)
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
                .text_size(13.0),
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
    button("")
        .sm()
        .ghost()
        .build()
        .child(content)
        .px(0.0)
        .py(0.0)
        .min_w(0.0)
        .justify(JustifyContent::Start)
        .text_weight(400)
}

#[cfg(test)]
mod tests {
    use octoii_core::llm::LlmResponse;

    use super::*;

    #[test]
    fn spending_follows_appends_compaction_and_rewrites() {
        let mut thread = ThreadProjection::default();
        let mut cache = SpendingCache::default();
        assert!(cache.update(&thread).is_none());
        let turn = |input_tokens, cost_nanodollars| {
            Arc::new(ThreadEvent::AssistantTurn(LlmResponse {
                usage: Usage {
                    input_tokens,
                    output_tokens: 3,
                    cost_nanodollars,
                    ..Usage::default()
                },
                ..LlmResponse::default()
            }))
        };
        Arc::make_mut(&mut thread.events).insert(1, turn(10, Some(25)));
        assert_eq!(
            cache.update(&thread).unwrap().usage.cost_nanodollars,
            Some(25)
        );
        Arc::make_mut(&mut thread.events).insert(3, turn(20, None));
        let spent = cache.update(&thread).unwrap();
        assert_eq!(spent.context, Some(20));
        assert_eq!(spent.usage.input_tokens, 30);
        assert_eq!(spent.usage.output_tokens, 6);
        assert_eq!(spent.usage.cost_nanodollars, None);
        thread.active_window_start = 4;
        let compacted = cache.update(&thread).unwrap();
        assert_eq!(compacted.context, None);
        assert_eq!(compacted.usage, spent.usage);
        Arc::make_mut(&mut thread.events).remove(&3);
        thread.history_revision += 1;
        let rewritten = cache.update(&thread).unwrap();
        assert_eq!(rewritten.usage.input_tokens, 10);
        assert_eq!(rewritten.usage.cost_nanodollars, Some(25));
    }
}
