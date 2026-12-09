//! Recursive unrestricted split-pane rendering and session content panes.

use std::{fmt, sync::Arc};

use octara::prelude::*;
use octara_ui::icon_button;
use octoii_core::{ProcInstance, SessionId};
use octoii_host::app::{AppHost, overview::OverviewState, session::SessionSnapshot};
use octoii_protocol::rpc::SessionHealthView;

use crate::{
    bridge::watch_signal,
    shell::ShellState,
    symbols,
    workspace::{PaneContent, PaneId, SplitAxis, SplitNode, WorkspaceLayout},
};

pub(crate) fn structure_key(node: &SplitNode) -> String {
    match node {
        SplitNode::Leaf { id, .. } => format!("L{}", id.0),
        SplitNode::Split {
            id,
            axis,
            first,
            second,
            ..
        } => {
            let tag = match axis {
                SplitAxis::Horizontal => 'H',
                SplitAxis::Vertical => 'V',
            };
            format!(
                "S{}{tag}({},{})",
                id.0,
                structure_key(first),
                structure_key(second)
            )
        }
    }
}

pub(crate) fn render_split_node(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
    node: &SplitNode,
) -> El {
    match node {
        SplitNode::Leaf { id, .. } => {
            render_leaf_pane(build, host, overview_state, shell, *id, false)
        }
        SplitNode::Split {
            axis,
            ratio,
            first,
            second,
            ..
        } => {
            let first_el = render_split_node(build, host.clone(), overview_state, shell, first)
                .grow(*ratio)
                .basis(0.0);
            let second_el = render_split_node(build, host, overview_state, shell, second)
                .grow((1.0 - *ratio).max(0.1))
                .basis(0.0);
            match axis {
                SplitAxis::Horizontal => hstack()
                    .fill()
                    .min_width(0.0)
                    .min_height(0.0)
                    .child(first_el)
                    .child(
                        hstack()
                            .width(1.0)
                            .fill_height()
                            .background(ColorToken::Separator)
                            .cursor(CursorStyle::ResizeColumn)
                            .decorative(),
                    )
                    .child(second_el),
                SplitAxis::Vertical => vstack()
                    .fill()
                    .min_width(0.0)
                    .min_height(0.0)
                    .child(first_el)
                    .child(
                        hstack()
                            .height(1.0)
                            .fill_width()
                            .background(ColorToken::Separator)
                            .cursor(CursorStyle::ResizeRow)
                            .decorative(),
                    )
                    .child(second_el),
            }
        }
    }
}

