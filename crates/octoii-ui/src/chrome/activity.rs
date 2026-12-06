//! Window-local display state for the authenticated terminal activity feed.

use octoii_core::{
    DriverKind, ProcState, SessionAddr, TerminalActivity, TerminalActivityFrame, TerminalNotice,
};

use super::{
    App, AppError, Intent, ProcInstance, ProcRecord, SessionId, Shell, WindowId, WindowMount,
    catalog,
};
use crate::{
    design::{
        controls::icon_action,
        overlays::{ActivityItem, ActivityStatus, activity_popover},
    },
    model::{
        Action, NavTarget, Overlay, RadarStatus, TerminalPresentation, bounded_summary,
        terminal_radar_status,
    },
};
use octara::prelude::*;
use octara_kit::{icons::EYE, overlay::PopoverState};
use octoii_client::rpc::WindowSnapshot;

impl Shell {
    #[ui]
    pub(super) fn activity_anchor(self, b: &mut BuildCx<'_>, placement: Placement) -> El {
        let open = b.binding(
            move |r| {
                self.overlay(r) == Some(Overlay::Radar) && !r.with(self.security, Option::is_some)
            },
            move |w, open| {
                if open {
                    self.run(w, Action::Activity);
                } else if w.read(|r| self.overlay(r)) == Some(Overlay::Radar) {
                    self.close_overlay(w);
                }
            },
        );
        let alert = b.memo(move |r| {
            let terminals = r.get(self.terminals);
            r.with(self.snapshot, |snapshot| {
                !snapshot.unavailable
                    && catalog(snapshot, &terminals, self.host, |catalog| {
                        let counts = catalog.radar_counts();
                        counts.error + counts.blocked > 0
                    })
            })
        });
        let anchor = icon_action("open-activity", "Activity · ⌘.", EYE, open, |_| {})
            .width(crate::design::tokens::ICON_CONTROL)
            .relative()
            .expanded(open)
            .child(
                vstack()
                    .test_id("activity-attention")
                    .size(6)
                    .shape(Shape::Circle)
                    .background(ColorToken::Warning)
                    .absolute()
                    .top(4)
                    .right(4)
                    .decorative()
                    .visible_when(alert),
            );
        let popup = PopoverState::controlled(open)
            .focus_trap(FocusTrapFeatures::INITIAL_FOCUS | FocusTrapFeatures::RESTORE_FOCUS);
        popup.overlay(popup.button(anchor), placement, None, move |b| {
            popup.panel(self.activity_panel(b))
        })
    }

    #[ui]
    pub(super) fn activity_panel(self, b: &mut BuildCx<'_>) -> El {
        let theme = b.read(|r| {
            r.with(self.appearance, |prefs| {
                prefs.design_theme(ColorScheme::Light)
            })
        });
        activity_popover(
            b,
            theme,
            move |r| {
                let terminals = r.get(self.terminals);
                r.with(self.snapshot, |snapshot| {
                    if snapshot.unavailable {
                        return Vec::new();
                    }
                    catalog(snapshot, &terminals, self.host, |catalog| {
                        catalog.activity()
                    })
                    .into_iter()
                    .filter_map(|row| {
                        let NavTarget::Proc { host, instance } = row.target else {
                            return None;
                        };
                        let status = match row.status {
                            RadarStatus::Blocked => ActivityStatus::Blocked,
                            RadarStatus::Error => ActivityStatus::Error,
                            RadarStatus::Working => ActivityStatus::Working,
                            RadarStatus::Done => ActivityStatus::Done,
                            RadarStatus::Idle => return None,
                        };
                        Some((
                            (SessionAddr::new(host, row.session), instance),
                            ActivityItem {
                                title: row.title,
                                detail: row.summary,
                                status,
                            },
                        ))
                    })
                    .collect()
                })
            },
            move |w, (addr, instance)| self.choose_published_proc(w, addr, instance),
        )
        .label("Activity")
    }
}

#[derive(Clone, Copy)]
enum Publication<'a> {
    Missing,
    Exact(&'a ProcRecord),
    Stale,
}

fn published(
    snapshot: &WindowSnapshot,
    session: SessionId,
    target: ProcInstance,
) -> Publication<'_> {
    if snapshot.unavailable {
        return Publication::Missing;
    }
    let records = || {
        snapshot
            .processes
            .iter()
            .filter(|proc| proc.id == target.proc_id)
    };
    let Some(proc) = records().max_by_key(|proc| proc.instance_gen) else {
        return Publication::Missing;
    };
    if proc.instance_gen < target.instance_gen {
        return Publication::Missing;
    }
    if proc.instance() != target
        || proc.session_id != session
        || records()
            .filter(|row| row.instance() == target)
            .nth(1)
            .is_some()
    {
        return Publication::Stale;
    }
    if snapshot.sessions.iter().any(|row| row.id == session) {
        Publication::Exact(proc)
    } else {
        Publication::Missing
    }
}

