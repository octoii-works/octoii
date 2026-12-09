//! Rex-style floating rounded pane cards with 6px split gutters and whisper-quiet 30px micro headers.

use std::{fmt, sync::Arc};

use octara::{model::surface::host::capabilities::HostSurfaceKind, prelude::*};
use octoii_core::{ProcInstance, SessionId};
use octoii_host::app::{AppHost, overview::OverviewState, session::SessionSnapshot};
use octoii_protocol::rpc::SessionHealthView;

use crate::{
    bridge::watch_signal,
    shell::ShellState,
    symbols,
    theme::tokens,
    workspace::{PaneContent, PaneId, SplitAxis, SplitNode},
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

    let caps_signal = build.env().host_capabilities;
    let is_ios = build.read(|read| read.get(caps_signal).surface) == HostSurfaceKind::Ios;
    let pane_radius = if is_ios { 16.0 } else { 10.0 };
    let header_height = if is_ios { 44.0 } else { 34.0 };
    let header_pad = if is_ios { 16.0 } else { 14.0 };

    // Rex-style ultra-minimal pane header (scaled cleanly for touch on iOS Landscape):
    // Left: quiet icon + single-line title
    // Right: subtle monochrome split / zoom / close micro-icons (shown on focused pane)
    let pane_header = hstack()
        .test_id(format!("pane-header/{pane_id}"))
        .fill_width()
        .height(header_height)
        .shrink(0.0)
        .padding(Edges::horizontal(header_pad))
        .spacing(8.0)
        .align(Align::Center)
        .child(
            icon(symbols::agent())
                .size(if is_ios { 15.0 } else { 13.0 })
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
            .font(if is_ios {
                Font::Subheadline
            } else {
                Font::Caption
            })
            .font_size(if is_ios { 14.5 } else { 12.5 })
            .font_weight(if is_ios { 600 } else { 500 })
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
        // Subtle right-aligned Rex micro-actions (only bright on focused pane)
        .child(
            hstack()
                .spacing(if is_ios { 4.0 } else { 2.0 })
                .align(Align::Center)
                .visible_when(move |r: &mut ReadCx<'_>| r.get(is_focused) || !r.get(multi_pane))
                .child(pane_micro_icon(
                    symbols::split_horizontal(),
                    "Split right",
                    format!("pane-split-h/{pane_id}"),
                    is_ios,
                    move |w| {
                        w.update(shell.layout, |l| {
                            l.focus_pane(pane_id);
                            l.split_focused(SplitAxis::Horizontal, None);
                        });
                    },
                ))
                .child(pane_micro_icon(
                    symbols::split_vertical(),
                    "Split down",
                    format!("pane-split-v/{pane_id}"),
                    is_ios,
                    move |w| {
                        w.update(shell.layout, |l| {
                            l.focus_pane(pane_id);
                            l.split_focused(SplitAxis::Vertical, None);
                        });
                    },
                ))
                .child(
                    pane_micro_icon(
                        if zoomed {
                            symbols::unzoom_pane()
                        } else {
                            symbols::zoom_pane()
                        },
                        if zoomed { "Exit zoom" } else { "Zoom pane" },
                        format!("pane-zoom/{pane_id}"),
                        is_ios,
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
                    pane_micro_icon(
                        symbols::close(),
                        "Close pane",
                        format!("pane-close/{pane_id}"),
                        is_ios,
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

    // Rex floating rounded pane card: depth via ambient shadow + inner rim highlight,
    // zero header divider line, whisper-thin focus hint only in multi-pane splits.
    vstack()
        .test_id(format!("pane/{pane_id}"))
        .fill()
        .min_width(0.0)
        .min_height(0.0)
        .corner_radius(pane_radius)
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
                .corner_radius(pane_radius)
                .clipped()
                .child(pane_header)
                .child(body),
        )
}

fn pane_micro_icon(
    glyph: Icon,
    label: &'static str,
    test_id: String,
    touch: bool,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let box_size = if touch { 30.0 } else { 22.0 };
    let icon_size = if touch { 14.5 } else { 12.0 };
    hstack()
        .test_id(test_id)
        .semantic_role(SemanticRole::Button)
        .label(label)
        .width(box_size)
        .height(box_size)
        .corner_radius(if touch { 8.0 } else { 5.0 })
        .align(Align::Center)
        .distribute(Distribute::Center)
        .cursor(CursorStyle::PointingHand)
        .for_state(octara::State::HOVER, |p| {
            p.background(ColorToken::FillHover)
        })
        .on_tap(on_tap)
        .child(
            icon(glyph)
                .size(icon_size)
                .foreground(ColorToken::LabelTertiary)
                .decorative(),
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

/// Shared Session + Timeline body (wired to real `SessionHandle` + `ProcTimelineHandle`;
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
                .padding(Edges::from([
                    Some(Length::Px(16.0)),
                    Some(Length::Px(22.0)),
                    Some(Length::Px(24.0)),
                    Some(Length::Px(22.0)),
                ]))
                .child(
                    vstack()
                        .fill_width()
                        .max_width(760.0)
                        .spacing(12.0)
                        .child(
                            hstack()
                                .spacing(10.0)
                                .align(Align::Center)
                                .child(
                                    text(move |read: &mut ReadCx<'_>| {
                                        format!("{} Procs", read.get(session_state).procs.len())
                                    })
                                    .font(Font::Caption)
                                    .monospaced_digits(true)
                                    .foreground(ColorToken::LabelTertiary),
                                )
                                .child(
                                    text("·")
                                        .font(Font::Caption)
                                        .foreground(ColorToken::LabelQuaternary),
                                )
                                .child(
                                    text(move |read: &mut ReadCx<'_>| {
                                        match read.with(session_state, |s| s.health) {
                                            Some(SessionHealthView::Healthy { .. }) => "Healthy",
                                            Some(SessionHealthView::Degraded { .. }) => "Degraded",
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
        .corner_radius(10.0)
        .background(ColorToken::Recessed)
        .child(
            text(move |read: &mut ReadCx<'_>| {
                let view = read.get(timeline_state);
                format!("Turns: {}", view.turns.len())
            })
            .test_id("timeline-status")
            .font(Font::Caption)
            .font_weight(500)
            .monospaced_digits(true)
            .foreground(ColorToken::LabelSecondary),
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
            .foreground(ColorToken::Label)
            .line_limit(4),
        )
}
