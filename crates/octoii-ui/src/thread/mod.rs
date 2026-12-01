//! Thread conversation page: header, virtualized transcript, and dock.

use crate::cards;
use octoii_ui_views::panel::PanelState;
mod inbox;
mod message;
mod viewport;
mod work;

pub(crate) use viewport::ViewportMemory;

use std::{collections::BTreeSet, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    PopoverState, PopupOptions, button, headless::DisclosureState, icon_button, popover,
};
use octoii_client::workspace::{DiffScope, WorkspaceDiff};
use octoii_core::{agent::AgentPhase, catalog::ThreadStatus};

use crate::{
    App,
    bridge::{Attention, SharedThread, change_counts, changed_files, host_name, thread_title_text},
    composer,
    design::{
        controls::status_pill,
        disclosure::disclosure_branch,
        keyed_by,
        navigation::history_controls,
        tokens::{HEADER_HEIGHT, READING_MAX_WIDTH, SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_6},
        workbench::{ActionGlyph, HAIRLINE, StatusGlyph, diff_counts, telemetry},
    },
    panel, views,
};

pub(crate) fn conversation(b: &mut BuildCx<'_>, app: App, width: ReadSignal<f32>) -> El {
    let memory = b.context::<ViewportMemory>().expect("transcript cache");
    let wide = b.memo(move |r| r.get(width) >= 832.0);
    let selected = b.memo(move |r| r.with(app.layout.current, Option::is_some));
    let projection = b.memo(move |r| {
        SharedThread(
            r.get(app.layout.current)
                .and_then(|id| app.data.thread(r, &id)),
        )
    });
    b.watch(
        move |r| r.get(app.layout.current),
        move |w, _, _| {
            w.set_if_changed(app.layout.lineage_open, false);
        },
    );
    col()
        .test_id("conversation")
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .basis(0.0)
        .h(rel(1.0))
        .child(header(app, width, wide, projection, selected))
        .child(show(
            move |r| !r.get(selected),
            move |b| composer::new_thread(b, app),
        ))
        .child(show(
            move |r| r.get(selected),
            move |b| thread_body(b, app, projection, memory),
        ))
}

fn thread_body(
    b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
    memory: ViewportMemory,
) -> El {
    crate::approval::provide_fold(b);
    col()
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .child(keyed(
            move |r| r.get(app.layout.current).unwrap_or_default(),
            move |b, id| active_transcript(b, app, id, memory),
        ))
        .child(composer::dock(b, app, projection))
}

fn header_bar(app: App, width: ReadSignal<f32>) -> El {
    row()
        .test_id("thread-header")
        .window_drag_region(true)
        .min_w(0.0)
        .shrink(0.0)
        .style_with(move |r, style| {
            let chrome = r.get(app.layout.chrome_padding);
            let show_leading = r.get(app.layout.compact)
                || !r.get(app.layout.sidebar_open)
                || app.layout.workspace.can_go_back(r)
                || app.layout.workspace.can_go_forward(r);
            let col_left = ((r.get(width) - READING_MAX_WIDTH) / 2.0).max(SPACE_6);
            let left = if show_leading {
                chrome.left.max(SPACE_6)
            } else {
                col_left.max(chrome.left + SPACE_6)
            };
            let right = if r.get(app.layout.panel_open) {
                SPACE_3
            } else {
                SPACE_4 + chrome.right
            };
            style
                .min_h(HEADER_HEIGHT.max(chrome.bottom))
                .pl(left)
                .pr(right)
        })
        .align(AlignItems::Center)
        .child(show(
            move |r| r.get(app.layout.compact) || !r.get(app.layout.sidebar_open),
            move |_| {
                row().items_center().gap_1().pr(SPACE_2).child((
                    icon_button(icons::PANEL_LEFT)
                        .label("Show sidebar")
                        .test_id("show-sidebar")
                        .on_press(move |w| w.set(app.layout.sidebar_open, true)),
                    icon_button(icons::PLUS)
                        .label("New thread")
                        .on_press(|w| w.request_command("octoii.new")),
                ))
            },
        ))
        .child(show(
            move |r| app.layout.workspace.can_go_back(r) || app.layout.workspace.can_go_forward(r),
            move |_| {
                history_controls("navigation", app.layout.workspace, move |w, step| {
                    app.travel(w, step);
                })
                .pr(SPACE_2)
            },
        ))
}

