//! Session Thread view ("Paper & Instrument"):
//! Pure-paper editorial timeline paired with ONE unified floating Bottom Island
//! that seamlessly integrates child approval notices, `.sensitive()` action prompts,
//! and the borderless Composer (or autonomous child read-only bar).

mod composer;
mod dock;
mod run_fold;
mod timeline;

use std::{fmt, sync::Arc};

use octara::prelude::*;
use octoii_core::{ProcInstance, SessionId};
use octoii_host::app::{
    AppHost,
    session::{SessionHandle, SessionSnapshot, project_action_dock},
};
use octoii_protocol::rpc::SessionHealthView;

use crate::{
    bridge::watch_signal,
    design::metrics::{MobileMetrics, SafeInsets},
    design::{
        primitives::{ActionTone, instrument_button, island, island_divider, signal_dot},
        voice,
    },
};

use composer::{compact_proc_rail, composer_section};
use dock::{child_approvals_section, sensitive_action_section, subproc_readonly_section};
use timeline::timeline_scroll_view;

/// Configuration for mounting a Session Thread body inside a Desktop pane or Compact view.
#[derive(Clone, Copy)]
pub(crate) struct ThreadViewOptions {
    pub session_id: SessionId,
    pub preferred_proc: Option<ProcInstance>,
    pub insets: ReadSignal<SafeInsets>,
    pub wide: bool,
    pub vibrant: ReadSignal<bool>,
}

#[ui]
pub(crate) fn session_pane_body(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    session_handle: Arc<SessionHandle>,
    session_state: ReadSignal<SessionSnapshot>,
    options: ThreadViewOptions,
) -> El {
    let ThreadViewOptions {
        session_id: id,
        preferred_proc,
        vibrant,
        insets,
        wide,
    } = options;
    let selected_proc = build.signal(preferred_proc);
    let target = build.memo(move |read| {
        let snap = read.get(session_state);
        if let Some(chosen) = read.get(selected_proc)
            && snap.procs.iter().any(|row| row.instance() == chosen)
        {
            return TimelineTarget(Some(chosen));
        }
        TimelineTarget(
            snap.procs
                .iter()
                .filter(|row| row.driver.has_entries())
                .min_by_key(|row| (row.spawned_by.is_some(), row.id))
                .or_else(|| snap.procs.first())
                .map(|row| row.instance()),
        )
    });

    let on_select_proc = move |w: &mut WriteCx<'_>, instance: ProcInstance| {
        w.set(selected_proc, Some(instance));
    };

    let health_banner = health_recovery_banner(build, session_handle.clone(), session_state);

    vstack()
        .test_id(format!("session-thread-{id}"))
        .grow(1.0)
        .basis(0.0)
        .min_width(0.0)
        .min_height(0.0)
        .child(health_banner)
        .child(keyed(
            move |read| read.get(target),
            move |build, target| match target.0 {
                Some(instance) => proc_thread_surface(
                    build,
                    host.clone(),
                    session_handle.clone(),
                    session_state,
                    instance,
                    vibrant,
                    insets,
                    wide,
                    on_select_proc,
                ),
                None => empty_session_surface(),
            },
        ))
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

