//! Thread conversation page: `PaneScaffold`, `ScrollFadeHeader`, `ReadingColumn`, virtualized transcript, and dock.

use crate::cards;
mod inbox;
mod message;
mod viewport;
mod work;

pub(crate) use viewport::ViewportMemory;

use std::{collections::BTreeSet, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopoverState, PopupOptions, button, popover};
use octoii_core::catalog::ThreadStatus;

use crate::{
    App,
    bridge::{Attention, SharedThread, host_name, thread_title_text},
    composer,
    design::{
        keyed_by,
        menus::style_overlay_panel,
        navigation::history_controls,
        primitives::{GhostTrigger, IconAction, Pill, PillRow},
        scaffolds::{PaneScaffold, ReadingColumn},
        stream::mono_meta,
        workbench::ActionGlyph,
    },
};

pub(crate) fn conversation(b: &mut BuildCx<'_>, app: App, _width: ReadSignal<f32>) -> El {
    let memory = b.context::<ViewportMemory>().expect("transcript cache");
    let selected = b.memo(move |r| r.with(app.layout.current, Option::is_some));
    let projection = b.memo(move |r| {
        SharedThread(
            r.get(app.layout.current)
                .and_then(|id| app.data.thread(r, &id)),
        )
    });
    let header_scroll_y = b.signal(0.0_f32);
    b.watch(
        move |r| r.get(app.layout.current),
        move |w, _, _| {
            w.set_if_changed(app.layout.lineage_open, false);
            w.set_if_changed(header_scroll_y, 0.0);
        },
    );

    let header_leading = header_leading_slot(b, app, projection, selected);
    let header_trailing = show(move |r| r.get(selected), move |_| header_controls(app));

    let body = ReadingColumn::new(move |_b| {
        col()
            .grow(1.0)
            .basis(0.0)
            .min_w(0.0)
            .min_h(0.0)
            .w(rel(1.0))
            .h(rel(1.0))
            .child(show(
                move |r| !r.get(selected),
                move |b| composer::new_thread(b, app),
            ))
            .child(show(
                move |r| r.get(selected),
                move |b| thread_body(b, app, projection, memory, header_scroll_y),
            ))
    })
    .full_bleed(true)
    .build(b);

    let compact = b.sample(app.layout.compact);
    let mut scaffold = PaneScaffold::new(header_scroll_y.read_only(), body).test_id("conversation");
    if !compact {
        scaffold = scaffold
            .header_leading(header_leading)
            .header_trailing(header_trailing);
    }
    scaffold.build()
}

fn thread_body(
    b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
    memory: ViewportMemory,
    header_scroll_y: Signal<f32>,
) -> El {
    crate::approval::provide_fold(b);
    col()
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .w(rel(1.0))
        .child(keyed(
            move |r| r.get(app.layout.current).unwrap_or_default(),
            move |b, id| active_transcript(b, app, id, memory, header_scroll_y),
        ))
        .child(composer::dock(b, app, projection))
}