#[ui]
pub(crate) fn render_leaf_pane(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    overview_state: ReadSignal<OverviewState>,
    shell: ShellState,
    pane_id: PaneId,
    zoomed: bool,
) -> El {
    let content = build.memo(move |read| {
        read.with(shell.layout, |l| {
            l.active().root.content(pane_id).unwrap_or_default()
        })
    });
    let is_focused =
        build.memo(move |read| read.with(shell.layout, |l| l.active().focused == pane_id));
    let multi_pane =
        build.memo(move |read| read.with(shell.layout, |l| l.active().pane_count() > 1));

    let pane_header = hstack()
        .test_id(format!("pane-header/{pane_id}"))
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(6.0)),
            Some(Length::Px(12.0)),
            Some(Length::Px(6.0)),
            Some(Length::Px(12.0)),
        ]))
        .spacing(8.0)
        .align(Align::Center)
        .style_with(move |read, style| {
            if read.get(is_focused) && read.get(multi_pane) {
                style.background(ColorToken::Recessed)
            } else {
                style.background(Color::TRANSPARENT)
            }
        })
        .child(
            hstack()
                .width(6.0)
                .height(6.0)
                .corner_radius(3.0)
                .style_with(move |read, style| {
                    if read.get(is_focused) {
                        style.background(ColorToken::Accent)
                    } else {
                        style.background(ColorToken::LabelQuaternary)
                    }
                })
                .visible_when(multi_pane)
                .decorative(),
        )
        .child(
            text(move |read: &mut ReadCx<'_>| {
                let kind = read.get(content);
                match kind.session() {
                    Some(id) => read.with(overview_state, |s| {
                        s.sessions
                            .get(&id)
                            .map_or_else(|| "Session".into(), |row| row.title.clone())
                    }),
                    None => "Select a session".into(),
                }
            })
            .test_id(format!("pane-title/{pane_id}"))
            .font(Font::Caption)
            .font_weight(600)
            .foreground(ColorToken::Label)
            .line_limit(1)
            .text_overflow(TextOverflow::Ellipsis)
            .grow(1.0)
            .min_width(0.0),
        )
        .child(pane_mode_chip(
            "Thread",
            symbols::agent(),
            content,
            |c| matches!(c, PaneContent::Thread { .. }),
            move |write| {
                if let Some(session) = write.get(content).session() {
                    write.update(shell.layout, |l| {
                        l.set_pane_content(
                            pane_id,
                            PaneContent::Thread {
                                session,
                                focus_proc: None,
                            },
                        );
                    });
                }
            },
        ))
        .child(pane_mode_chip(
            "Changes",
            symbols::diff(),
            content,
            |c| matches!(c, PaneContent::Diff { .. }),
            move |write| {
                if let Some(session) = write.get(content).session() {
                    write.update(shell.layout, |l| {
                        l.set_pane_content(
                            pane_id,
                            PaneContent::Diff {
                                session,
                                target: None,
                            },
                        );
                    });
                }
            },
        ))
        .child(pane_mode_chip(
            "Procs",
            symbols::proc_tree(),
            content,
            |c| matches!(c, PaneContent::ProcTree { .. }),
            move |write| {
                if let Some(session) = write.get(content).session() {
                    write.update(shell.layout, |l| {
                        l.set_pane_content(pane_id, PaneContent::ProcTree { session });
                    });
                }
            },
        ))
        .child(
            hstack()
                .padding(Edges::from([
                    Some(Length::Px(2.0)),
                    Some(Length::Px(6.0)),
                    Some(Length::Px(2.0)),
                    Some(Length::Px(6.0)),
                ]))
                .corner_radius(5.0)
                .background(ColorToken::AccentSubtle)
                .visible_when(zoomed)
                .cursor(CursorStyle::PointingHand)
                .on_tap(move |w| w.update(shell.layout, WorkspaceLayout::toggle_zoom))
                .child(
                    text("Zoomed")
                        .font(Font::Caption)
                        .font_size(11.0)
                        .font_weight(500)
                        .foreground(ColorToken::Accent),
                ),
        )
        .child(
            icon_button(symbols::close())
                .label("Close pane")
                .tooltip("Close pane (⌘W)")
                .test_id(format!("pane-close/{pane_id}"))
                .on_tap(move |w| w.update(shell.layout, |l| l.close_pane(pane_id)))
                .build()
                .visible_when(multi_pane),
        );

    let body = keyed(
        move |read| PaneBodyKey(read.get(content)),
        move |build, key| match key.0 {
            PaneContent::Empty => empty_pane(),
            PaneContent::Thread {
                session,
                focus_proc,
            } => {
                let handle = host.session(session);
                let session_state = watch_signal(build, handle.subscribe());
                build.on_cleanup(move |_| drop(handle));
                session_pane_body(build, host.clone(), session, session_state, focus_proc)
            }
            PaneContent::Diff { session, .. } => pane_placeholder(
                "Review Changes",
                &format!("On-demand PatchView for session {session} (Stage H4-3)"),
            ),
            PaneContent::ProcTree { session } => {
                let handle = host.session(session);
                let session_state = watch_signal(build, handle.subscribe());
                build.on_cleanup(move |_| drop(handle));
                proc_tree_preview(session_state)
            }
            PaneContent::Terminal { target, .. } => vstack()
                .fill()
                .align(Align::Center)
                .distribute(Distribute::Center)
                .spacing(6.0)
                .padding(Edges::all(24.0))
                .child(
                    icon(symbols::terminal())
                        .size(20.0)
                        .foreground(ColorToken::LabelSecondary)
                        .decorative(),
                )
                .child(
                    text("Terminal")
                        .font(Font::Subheadline)
                        .font_weight(600)
                        .foreground(ColorToken::Label),
                )
                .child(
                    text(format!(
                        "octara-tui viewport for {} (Stage H4-3)",
                        target.proc_id
                    ))
                    .font(Font::Caption)
                    .foreground(ColorToken::LabelSecondary),
                ),
        },
    );

    vstack()
        .test_id(format!("pane/{pane_id}"))
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .background(ColorToken::Canvas)
        .on_tap(move |w| w.update(shell.layout, |l| l.focus_pane(pane_id)))
        .child(pane_header)
        .child(body)
}