fn header_title_text(
    app: App,
    projection: ReadSignal<SharedThread>,
) -> impl Fn(&mut ReadCx<'_>) -> String + 'static {
    move |r: &mut ReadCx<'_>| {
        let Some(id) = r.get(app.layout.current) else {
            return "New thread".to_owned();
        };
        r.with_row(app.data.summaries, &id, |row| row.map(|t| t.title.clone()))
            .or_else(|| {
                r.with(projection, |projection| {
                    Some(projection.0.as_ref()?.meta.as_ref()?.title.clone())
                })
            })
            .unwrap_or_else(|| "Thread".to_owned())
    }
}

fn header_title(app: App, projection: ReadSignal<SharedThread>) -> El {
    text(header_title_text(app, projection))
        .test_id("thread-title")
        .id("workbench-route-focus")
        .focusable()
        .tab_index(-1)
        .role(Role::Heading)
        .level(1)
        .min_w(0.0)
        .max_lines(1)
        .text_overflow(TextOverflow::Ellipsis)
        .text_size(13.5)
        .text_weight(500)
}

fn lineage_ancestors(r: &mut ReadCx<'_>, app: App, current_id: &str) -> Vec<(String, String)> {
    let mut visited = BTreeSet::new();
    visited.insert(current_id.to_owned());
    let mut chain = Vec::new();
    let mut cursor = r.with_row(app.data.summaries, &current_id.to_owned(), |row| {
        row.and_then(|summary| summary.parent_thread_id.clone())
    });
    while let Some(parent_id) = cursor {
        if !visited.insert(parent_id.clone()) {
            break;
        }
        let next = r.with_row(app.data.summaries, &parent_id, |row| {
            row.map(|summary| {
                (
                    thread_title_text(Some(summary)).to_owned(),
                    summary.parent_thread_id.clone(),
                )
            })
        });
        let Some((title, next_parent)) = next else {
            chain.push((parent_id, "Parent".to_owned()));
            break;
        };
        chain.push((parent_id, title));
        cursor = next_parent;
    }
    chain.reverse();
    chain
}

#[derive(Clone, PartialEq, Eq)]
struct LineageNode {
    id: String,
    title: String,
    status: ThreadStatus,
    depth: usize,
    current: bool,
}

fn collect_lineage_tree(r: &mut ReadCx<'_>, app: App, current_id: &str) -> Vec<LineageNode> {
    let ancestors = lineage_ancestors(r, app, current_id);
    let root_id = ancestors
        .first()
        .map_or_else(|| current_id.to_owned(), |(id, _)| id.clone());
    let mut entries = r.with(app.data.catalog, |catalog| {
        catalog
            .threads
            .values()
            .filter(|summary| !summary.archived)
            .cloned()
            .collect::<Vec<_>>()
    });
    entries.sort_by(|left, right| left.title.cmp(&right.title));
    let mut nodes = Vec::new();
    let mut seen = BTreeSet::new();
    fn visit(
        entries: &[octoii_core::catalog::ThreadSummary],
        id: &str,
        depth: usize,
        current_id: &str,
        seen: &mut BTreeSet<String>,
        out: &mut Vec<LineageNode>,
    ) {
        if !seen.insert(id.to_owned()) {
            return;
        }
        let Some(summary) = entries.iter().find(|item| item.id == id) else {
            return;
        };
        out.push(LineageNode {
            id: summary.id.clone(),
            title: thread_title_text(Some(summary)).to_owned(),
            status: summary.status,
            depth,
            current: summary.id == current_id,
        });
        for child in entries
            .iter()
            .filter(|item| item.parent_thread_id.as_deref() == Some(id))
        {
            visit(entries, &child.id, depth + 1, current_id, seen, out);
        }
    }
    visit(&entries, &root_id, 0, current_id, &mut seen, &mut nodes);
    nodes
}