fn header_leading_slot(
    _b: &mut BuildCx<'_>,
    app: App,
    projection: ReadSignal<SharedThread>,
    selected: ReadSignal<bool>,
) -> El {
    row()
        .test_id("thread-header")
        .min_w(0.0)
        .grow(1.0)
        .basis(0.0)
        .gap_2()
        .align(AlignItems::Center)
        .style_with(move |r, style| {
            let chrome = r.get(app.layout.chrome_padding);
            let docked_sidebar = !r.get(app.layout.compact)
                && r.get(app.layout.sidebar_open)
                && !r.get(app.layout.main_zoomed);
            if docked_sidebar || r.get(app.layout.compact) {
                style
            } else {
                style.pl(chrome.left)
            }
        })
        .child(show(
            move |r| !r.get(app.layout.compact) && !r.get(app.layout.sidebar_open),
            move |_| {
                row().items_center().gap_1().pr(sp(1.0)).child((
                    IconAction::ghost(icons::SIDEBAR_SIMPLE, "Show sidebar")
                        .size(26.0)
                        .test_id("show-sidebar")
                        .on_press(move |w| w.set(app.layout.sidebar_open, true)),
                    IconAction::ghost(icons::PLUS, "New thread")
                        .size(26.0)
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
            },
        ))
        .child(keyed_by(
            "header-session-pill",
            move |r| {
                let current = r.get(app.layout.current);
                let has_lineage = current.as_deref().is_some_and(|id| {
                    !lineage_ancestors(r, app, id).is_empty()
                        || !lineage_children(r, app, id).is_empty()
                });
                let ws_name = current
                    .as_deref()
                    .and_then(|id| app.data.workspace(r, id))
                    .map(|ws| {
                        let host = ws
                            .checkout(app.local_device(r))
                            .is_none()
                            .then(|| host_name(r, app, &ws));
                        (ws.name, host)
                    });
                (current.is_some(), has_lineage, ws_name)
            },
            move |b, &(is_selected, has_lineage, ref ws_info)| {
                let title_node = header_title(app, projection);
                let ws_suffix = ws_info.as_ref().map(|(name, host)| {
                    let mut suffix = row()
                        .test_id("thread-workspace")
                        .role(Role::Group)
                        .label(name.clone())
                        .align(AlignItems::Center)
                        .gap_1()
                        .shrink(0.0)
                        .child(mono_meta("·").a11y_hidden())
                        .child(
                            text(name)
                                .text_xs()
                                .text_color(ColorToken::TextMuted)
                                .max_lines(1)
                                .text_overflow(TextOverflow::Ellipsis)
                                .max_w(120.0),
                        );
                    if let Some(host) = host {
                        suffix = suffix
                            .child(icon(icons::MONITOR.into()).size(11.0).a11y_hidden())
                            .child(
                                text(host)
                                    .text_xs()
                                    .text_color(ColorToken::TextMuted)
                                    .max_lines(1)
                                    .text_overflow(TextOverflow::Ellipsis)
                                    .max_w(80.0)
                                    .test_id("thread-remote-host")
                                    .tooltip(host.clone()),
                            );
                    }
                    suffix
                });

                let pill_body = row()
                    .h(26.0)
                    .px(10.0)
                    .gap(6.0)
                    .align(AlignItems::Center)
                    .rounded(Radius::Full)
                    .border(0.0)
                    .bg(if is_selected {
                        ColorToken::SurfaceElevated.into()
                    } else {
                        ColorValue::Color(Color::TRANSPARENT)
                    })
                    .select_none()
                    .motion_color()
                    .child(title_node)
                    .children(ws_suffix);

                if !has_lineage {
                    return pill_body;
                }
                popover(PopoverState::controlled(app.layout.lineage_open.into()))
                    .test_id("thread-lineage-popover")
                    .popup(PopupOptions::default().placement(Placement::BELOW.fit(true)))
                    .style_panel(|style| style_overlay_panel(style).p_2().min_w(260.0).max_w(360.0))
                    .trigger(
                        pill_body
                            .role(Role::Button)
                            .focusable()
                            .label("Thread lineage")
                            .test_id("thread-lineage-trigger")
                            .cursor(CursorStyle::PointingHand)
                            .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover))
                            .on_press(move |w| {
                                w.update(app.layout.lineage_open, |open| *open = !*open)
                            }),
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
                GhostTrigger::new("Next waiting")
                    .test_id("thread-next-approval")
                    .on_press(move |w| app.next_approval(w))
                    .build()
                    .text_color(ColorToken::Warning)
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
        .text_size(13.0)
        .text_weight(500)
}

fn lineage_ancestors(r: &mut ReadCx<'_>, app: App, current_id: &str) -> Vec<(String, String)> {
    let mut visited = BTreeSet::new();
    visited.insert(current_id.to_owned());
    let mut chain = Vec::new();
    let mut cursor = r.with_row(app.data.summaries, &current_id.to_owned(), |row| {
        row.and_then(|summary| summary.lineage.parent_thread().map(str::to_owned))
    });
    while let Some(parent_id) = cursor {
        if !visited.insert(parent_id.clone()) {
            break;
        }
        let next = r.with_row(app.data.summaries, &parent_id, |row| {
            row.map(|summary| {
                (
                    thread_title_text(Some(summary)).to_owned(),
                    summary.lineage.parent_thread().map(str::to_owned),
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
            .filter(|item| item.lineage.parent_thread() == Some(id))
        {
            visit(entries, &child.id, depth + 1, current_id, seen, out);
        }
    }
    visit(&entries, &root_id, 0, current_id, &mut seen, &mut nodes);
    nodes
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
                !summary.archived && summary.lineage.parent_thread() == Some(parent_id)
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
                        .px_2()
                        .py_1()
                        .align(AlignItems::Center)
                        .justify(JustifyContent::SpaceBetween)
                        .child(mono_meta("Lineage"))
                        .child(mono_meta("⌘⇧L")),
                )
                .children(nodes.iter().map(|node| {
                    let target = node.id.clone();
                    let (glyph, glyph_tone) = lineage_status_glyph(node.status);
                    let indent = (node.depth as f32) * 12.0;
                    let current = node.current;
                    PillRow::new(
                        row()
                            .pl(indent)
                            .gap_2()
                            .align(AlignItems::Center)
                            .child(mono_meta(glyph).text_color(glyph_tone))
                            .child(
                                text(&node.title)
                                    .min_w(0.0)
                                    .grow(1.0)
                                    .max_lines(1)
                                    .text_overflow(TextOverflow::Ellipsis)
                                    .text_xs()
                                    .text_weight(if current { 500 } else { 400 })
                                    .text_color(if current {
                                        ColorToken::Text
                                    } else {
                                        ColorToken::TextMuted
                                    }),
                            ),
                    )
                    .inset_plumb(false)
                    .selected(current)
                    .test_id(format!("lineage-node-{}", node.id))
                    .on_press(move |w| {
                        w.set(app.layout.lineage_open, false);
                        app.select(w, &target);
                    })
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
        .gap_1()
        .child(
            IconAction::ghost(icons::SQUARE_SPLIT_HORIZONTAL, "Toggle right pane")
                .size(26.0)
                .test_id("thread-panel-toggle")
                .on_press(move |w| {
                    let open = !w.get(app.layout.panel_open);
                    w.set(app.layout.panel_open, open);
                    if !open {
                        w.set(app.layout.panel_filled, false);
                    }
                })
                .build()
                .expanded_state(move |r: &mut ReadCx<'_>| Some(r.get(app.layout.panel_open))),
        )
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
                Attention::Running => Pill::chrome("Running")
                    .leading_icon(icons::CIRCLE_DASHED)
                    .build()
                    .bg(ColorToken::Accent.alpha(0.14))
                    .text_color(ColorToken::Accent),
                Attention::NeedsYou => Pill::chrome("Needs You")
                    .leading_icon(icons::BELL_RINGING)
                    .test_id("thread-waiting")
                    .build()
                    .bg(ColorToken::Warning.alpha(0.14))
                    .text_color(ColorToken::Warning),
                Attention::Failed => Pill::chrome("Failed")
                    .leading_icon(icons::X_CIRCLE)
                    .build()
                    .bg(ColorToken::Danger.alpha(0.14))
                    .text_color(ColorToken::Danger),
                Attention::Settled => el(),
            },
        ))
}

pub(crate) const TRANSCRIPT: &str = "thread-transcript";

fn active_transcript(
    b: &mut BuildCx<'_>,
    app: App,
    id: &str,
    memory: ViewportMemory,
    header_scroll_y: Signal<f32>,
) -> El {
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
            move |b| {
                viewport::build(
                    b,
                    app,
                    &transcript_thread,
                    projection,
                    memory,
                    header_scroll_y,
                )
            },
        ))
        .child(
            col()
                .w(rel(1.0))
                .min_h(0.0)
                .child(cards::inline_peek(b, app, id)),
        )
}

fn bottom_pill(app: App, streaming: Memo<bool>, jump: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    row()
        .w(rel(1.0))
        .shrink(0.0)
        .pb(sp(2.0))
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
                .text_xs()
                .build()
                .test_id("thread-back-to-bottom")
                .pointer_events(true)
                .preserve_focus_on_press()
                .cursor(CursorStyle::PointingHand)
                .bg(ColorToken::SurfaceElevated)
                .border(0.0)
                .rounded(Radius::Full)
                .motion_snappy()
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
