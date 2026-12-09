//! Session Thread view — currently wired to live `SessionHandle` + `ProcTimelineHandle`;
//! Stage H4-2 expands this module with `octara-markdown`, `RunFold`, `.sensitive()` Action Dock,
//! and Composer.

use std::{fmt, sync::Arc};

use octara::prelude::*;
use octoii_core::{ProcInstance, SessionId};
use octoii_host::app::{AppHost, session::SessionSnapshot};
use octoii_protocol::rpc::SessionHealthView;

use crate::bridge::watch_signal;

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