fn header(
    app: App,
    width: ReadSignal<f32>,
    wide: ReadSignal<bool>,
    projection: ReadSignal<SharedThread>,
    selected: ReadSignal<bool>,
) -> El {
    header_bar(app, width)
        .child(
            row()
                .min_w(0.0)
                .grow(1.0)
                .basis(0.0)
                .gap(SPACE_2)
                .align(AlignItems::Center)
                .child(keyed_by(
                    "header-workspace",
                    move |r| {
                        let id = r.get(app.layout.current)?;
                        let workspace = app.data.workspace(r, &id)?;
                        let host = workspace
                            .checkout(app.local_device(r))
                            .is_none()
                            .then(|| host_name(r, app, &workspace));
                        Some((workspace.name, host))
                    },
                    move |_, workspace| {
                        workspace.as_ref().map_or_else(el, |(name, host)| {
                            let crumb = project_crumb(wide, name);
                            if let Some(host) = host {
                                crumb
                                    .child(icon(icons::MONITOR.into()).size(12.0).a11y_hidden())
                                    .child(
                                        text(host)
                                            .max_lines(1)
                                            .text_overflow(TextOverflow::Ellipsis)
                                            .max_w(90.0)
                                            .test_id("thread-remote-host")
                                            .tooltip(host.clone()),
                                    )
                            } else {
                                crumb
                            }
                        })
                    },
                ))
                .child(keyed_by(
                    "header-ancestors",
                    move |r| {
                        r.get(app.layout.current)
                            .map(|id| lineage_ancestors(r, app, &id))
                            .unwrap_or_default()
                    },
                    move |_, ancestors| {
                        if ancestors.is_empty() {
                            return el();
                        }
                        row()
                            .test_id("thread-lineage-breadcrumbs")
                            .min_w(0.0)
                            .gap(SPACE_2)
                            .align(AlignItems::Center)
                            .children(ancestors.iter().map(|(ancestor_id, ancestor_title)| {
                                let target = ancestor_id.clone();
                                row()
                                    .min_w(0.0)
                                    .gap(SPACE_2)
                                    .align(AlignItems::Center)
                                    .child(
                                        button(ancestor_title.clone())
                                            .sm()
                                            .ghost()
                                            .build()
                                            .test_id(format!("lineage-crumb-{ancestor_id}"))
                                            .px(0.0)
                                            .min_h(0.0)
                                            .h(22.0)
                                            .border(0.0)
                                            .bg(Color::TRANSPARENT)
                                            .hover(|style| {
                                                style
                                                    .bg(Color::TRANSPARENT)
                                                    .text_color(ColorToken::Text)
                                            })
                                            .text_color(ColorToken::TextMuted)
                                            .text_size(13.0)
                                            .max_w(160.0)
                                            .on_press(move |w| app.select(w, &target)),
                                    )
                                    .child(
                                        text("/")
                                            .text_size(13.0)
                                            .text_color(ColorToken::TextMuted)
                                            .a11y_hidden(),
                                    )
                            }))
                    },
                ))
                .child(keyed_by(
                    "header-title-or-lineage",
                    move |r| {
                        r.get(app.layout.current).is_some_and(|id| {
                            !lineage_ancestors(r, app, &id).is_empty()
                                || !lineage_children(r, app, &id).is_empty()
                        })
                    },
                    move |b, &has_lineage| {
                        let title = header_title(app, projection);
                        if !has_lineage {
                            return title;
                        }
                        popover(PopoverState::controlled(app.layout.lineage_open.into()))
                            .test_id("thread-lineage-popover")
                            .popup(PopupOptions::default().placement(Placement::BELOW.fit(true)))
                            .style_panel(|style| {
                                style
                                    .bg(ColorToken::SurfaceElevated)
                                    .border(1.0)
                                    .border_color(HAIRLINE)
                                    .rounded(8.0)
                                    .p(SPACE_2)
                                    .min_w(260.0)
                                    .max_w(360.0)
                            })
                            .trigger(
                                button("")
                                    .sm()
                                    .ghost()
                                    .on_press(move |w| {
                                        w.update(app.layout.lineage_open, |open| *open = !*open)
                                    })
                                    .build()
                                    .label("Thread lineage")
                                    .test_id("thread-lineage-trigger")
                                    .px(0.0)
                                    .min_h(0.0)
                                    .h(24.0)
                                    .border(0.0)
                                    .bg(Color::TRANSPARENT)
                                    .hover(|style| {
                                        style.bg(Color::TRANSPARENT).text_color(ColorToken::Text)
                                    })
                                    .child(title),
                            )
                            .content(move |_| lineage_popover_content(app))
                            .build(b)
                    },
                ))
                .child(show(
                    move |r| r.get(selected),
                    move |_| thread_attention(app),
                ))
                .child(show(
                    move |r| {
                        r.get(app.activity.resolved_approval).is_some_and(|id| {
                            r.with(app.layout.current, |current| {
                                current.as_deref() == Some(&id)
                            }) && app
                                .data
                                .pending_approvals(r)
                                .iter()
                                .any(|waiting| waiting != &id)
                                && r.with(projection, |p| {
                                    p.0.as_ref().is_some_and(|t| t.pending_approval.is_none())
                                })
                        })
                    },
                    move |_| {
                        button("Next waiting")
                            .sm()
                            .ghost()
                            .test_id("thread-next-approval")
                            .text_color(ColorToken::Warning)
                            .on_press(move |w| app.next_approval(w))
                    },
                )),
        )
        .child(show(
            move |r| r.get(selected),
            move |_| header_controls(app),
        ))
}