fn live_terminal(proc: &ProcRecord) -> bool {
    matches!(proc.driver, DriverKind::Pty { .. })
        && !proc.state.is_terminal()
        && !matches!(proc.state, ProcState::Unknown)
}

fn terminal_publication(
    snapshot: &WindowSnapshot,
    session: SessionId,
    target: ProcInstance,
) -> Publication<'_> {
    match published(snapshot, session, target) {
        Publication::Exact(proc) if !live_terminal(proc) => Publication::Stale,
        publication => publication,
    }
}

fn present(
    mut activity: TerminalActivity,
    previous: Option<&TerminalPresentation>,
) -> TerminalPresentation {
    let previous = previous.filter(|value| value.activity.session == activity.session);
    if let Some(status) = &mut activity.metadata.status {
        status.summary = bounded_summary(&status.summary);
    }
    activity.metadata.cwd = activity
        .metadata
        .cwd
        .filter(|cwd| cwd.len() <= 4096 && !cwd.chars().any(char::is_control));
    TerminalPresentation {
        activity,
        notice: previous.and_then(|value| value.notice.clone()),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Source {
    Kernel,
    Terminal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Notification {
    session: SessionId,
    target: ProcInstance,
    foreground: bool,
    source: Source,
    summary: &'static str,
}

fn attention_summary(source: Source, status: RadarStatus) -> Option<&'static str> {
    match (source, status) {
        (Source::Terminal, RadarStatus::Blocked) => Some("Terminal blocked"),
        (Source::Terminal, RadarStatus::Error) => Some("Terminal reported an error"),
        (Source::Terminal, RadarStatus::Done) => Some("Terminal finished"),
        (Source::Kernel, RadarStatus::Blocked) => Some("Process blocked"),
        (Source::Kernel, RadarStatus::Error) => Some("Process reported an error"),
        (Source::Kernel, RadarStatus::Done) => Some("Process finished"),
        _ => None,
    }
}

fn may_notify(security_active: bool, foreground: bool, focused: bool) -> bool {
    !security_active && (!foreground || !focused)
}

/// Applies authenticated terminal activity without modifying process state or focus.
pub fn apply_terminal_activity(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    frame: TerminalActivityFrame,
    foreground: bool,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| match frame {
        TerminalActivityFrame::Snapshot(activities) => {
            let terminals = w.with(shell.snapshot, |snapshot| {
                activities
                    .into_iter()
                    .filter(|row| {
                        !matches!(
                            terminal_publication(snapshot, row.session, row.target),
                            Publication::Stale
                        )
                    })
                    .map(|row| (row.target, present(row, None)))
                    .collect()
            });
            w.set_if_changed(shell.terminals, terminals);
            shell.discard_terminal_notices(w, None);
        }
        TerminalActivityFrame::Updated(activity) => shell.terminal_update(w, activity, foreground),
        TerminalActivityFrame::Removed(instance) => {
            let mut terminals = w.get(shell.terminals);
            if terminals.remove(&instance).is_some() {
                w.set(shell.terminals, terminals);
            }
            shell.discard_terminal_notices(w, Some(instance));
        }
        TerminalActivityFrame::Notification(notice) => shell.terminal_notice(w, notice, foreground),
    })
}

impl Shell {
    pub(super) fn prune_terminal_activity(self, w: &mut WriteCx<'_>, snapshot: &WindowSnapshot) {
        let mut terminals = w.get(self.terminals);
        terminals.retain(|&target, value| {
            !matches!(
                terminal_publication(snapshot, value.activity.session, target),
                Publication::Stale
            )
        });
        w.set_if_changed(self.terminals, terminals);
    }

    fn terminal_update(self, w: &mut WriteCx<'_>, activity: TerminalActivity, foreground: bool) {
        let mut terminals = w.get(self.terminals);
        let (session, target) = (activity.session, activity.target);
        let previous = terminals.get(&target);
        let current = present(activity, previous);
        let (stale, notification) = w.with(self.snapshot, |snapshot| {
            match terminal_publication(snapshot, session, target) {
                Publication::Exact(proc) => {
                    let before = terminal_radar_status(
                        proc,
                        previous.filter(|value| value.activity.session == session),
                    );
                    let after = terminal_radar_status(proc, Some(&current));
                    let summary = (before != after)
                        .then(|| attention_summary(Source::Terminal, after))
                        .flatten();
                    (false, summary)
                }
                Publication::Missing => (false, None),
                Publication::Stale => (true, None),
            }
        });
        if stale {
            terminals.remove(&target);
        } else {
            terminals.insert(target, current);
        }
        w.set_if_changed(self.terminals, terminals);
        if let Some(summary) = notification {
            self.queue_notification(
                w,
                Notification {
                    session,
                    target,
                    foreground,
                    source: Source::Terminal,
                    summary,
                },
            );
        }
    }

    fn terminal_notice(self, w: &mut WriteCx<'_>, notice: TerminalNotice, foreground: bool) {
        let (session, target) = (notice.session, notice.target);
        if !w.with(self.snapshot, |snapshot| {
            matches!(
                terminal_publication(snapshot, session, target),
                Publication::Exact(_)
            )
        }) {
            return;
        }
        let title = notice
            .title
            .as_deref()
            .map_or_else(String::new, bounded_summary);
        let body = bounded_summary(&notice.body);
        let summary = match (title.is_empty(), body.is_empty()) {
            (true, true) => return,
            (true, false) => body,
            (false, true) => title,
            (false, false) if title == body => body,
            (false, false) => bounded_summary(&format!("{title} · {body}")),
        };
        let mut terminals = w.get(self.terminals);
        let activity = terminals
            .entry(target)
            .or_insert_with(|| TerminalPresentation {
                activity: TerminalActivity {
                    target,
                    session,
                    metadata: Default::default(),
                    boundary: None,
                },
                notice: None,
            });
        if activity.activity.session != session {
            return;
        }
        activity.notice = Some(summary);
        w.set_if_changed(self.terminals, terminals);
        self.queue_notification(
            w,
            Notification {
                session,
                target,
                foreground,
                source: Source::Terminal,
                summary: "Terminal notification",
            },
        );
    }

    pub(super) fn queue_kernel_notification(
        self,
        w: &mut WriteCx<'_>,
        session: SessionId,
        target: ProcInstance,
        status: RadarStatus,
    ) {
        if let Some(summary) = attention_summary(Source::Kernel, status) {
            self.queue_notification(
                w,
                Notification {
                    session,
                    target,
                    foreground: true,
                    source: Source::Kernel,
                    summary,
                },
            );
        }
    }

    fn notification_allowed(self, w: &mut WriteCx<'_>, notification: Notification) -> bool {
        let secured = w.with(self.security, Option::is_some);
        let focused = w.with(self.state, |state| {
            state.window.focused_pane().is_some_and(|pane| {
                pane.content.instance == Some(notification.target)
                    && pane.content.block.session_id == notification.session
            })
        });
        may_notify(secured, notification.foreground, focused)
            && w.with(self.snapshot, |snapshot| {
                let publication = if notification.source == Source::Terminal {
                    terminal_publication(snapshot, notification.session, notification.target)
                } else {
                    published(snapshot, notification.session, notification.target)
                };
                matches!(publication, Publication::Exact(_))
            })
    }

    fn queue_notification(self, w: &mut WriteCx<'_>, notification: Notification) {
        if !self.notification_allowed(w, notification) {
            return;
        }
        let mut pending = w.get(self.notifications);
        if pending.len() < 64 {
            pending.push_back(notification);
            w.set(self.notifications, pending);
        }
    }

    fn discard_terminal_notices(self, w: &mut WriteCx<'_>, target: Option<ProcInstance>) {
        let mut pending = w.get(self.notifications);
        pending.retain(|notice| {
            notice.source != Source::Terminal
                || target.is_some_and(|target| notice.target != target)
        });
        w.set_if_changed(self.notifications, pending);
    }

    pub(super) fn take_notification(self, w: &mut WriteCx<'_>) -> Option<Intent> {
        let mut pending = w.get(self.notifications);
        let next = loop {
            let Some(notification) = pending.pop_front() else {
                break None;
            };
            if self.notification_allowed(w, notification) {
                break Some(Intent::Notify {
                    instance: notification.target,
                    summary: notification.summary.into(),
                });
            }
        };
        w.set_if_changed(self.notifications, pending);
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifications_require_an_unsecured_background_target() {
        assert!(may_notify(false, true, false));
        assert!(may_notify(false, false, true));
        assert!(!may_notify(false, true, true));
        assert!(!may_notify(true, false, false));
        assert!(!may_notify(true, true, false));
    }
}