#[derive(Clone, Copy, PartialEq)]
struct PaneBodyKey(PaneContent);

impl fmt::Display for PaneBodyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            PaneContent::Empty => f.write_str("empty"),
            PaneContent::Thread {
                session,
                focus_proc,
            } => write!(f, "thread/{session}/{focus_proc:?}"),
            PaneContent::Diff { session, target } => write!(f, "diff/{session}/{target:?}"),
            PaneContent::ProcTree { session } => write!(f, "procs/{session}"),
            PaneContent::Terminal { session, target } => {
                write!(f, "term/{session}/{}", target.proc_id)
            }
        }
    }
}

fn pane_mode_chip(
    label: &'static str,
    glyph: Icon,
    content: ReadSignal<PaneContent>,
    matches: fn(PaneContent) -> bool,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let visible = move |r: &mut ReadCx<'_>| r.get(content).session().is_some();
    let active = move |r: &mut ReadCx<'_>| matches(r.get(content));
    hstack()
        .semantic_role(SemanticRole::Button)
        .label(label)
        .selected(active)
        .visible_when(visible)
        .padding(Edges::from([
            Some(Length::Px(2.0)),
            Some(Length::Px(7.0)),
            Some(Length::Px(2.0)),
            Some(Length::Px(7.0)),
        ]))
        .spacing(4.0)
        .align(Align::Center)
        .corner_radius(6.0)
        .cursor(CursorStyle::PointingHand)
        .style_with(move |r, style| {
            if active(r) {
                style
                    .background(ColorToken::FillSelected)
                    .foreground(ColorToken::Accent)
            } else {
                style
                    .background(Color::TRANSPARENT)
                    .foreground(ColorToken::LabelSecondary)
            }
        })
        .on_tap(on_tap)
        .child(icon(glyph).size(11.0).decorative())
        .child(
            text(label)
                .font(Font::Caption)
                .font_size(11.0)
                .font_weight(500),
        )
}

fn empty_pane() -> El {
    vstack()
        .fill()
        .align(Align::Center)
        .distribute(Distribute::Center)
        .spacing(6.0)
        .padding(Edges::all(24.0))
        .child(
            icon(symbols::agent())
                .size(22.0)
                .foreground(ColorToken::LabelTertiary)
                .decorative(),
        )
        .child(
            text("Select a session or press ⌘K")
                .font(Font::Subheadline)
                .foreground(ColorToken::LabelSecondary),
        )
        .child(
            text("Split panes anytime with ⌘D / ⌘⇧D · Zoom with ⌘⇧⏎")
                .font(Font::Caption)
                .foreground(ColorToken::LabelTertiary),
        )
}

fn pane_placeholder(title: &str, detail: &str) -> El {
    vstack()
        .fill()
        .align(Align::Center)
        .distribute(Distribute::Center)
        .spacing(6.0)
        .padding(Edges::all(24.0))
        .child(
            text(title.to_owned())
                .font(Font::Subheadline)
                .font_weight(600)
                .foreground(ColorToken::Label),
        )
        .child(
            text(detail.to_owned())
                .font(Font::Caption)
                .foreground(ColorToken::LabelSecondary),
        )
}

fn proc_tree_preview(session_state: ReadSignal<SessionSnapshot>) -> El {
    vstack()
        .fill()
        .padding(Edges::all(20.0))
        .spacing(8.0)
        .child(
            text("Process Tree")
                .font(Font::Subheadline)
                .font_weight(600)
                .foreground(ColorToken::Label),
        )
        .child(
            text(move |read: &mut ReadCx<'_>| {
                let snap = read.get(session_state);
                let tree = snap.proc_tree();
                format!(
                    "{} total processes · {} roots",
                    tree.nodes.len(),
                    tree.roots.len()
                )
            })
            .font(Font::Caption)
            .foreground(ColorToken::LabelSecondary),
        )
}