fn lineage_children(
    r: &mut ReadCx<'_>,
    app: App,
    parent_id: &str,
) -> Vec<(String, String, ThreadStatus)> {
    let mut children = r.with(app.data.catalog, |catalog| {
        catalog
            .threads
            .values()
            .filter(|summary| {
                !summary.archived && summary.parent_thread_id.as_deref() == Some(parent_id)
            })
            .map(|summary| {
                (
                    summary.id.clone(),
                    thread_title_text(Some(summary)).to_owned(),
                    summary.status,
                )
            })
            .collect::<Vec<_>>()
    });
    children.sort_by(|left, right| left.1.cmp(&right.1));
    children
}

fn lineage_status_glyph(status: ThreadStatus) -> (&'static str, ColorToken) {
    match status {
        ThreadStatus::Running => ("◐", ColorToken::TextMuted),
        ThreadStatus::WaitingApproval => ("!", ColorToken::Warning),
        ThreadStatus::Failed => ("×", ColorToken::Danger),
        ThreadStatus::Idle | ThreadStatus::Dormant => ("✓", ColorToken::TextMuted),
    }
}

fn lineage_popover_content(app: App) -> View {
    keyed_by(
        "lineage-tree",
        move |r| {
            r.get(app.layout.current)
                .map(|id| collect_lineage_tree(r, app, &id))
                .unwrap_or_default()
        },
        move |_, nodes| {
            col()
                .test_id("thread-lineage-list")
                .w(rel(1.0))
                .gap(2.0)
                .child(
                    row()
                        .px(SPACE_2)
                        .py(SPACE_1)
                        .align(AlignItems::Center)
                        .justify(JustifyContent::SpaceBetween)
                        .child(
                            telemetry("Lineage")
                                .text_size(11.0)
                                .text_color(ColorToken::TextMuted),
                        )
                        .child(
                            telemetry("⌘⇧L")
                                .text_size(10.5)
                                .text_color(ColorToken::TextMuted),
                        ),
                )
                .children(nodes.iter().map(|node| {
                    let target = node.id.clone();
                    let (glyph, glyph_tone) = lineage_status_glyph(node.status);
                    let indent = (node.depth as f32) * 12.0;
                    let current = node.current;
                    button("")
                        .sm()
                        .ghost()
                        .on_press(move |w| {
                            w.set(app.layout.lineage_open, false);
                            app.select(w, &target);
                        })
                        .build()
                        .label(node.title.clone())
                        .test_id(format!("lineage-node-{}", node.id))
                        .w(rel(1.0))
                        .min_h(26.0)
                        .h(26.0)
                        .pl(SPACE_2 + indent)
                        .pr(SPACE_2)
                        .rounded(6.0)
                        .bg(if current {
                            ColorToken::Text.alpha(0.08)
                        } else {
                            ColorValue::Color(Color::TRANSPARENT)
                        })
                        .hover(|style| style.bg(ColorToken::Text.alpha(0.05)))
                        .justify(JustifyContent::Start)
                        .gap(SPACE_2)
                        .child(telemetry(glyph).text_size(11.5).text_color(glyph_tone))
                        .child(
                            text(&node.title)
                                .min_w(0.0)
                                .grow(1.0)
                                .max_lines(1)
                                .text_overflow(TextOverflow::Ellipsis)
                                .text_size(12.5)
                                .text_weight(if current { 500 } else { 400 })
                                .text_color(if current {
                                    ColorToken::Text
                                } else {
                                    ColorToken::TextMuted
                                }),
                        )
                }))
        },
    )
}

