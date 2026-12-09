use std::{fmt, sync::Arc};

use octara::prelude::*;
use octara_ui::button;
use octoii_core::{ProcInstance, SessionId};
use octoii_host::app::{
    AppHost,
    overview::{OverviewGroup, OverviewQuery, project_overview},
};

use octoii_protocol::rpc::SessionHealthView;

use crate::bridge::watch_signal;

#[derive(Clone, Copy, PartialEq)]
enum Route {
    Overview,
    Session(SessionId),
}

impl fmt::Display for Route {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Overview => formatter.write_str("overview"),
            Self::Session(id) => write!(formatter, "session/{id}"),
        }
    }
}

#[ui]
pub(super) fn root(build: &mut BuildCx<'_>, host: Arc<AppHost>) -> El {
    let route = build.signal(Route::Overview);
    scroll_view(Axis::Vertical)
        .fill()
        .child(vstack().padding(16).child(keyed(
            move |read| read.get(route),
            move |build, page| match page {
                Route::Overview => overview(build, &host, route),
                Route::Session(id) => session(build, &host, route, *id),
            },
        )))
}

#[derive(Clone, PartialEq)]
struct OverviewRow {
    title: String,
    session: Option<SessionId>,
}

fn append_groups(rows: &mut Vec<(String, OverviewRow)>, groups: Vec<OverviewGroup>) {
    for group in groups {
        rows.push((
            group.key.storage_key(),
            OverviewRow {
                title: group.label,
                session: None,
            },
        ));
        if !group.collapsed {
            for row in group.sessions {
                let id = row.session.id;
                rows.push((
                    format!("session/{id}"),
                    OverviewRow {
                        title: row.session.title,
                        session: Some(id),
                    },
                ));
            }
            append_groups(rows, group.children);
        }
    }
}

#[ui]
fn overview(build: &mut BuildCx<'_>, host: &AppHost, route: Signal<Route>) -> El {
    let state = watch_signal(build, host.overview().subscribe());
    let rows = build.derive_list(move |read| {
        let mut rows = Vec::new();
        append_groups(
            &mut rows,
            read.with(state, |state| {
                project_overview(state, &OverviewQuery::default())
            }),
        );
        rows
    });
    vstack()
        .spacing(6)
        .child(show(
            move |read| read.len(rows) == 0,
            move |_| {
                text(move |read: &mut ReadCx<'_>| {
                    match read.with(state, |state| state.connectivity) {
                        octoii_host::app::ConnectivityState::Degraded { .. } => {
                            "Waiting for sessions"
                        }
                        _ => "No sessions",
                    }
                })
            },
        ))
        .child(each(rows, move |build, key, row| {
            let title = move |read: &mut ReadCx<'_>| {
                read.try_get(row).map_or_else(String::new, |row| row.title)
            };
            if let Some(id) = build
                .read(|read| read.try_get(row))
                .and_then(|row| row.session)
            {
                button(title)
                    .haptic(None)
                    .test_id(key.as_str())
                    .on_tap(move |write| write.set(route, Route::Session(id)))
                    .build()
                    .label(title)
            } else {
                text(title)
                    .semantic_role(SemanticRole::Heading)
                    .test_id(key.as_str())
            }
        }))
}

#[ui]
fn session(
    build: &mut BuildCx<'_>,
    host: &Arc<AppHost>,
    route: Signal<Route>,
    id: SessionId,
) -> El {
    let handle = host.session(id);
    let state = watch_signal(build, handle.subscribe());
    build.on_cleanup(move |_| drop(handle));
    let host = host.clone();

    vstack().spacing(8).child((
        button("Back to sessions")
            .haptic(None)
            .test_id("back-to-sessions")
            .on_tap(move |write| write.set(route, Route::Overview))
            .build(),
        text(move |read: &mut ReadCx<'_>| {
            read.get(state)
                .session
                .map_or_else(|| "Waiting for session".into(), |session| session.title)
        })
        .semantic_role(SemanticRole::Heading)
        .test_id("session-title"),
        text(move |read: &mut ReadCx<'_>| format!("Processes: {}", read.get(state).procs.len())),
        text(
            move |read: &mut ReadCx<'_>| match read.with(state, |state| state.health) {
                Some(SessionHealthView::Healthy { .. }) => "Session healthy",
                Some(SessionHealthView::Degraded { .. }) => "Session degraded",
                Some(SessionHealthView::FenceLost { .. }) => "Session writer unavailable",
                None => "Waiting for session health",
            },
        ),
        keyed(
            move |read| {
                TimelineTarget(
                    read.get(state)
                        .procs
                        .iter()
                        .filter(|row| row.driver.has_entries())
                        .min_by_key(|row| (row.spawned_by.is_some(), row.id))
                        .map(|row| row.instance()),
                )
            },
            move |build, target| match target.0 {
                Some(target) => timeline(build, &host, target),
                None => text("No transcript"),
            },
        ),
    ))
}

#[derive(Clone, Copy, PartialEq)]
struct TimelineTarget(Option<ProcInstance>);

impl fmt::Display for TimelineTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(target) => write!(formatter, "{}/{}", target.proc_id, target.instance_gen),
            None => formatter.write_str("no-transcript"),
        }
    }
}

#[ui]
fn timeline(build: &mut BuildCx<'_>, host: &AppHost, target: ProcInstance) -> El {
    let handle = host.timeline(target);
    let state = watch_signal(build, handle.subscribe());
    build.on_cleanup(move |_| drop(handle));
    text(move |read: &mut ReadCx<'_>| {
        let view = read.get(state);
        format!("Turns: {}", view.turns.len())
    })
    .test_id("timeline-status")
}