/// Shared Session + Timeline pane body (wired to real `SessionHandle` + `ProcTimelineHandle`;
/// full Timeline Typography + Action Dock + Composer will be sculpted in Stage H4-2).
#[ui]
pub(crate) fn session_pane_body(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    _id: SessionId,
    session_state: ReadSignal<SessionSnapshot>,
    preferred_proc: Option<ProcInstance>,
) -> El {
    let target = build.memo(move |read| {
        if let Some(proc) = preferred_proc {
            return TimelineTarget(Some(proc));
        }
        TimelineTarget(
            read.get(session_state)
                .procs
                .iter()
                .filter(|row| row.driver.has_entries())
                .min_by_key(|row| (row.spawned_by.is_some(), row.id))
                .map(|row| row.instance()),
        )
    });

    scroll_view(Axis::Vertical)
        .grow(1.0)
        .basis(0.0)
        .min_width(0.0)
        .min_height(0.0)
        .child(
            vstack()
                .fill_width()
                .align(Align::Center)
                .padding(Edges::from([
                    Some(Length::Px(16.0)),
                    Some(Length::Px(20.0)),
                    Some(Length::Px(24.0)),
                    Some(Length::Px(20.0)),
                ]))
                .child(
                    vstack()
                        .fill_width()
                        .max_width(800.0)
                        .spacing(12.0)
                        .child(
                            text(move |read: &mut ReadCx<'_>| {
                                read.get(session_state)
                                    .session
                                    .map_or_else(|| "Waiting for session".into(), |s| s.title)
                            })
                            .test_id("session-title")
                            .semantic_role(SemanticRole::Heading)
                            .font(Font::Title3)
                            .font_weight(600)
                            .foreground(ColorToken::Label),
                        )
                        .child(
                            hstack()
                                .spacing(12.0)
                                .child(
                                    text(move |read: &mut ReadCx<'_>| {
                                        format!(
                                            "Processes: {}",
                                            read.get(session_state).procs.len()
                                        )
                                    })
                                    .font(Font::Caption)
                                    .foreground(ColorToken::LabelSecondary),
                                )
                                .child(
                                    text(move |read: &mut ReadCx<'_>| {
                                        match read.with(session_state, |s| s.health) {
                                            Some(SessionHealthView::Healthy { .. }) => {
                                                "Session healthy"
                                            }
                                            Some(SessionHealthView::Degraded { .. }) => {
                                                "Session degraded"
                                            }
                                            Some(SessionHealthView::FenceLost { .. }) => {
                                                "Writer lease lost"
                                            }
                                            None => "Connecting…",
                                        }
                                    })
                                    .font(Font::Caption)
                                    .foreground(ColorToken::LabelTertiary),
                                ),
                        )
                        .child(keyed(
                            move |read| read.get(target),
                            move |build, target| match target.0 {
                                Some(instance) => timeline_summary(build, &host, instance),
                                None => text("No transcript entries yet")
                                    .font(Font::Subheadline)
                                    .foreground(ColorToken::LabelSecondary),
                            },
                        )),
                ),
        )
}

#[derive(Clone, Copy, PartialEq)]
struct TimelineTarget(Option<ProcInstance>);

impl fmt::Display for TimelineTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(target) => write!(f, "{}/{}", target.proc_id, target.instance_gen),
            None => f.write_str("no-transcript"),
        }
    }
}

#[ui]
fn timeline_summary(build: &mut BuildCx<'_>, host: &AppHost, target: ProcInstance) -> El {
    let handle = host.timeline(target);
    let timeline_state = watch_signal(build, handle.subscribe());
    build.on_cleanup(move |_| drop(handle));

    vstack()
        .spacing(8.0)
        .padding(Edges::all(14.0))
        .corner_radius(14.0)
        .background(ColorToken::Recessed)
        .child(
            text(move |read: &mut ReadCx<'_>| {
                let view = read.get(timeline_state);
                format!("Turns: {}", view.turns.len())
            })
            .test_id("timeline-status")
            .font(Font::Subheadline)
            .font_weight(500)
            .foreground(ColorToken::Label),
        )
        .child(
            text(move |read: &mut ReadCx<'_>| {
                let view = read.get(timeline_state);
                view.turns
                    .last()
                    .and_then(|turn| {
                        if !turn.assistant_markdown.is_empty() {
                            Some(turn.assistant_markdown.clone())
                        } else {
                            turn.user.as_ref().map(|u| u.markdown.clone())
                        }
                    })
                    .unwrap_or_else(|| "Ready for input".into())
            })
            .font(Font::Body)
            .foreground(ColorToken::LabelSecondary)
            .line_limit(4),
        )
}
