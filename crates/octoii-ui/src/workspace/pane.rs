//! Rex-style floating rounded pane cards with split gutters and quiet micro headers.

use std::{fmt, sync::Arc};

use octara::prelude::*;
use octoii_host::app::{AppHost, overview::OverviewState, session::SessionSnapshot};

use crate::{
    bridge::watch_signal,
    design::{metrics::SurfaceMetrics, primitives::pane_micro_button, symbols, theme::tokens},
    features::thread::{ThreadViewOptions, session_pane_body},
    shell::ShellState,
};

use super::{PaneContent, PaneId, SplitAxis, SplitNode};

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
                            .width(8.0)
                            .fill_height()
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
                            .height(8.0)
                            .fill_width()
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
    let metrics = SurfaceMetrics::from_build(build);

    let pane_header = hstack()
        .test_id(format!("pane-header/{pane_id}"))
        .fill_width()
        .height(metrics.pane_header_height)
        .shrink(0.0)
        .padding(Edges::horizontal(14.0))
        .spacing(8.0)
        .align(Align::Center)
        .child(
            icon(symbols::agent())
                .size(metrics.pane_icon_size)
                .style_with(move |read, style| {
                    if read.get(is_focused) {
                        style.foreground(ColorToken::LabelSecondary)
                    } else {
                        style.foreground(ColorToken::LabelTertiary)
                    }
                })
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
                    None => "Workspace".into(),
                }
            })
            .test_id("session-title")
            .font(Font::Caption)
            .font_size(metrics.pane_title_size)
            .font_weight(500)
            .style_with(move |read, style| {
                if read.get(is_focused) {
                    style.foreground(ColorToken::Label)
                } else {
                    style.foreground(ColorToken::LabelSecondary)
                }
            })
            .line_limit(1)
            .text_overflow(TextOverflow::Ellipsis)
            .grow(1.0)
            .min_width(0.0),
        )
        .child(
            hstack()
                .spacing(metrics.pane_micro_gap)
                .align(Align::Center)
                .visible_when(move |r: &mut ReadCx<'_>| r.get(is_focused) || !r.get(multi_pane))
                .child(pane_micro_button(
                    symbols::split_horizontal(),
                    "Split right",
                    format!("pane-split-h/{pane_id}"),
                    metrics,
                    move |w| {
                        w.update(shell.layout, |l| {
                            l.focus_pane(pane_id);
                            l.split_focused(SplitAxis::Horizontal, None);
                        });
                    },
                ))
                .child(pane_micro_button(
                    symbols::split_vertical(),
                    "Split down",
                    format!("pane-split-v/{pane_id}"),
                    metrics,
                    move |w| {
                        w.update(shell.layout, |l| {
                            l.focus_pane(pane_id);
                            l.split_focused(SplitAxis::Vertical, None);
                        });
                    },
                ))
                .child(
                    pane_micro_button(
                        if zoomed {
                            symbols::unzoom_pane()
                        } else {
                            symbols::zoom_pane()
                        },
                        if zoomed { "Exit zoom" } else { "Zoom pane" },
                        format!("pane-zoom/{pane_id}"),
                        metrics,
                        move |w| {
                            w.update(shell.layout, |l| {
                                l.focus_pane(pane_id);
                                l.toggle_zoom();
                            });
                        },
                    )
                    .visible_when(move |r: &mut ReadCx<'_>| r.get(multi_pane) || zoomed),
                )
                .child(
                    pane_micro_button(
                        symbols::close(),
                        "Close pane",
                        format!("pane-close/{pane_id}"),
                        metrics,
                        move |w| w.update(shell.layout, |l| l.close_pane(pane_id)),
                    )
                    .visible_when(multi_pane),
                ),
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
                let keep_handle = handle.clone();
                build.on_cleanup(move |_| drop(keep_handle));
                let env = build.env();
                let vibrant = build.memo(move |read| {
                    read.get(env.host_capabilities).surface_materials
                        && !read.get(env.reduce_transparency)
                });
                session_pane_body(
                    build,
                    host.clone(),
                    handle,
                    session_state,
                    ThreadViewOptions {
                        session_id: session,
                        preferred_proc: focus_proc,
                        compact: false,
                        vibrant,
                    },
                )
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
            PaneContent::Terminal { target, .. } => {
                terminal_placeholder(&target.proc_id.to_string())
            }
        },
    );

    vstack()
        .test_id(format!("pane/{pane_id}"))
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .corner_radius(metrics.pane_radius)
        .background(ColorToken::Canvas)
        .shadow(Elevation::Subtle)
        .style_with(move |read, style| {
            if read.get(is_focused) && read.get(multi_pane) {
                style.border(0.5).border_color(tokens::PANE_BORDER_FOCUSED)
            } else {
                style.border(0.0)
            }
        })
        .on_tap(move |w| w.update(shell.layout, |l| l.focus_pane(pane_id)))
        .child(
            vstack()
                .fill()
                .min_width(0.0)
                .min_height(0.0)
                .corner_radius(metrics.pane_radius)
                .clipped()
                .child(pane_header)
                .child(body),
        )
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

fn empty_pane() -> El {
    vstack()
        .fill()
        .align(Align::Center)
        .distribute(Distribute::Center)
        .spacing(6.0)
        .padding(Edges::all(24.0))
        .child(
            icon(symbols::agent())
                .size(20.0)
                .foreground(ColorToken::LabelTertiary)
                .decorative(),
        )
        .child(
            text("Select a session or press ⌘K")
                .font(Font::Subheadline)
                .foreground(ColorToken::LabelSecondary),
        )
        .child(
            text("⌘D split right · ⌘⇧D split down · ⌘⇧⏎ zoom")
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

fn terminal_placeholder(proc_id: &str) -> El {
    vstack()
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
            text(format!("octara-tui viewport for {proc_id} (Stage H4-3)"))
                .font(Font::Caption)
                .foreground(ColorToken::LabelSecondary),
        )
}

fn proc_tree_preview(session_state: ReadSignal<SessionSnapshot>) -> El {
    vstack()
        .fill()
        .padding(Edges::all(18.0))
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
                    "{} processes · {} roots",
                    tree.nodes.len(),
                    tree.roots.len()
                )
            })
            .font(Font::Caption)
            .foreground(ColorToken::LabelSecondary),
        )
}