#[allow(clippy::too_many_arguments)]
#[ui]
fn proc_thread_surface(
    build: &mut BuildCx<'_>,
    host: Arc<AppHost>,
    session_handle: Arc<SessionHandle>,
    session_state: ReadSignal<SessionSnapshot>,
    target: ProcInstance,
    vibrant: ReadSignal<bool>,
    insets: ReadSignal<SafeInsets>,
    wide: bool,
    on_select_proc: impl Fn(&mut WriteCx<'_>, ProcInstance) + Clone + 'static,
) -> El {
    let timeline_handle = host.timeline(target);
    let timeline_state = watch_signal(build, timeline_handle.subscribe());
    let keep_timeline = timeline_handle.clone();
    build.on_cleanup(move |_| drop(keep_timeline));

    let requires_biometrics = host.settings().requires_biometrics();
    let dock_state = build.memo(move |r| {
        let session = r.get(session_state);
        let timeline = r.get(timeline_state);
        project_action_dock(&session, Some(target), Some(&timeline), requires_biometrics)
    });
    let has_active_prompts = build.memo(move |r| !r.get(dock_state).prompts.is_empty());

    let h_pad = 16.0;

    // Center scrolling pure-paper Timeline Typography + octara-markdown + RunFold.
    let scroll_body = timeline_scroll_view(
        build,
        timeline_handle.clone(),
        timeline_state,
        has_active_prompts,
        on_select_proc.clone(),
    );

    // Single Unified Bottom Island (merges Child approval notice + `.sensitive()` Action Dock + Composer).
    let dock_session_handle = session_handle.clone();
    let bottom_dock_stack = keyed(
        move |r| {
            let dock = r.get(dock_state);
            let snap = r.get(session_state);
            format!(
                "c{}:p{}:ro{}:procs{}",
                dock.child_approvals.len(),
                dock.prompts.len(),
                dock.read_only_subproc.is_some(),
                snap.procs
                    .iter()
                    .map(|p| format!("{}:{:?}:{:?}", p.id, p.state, p.access_mode))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        },
        move |build, _| {
            let (dock, snap) = build.read(|r| (r.get(dock_state), r.get(session_state)));
            let proc_names = snap
                .procs
                .iter()
                .map(|p| {
                    (
                        p.id,
                        p.name
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| p.display_ref.clone()),
                    )
                })
                .collect::<Vec<_>>();

            let has_children = !dock.child_approvals.is_empty();
            let has_prompts = !dock.prompts.is_empty();

            // One single floating Instrument Island sharing one ambient shadow & concentric radius.
            let mut unified = island();
            let mut has_above = false;

            if has_children {
                unified = unified.child(child_approvals_section(
                    build,
                    dock.child_approvals.clone(),
                    proc_names,
                    on_select_proc.clone(),
                ));
                has_above = true;
            }

            if has_prompts {
                if has_above {
                    unified = unified.child(island_divider());
                }
                unified = unified.child(sensitive_action_section(
                    build,
                    dock_session_handle.clone(),
                    dock.clone(),
                ));
                has_above = true;
            }

            if has_above {
                unified = unified.child(island_divider());
            }

            if let Some(sub_info) = dock.read_only_subproc.clone() {
                let parent_instance = snap
                    .procs
                    .iter()
                    .find(|p| p.id == sub_info.parent)
                    .map(|p| p.instance());
                unified = unified.child(subproc_readonly_section(
                    build,
                    sub_info,
                    parent_instance,
                    on_select_proc.clone(),
                ));
            } else {
                unified = unified.child(composer_section(
                    build,
                    timeline_handle.clone(),
                    timeline_state,
                ));
            }

            let mut inner = vstack()
                .fill_width()
                .max_width(720.0)
                .spacing(8.0)
                .child(unified);

            if !has_prompts && snap.procs.len() > 1 {
                inner = inner.child(compact_proc_rail(
                    build,
                    snap.procs,
                    target,
                    vibrant,
                    on_select_proc.clone(),
                ));
            }

            hstack()
                .fill_width()
                .shrink(0.0)
                .distribute(Distribute::Center)
                .style_with(move |read, style| {
                    let safe = read.get(insets);
                    let bottom = if wide {
                        MobileMetrics::island_bottom(safe)
                    } else {
                        safe.bottom_clearance().max(12.0)
                    };
                    let (left, right) = if wide {
                        (h_pad, h_pad)
                    } else {
                        (safe.left + h_pad, safe.right + h_pad)
                    };
                    style.padding(Edges::from([
                        Some(Length::Px(4.0)),
                        Some(Length::Px(right)),
                        Some(Length::Px(bottom)),
                        Some(Length::Px(left)),
                    ]))
                })
                .child(inner)
        },
    );

    vstack()
        .grow(1.0)
        .basis(0.0)
        .min_width(0.0)
        .min_height(0.0)
        .child(scroll_body)
        .child(bottom_dock_stack)
}

fn health_recovery_banner(
    _build: &mut BuildCx<'_>,
    handle: Arc<SessionHandle>,
    session_state: ReadSignal<SessionSnapshot>,
) -> View {
    let h_pad = 16.0;
    show(
        move |r| {
            matches!(
                r.with(session_state, |s| s.health),
                Some(SessionHealthView::Degraded { .. } | SessionHealthView::FenceLost { .. })
            )
        },
        move |build| {
            let recovering = build.signal(false);
            let h = handle.clone();
            hstack()
                .test_id("session-health-banner")
                .fill_width()
                .distribute(Distribute::Center)
                .padding(Edges::from([
                    Some(Length::Px(8.0)),
                    Some(Length::Px(h_pad)),
                    Some(Length::Px(4.0)),
                    Some(Length::Px(h_pad)),
                ]))
                .child(
                    island()
                        .max_width(720.0)
                        .padding(Edges::from([
                            Some(Length::Px(10.0)),
                            Some(Length::Px(14.0)),
                            Some(Length::Px(10.0)),
                            Some(Length::Px(14.0)),
                        ]))
                        .child(
                            hstack()
                                .fill_width()
                                .spacing(10.0)
                                .align(Align::Center)
                                .child(signal_dot(ColorToken::Warning))
                                .child(
                                    voice::whisper(move |r: &mut ReadCx<'_>| {
                                        match r.with(session_state, |s| s.health) {
                                            Some(SessionHealthView::FenceLost { .. }) => {
                                                "Writer lease lost — recover to resume sending"
                                            }
                                            _ => "Session health degraded",
                                        }
                                    })
                                    .foreground(ColorToken::Label)
                                    .grow(1.0)
                                    .min_width(0.0),
                                )
                                .child(instrument_button(
                                    "Recover Writer",
                                    "recover-writer-button",
                                    ActionTone::Secondary,
                                    recovering.into(),
                                    move |w| {
                                        if w.get(recovering) {
                                            return;
                                        }
                                        w.set(recovering, true);
                                        let h = h.clone();
                                        w.spawn("recover writer", move |task| async move {
                                            let _ = h.recover_writer().await;
                                            let _ = task.write(|w| w.set(recovering, false));
                                        });
                                    },
                                )),
                        ),
                )
        },
    )
}

fn empty_session_surface() -> El {
    vstack()
        .fill()
        .align(Align::Center)
        .distribute(Distribute::Center)
        .padding(Edges::all(24.0))
        .child(voice::whisper("No active processes").foreground(ColorToken::LabelTertiary))
}