fn header_controls(app: App) -> El {
    row()
        .role(Role::Group)
        .label("View controls")
        .shrink(0.0)
        .align(AlignItems::Center)
        .child(
            icon_button(icons::PANEL_RIGHT)
                .label("Toggle right panel")
                .build()
                .test_id("thread-panel-toggle")
                .expanded_state(move |r: &mut ReadCx<'_>| Some(r.get(app.layout.panel_open)))
                .on_press(move |w| {
                    let open = !w.get(app.layout.panel_open);
                    w.set(app.layout.panel_open, open);
                    if !open {
                        w.set(app.layout.panel_filled, false);
                    }
                }),
        )
}

fn project_crumb(wide: ReadSignal<bool>, name: &str) -> El {
    let name = name.to_owned();
    row()
        .test_id("thread-workspace")
        .role(Role::Group)
        .label(name.clone())
        .min_w(0.0)
        .gap(SPACE_2)
        .align(AlignItems::Center)
        .child(show(
            move |r| r.get(wide),
            move |_| {
                row()
                    .min_w(0.0)
                    .gap(SPACE_2)
                    .align(AlignItems::Center)
                    .text_size(13.0)
                    .text_color(ColorToken::TextMuted)
                    .child(
                        text(&name)
                            .max_w(160.0)
                            .min_w(0.0)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .child(text("/").a11y_hidden())
            },
        ))
}

fn thread_attention(app: App) -> El {
    let attention = move |r: &mut ReadCx<'_>| {
        r.get(app.layout.current)
            .map_or(Attention::Settled, |id| app.data.attention(r, &id))
    };
    row()
        .shrink(0.0)
        .test_id("thread-attention")
        .role(Role::Status)
        .live(Live::Polite)
        .label(move |r: &mut ReadCx<'_>| attention(r).label())
        .child(keyed_by(
            "thread-attention",
            attention,
            move |_, state| match state {
                Attention::Running => {
                    status_pill(ColorToken::Accent, StatusGlyph::Running.icon(), "Running")
                }
                Attention::NeedsYou => status_pill(
                    ColorToken::Warning,
                    StatusGlyph::NeedsYou.icon(),
                    "Needs You",
                )
                .test_id("thread-waiting"),
                Attention::Failed => {
                    status_pill(ColorToken::Danger, StatusGlyph::Failed.icon(), "Failed")
                }
                Attention::Settled => el(),
            },
        ))
}

pub(crate) const TRANSCRIPT: &str = "thread-transcript";

fn active_transcript(b: &mut BuildCx<'_>, app: App, id: &str, memory: ViewportMemory) -> El {
    let thread = b.row_signal(app.data.threads, id.to_owned());
    let projection = b.memo(move |r| SharedThread(r.try_with(thread, Arc::clone)));
    let bookmark = b.read(|r| memory.bookmark(r, id, projection));
    let restoring = b.signal(bookmark);
    let loaded = b.memo(move |r| r.with(projection, |thread| thread.0.is_some()));
    let missing_page = b.memo(move |r| {
        let saved = r.get(restoring)?;
        r.with(projection, |state| {
            let thread = state.0.as_ref()?;
            (thread.events.first_key_value()?.0 > &saved)
                .then_some(thread.history_before)
                .flatten()
        })
    });
    let loading_thread = id.to_owned();
    b.watch(
        move |r| (r.get(missing_page), r.get(loaded)),
        move |w, &(before, ready), _| {
            if let Some(before) = before {
                let runtime = app.runtime(w);
                let id = loading_thread.clone();
                app.run(
                    w,
                    "Restore transcript anchor",
                    async move { runtime.load_older_history(&id, before).await },
                    |_, ()| {},
                );
            } else if ready {
                w.set_if_changed(restoring, None);
            }
        },
    );

    octoii_ui_views::provide_prose(b, app, id);
    let transcript_thread = id.to_owned();
    col()
        .grow(1.0)
        .basis(0.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(show(
            move |r| r.get(loaded) && r.get(missing_page).is_none(),
            move |b| viewport::build(b, app, &transcript_thread, projection, memory),
        ))
        .child(transcript_width(
            col().min_h(0.0).child(cards::inline_peek(b, app, id)),
        ))
}

fn bottom_pill(app: App, streaming: Memo<bool>, jump: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    row()
        .w(rel(1.0))
        .shrink(0.0)
        .pb(SPACE_2)
        .justify(JustifyContent::Center)
        .pointer_events_none()
        .child(
            button("Jump to latest")
                .sm()
                .secondary()
                .leading(
                    icon(ActionGlyph::Jump.icon().into())
                        .size(13.0)
                        .a11y_hidden(),
                )
                .trailing(show(move |r| r.get(streaming), move |b| pulse_dot(b, app)))
                .text_size(11.5)
                .build()
                .test_id("thread-back-to-bottom")
                .pointer_events(true)
                .preserve_focus_on_press()
                .bg(ColorToken::SurfaceElevated)
                .border(1.0)
                .border_color(HAIRLINE)
                .rounded(Radius::Full)
                .on_press(jump),
        )
}

fn pulse_dot(b: &mut BuildCx<'_>, app: App) -> El {
    let pulse = b.signal(false);
    let mut animation = None;
    b.watch(
        move |r| r.get(app.appearance.reduce_motion),
        move |w, reduced, _| {
            if let Some(task) = animation.take() {
                w.cancel_task(task);
            }
            w.set(pulse, false);
            if !reduced {
                animation = Some(w.spawn("New response pulse", move |task| async move {
                    loop {
                        task.sleep(std::time::Duration::from_millis(520)).await;
                        if task
                            .write(|w| w.update(pulse, |phase| *phase = !*phase))
                            .is_none()
                        {
                            break;
                        }
                    }
                }));
            }
        },
    );
    el().size(5.0)
        .rounded(Radius::Full)
        .a11y_hidden()
        .motion_color()
        .bg(move |r: &mut ReadCx<'_>| {
            ColorToken::Accent.alpha(if r.get(pulse) { 0.44 } else { 0.9 })
        })
}

fn turn_changes(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let panel = PanelState::from_context(b);
    let changes = b.signal(None::<Arc<WorkspaceDiff>>);
    let scope = b.scope();
    let id = thread.to_owned();
    let settled = b.memo(move |r| {
        r.with(projection, |projection| {
            let thread = projection.0.as_ref()?;
            thread.meta.as_ref()?.workspace_id.as_ref()?;
            if !matches!(thread.phase, AgentPhase::Idle | AgentPhase::Dormant) {
                return None;
            }
            thread.events.keys().next_back().copied()
        })
    });
    b.watch(
        move |r| r.get(settled),
        move |w, next, _| {
            w.set_if_changed(changes, None);
            let Some(seq) = *next else { return };
            let id = id.clone();
            let runtime = app.runtime(w);
            w.spawn_in(scope, "Last turn changes", move |task| async move {
                let Ok(diff) = runtime.workspace_diff(&id, DiffScope::LastTurn).await else {
                    return;
                };
                if diff.files.is_empty() {
                    return;
                }
                task.write(move |w| {
                    if w.get(settled) == Some(seq) {
                        w.set(changes, Some(Arc::new(diff)));
                    }
                });
            });
        },
    );
    let thread = thread.to_owned();
    col().min_w(0.0).child(keyed_by(
        "last-turn-changes",
        move |r| r.get(changes),
        move |b, diff| {
            let Some(diff) = diff else {
                return el();
            };
            let (files, added, removed) = change_counts(diff);
            let title = changed_files(files);
            let expanded = b.signal(false);
            let disclosure = DisclosureState::new(b, expanded);
            let trigger = disclosure.button(
                button(title.clone())
                    .sm()
                    .ghost()
                    .leading(icon(icons::FILE_DIFF.into()).size(13.0).a11y_hidden())
                    .trailing((
                        diff_counts(added, removed),
                        cards::disclosure_chevron(disclosure),
                    ))
                    .text_size(12.5)
                    .text_color(ColorToken::TextMuted)
                    .build()
                    .test_id("turn-change-summary")
                    .pl(0.0)
                    .pr(SPACE_2)
                    .label(format!(
                        "Review {title} from the last turn, +{added} −{removed}"
                    ))
                    .align_self(AlignItems::Start),
            );
            let diff = diff.clone();
            let inline_thread = thread.clone();
            col()
                .min_w(0.0)
                .child(trigger)
                .child(disclosure.panel(move |b| {
                    let panel_thread = inline_thread.clone();
                    let open = cards::panel_action(
                        "Review in panel",
                        "turn-change-open-panel",
                        move |w| {
                            panel.set_change_scope(w, &panel_thread, DiffScope::LastTurn);
                            panel::open_tab(w, app, panel, &panel_thread, panel::TabKey::Changes);
                        },
                    )
                    .align_self(AlignItems::Start);
                    let preview = views::inline_changes(b, app, &inline_thread, diff.clone());
                    disclosure_branch(col().min_w(0.0).child(open).child(preview))
                        .w(Length::Auto)
                        .test_id("turn-change-content")
                }))
        },
    ))
}

fn transcript_width(body: El) -> El {
    body.w(rel(1.0))
        .max_w(READING_MAX_WIDTH + 2.0 * SPACE_6)
        .align_self(AlignItems::Center)
        .px(SPACE_6)
}
