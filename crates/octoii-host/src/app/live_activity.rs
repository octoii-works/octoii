//! A small, privacy-scoped lock-screen projection with caller-supplied time.

use std::collections::BTreeMap;

use octoii_core::{HostId, SessionId};
use serde::Serialize;

use super::overview::{OverviewState, blocked, busy, running};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActivityLabels {
    hosts: BTreeMap<HostId, String>,
    sessions: BTreeMap<SessionId, String>,
}

impl ActivityLabels {
    /// Supply an intentionally public label. Application names and transcript
    /// titles can contain private context and are never copied automatically.
    pub fn with_host(mut self, host: HostId, public_label: &str) -> Self {
        self.hosts
            .insert(host, public_label.chars().take(32).collect());
        self
    }

    pub fn with_session(mut self, session: SessionId, public_label: &str) -> Self {
        self.sessions
            .insert(session, public_label.chars().take(32).collect());
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityPhase {
    Working,
    ApprovalNeeded,
    Ready,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatusTag {
    Running,
    ApprovalNeeded,
    Finished,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LiveActivitySnapshot {
    pub state: ActivityPhase,
    pub active_procs: u16,
    pub blocked_count: u16,
    pub host_label: String,
    pub session_title: Option<String>,
    pub status_tag: ActivityStatusTag,
    pub deep_link: String,
    pub updated_at_ms: u64,
}

pub fn project_live_activity(
    overview: &OverviewState,
    now_ms: u64,
    hide_titles: bool,
) -> Option<LiveActivitySnapshot> {
    let mut active_procs = 0_u16;
    let mut blocked_count = 0_u16;
    let mut working = None;
    let mut needs_input = None;
    let mut finished = None;
    for row in overview
        .procs
        .values()
        .filter(|row| overview.sessions.contains_key(&row.session_id))
    {
        let activity = overview.activity.get(&row.instance());
        let started = activity
            .and_then(|row| row.started_ms)
            .unwrap_or(row.created_ms);
        if blocked(&row.state) {
            blocked_count = blocked_count.saturating_add(1);
            needs_input = needs_input.or(Some(row));
        } else if busy(&row.state) {
            active_procs = active_procs.saturating_add(1);
            if (running(&row.state) || activity.is_some())
                && (now_ms.saturating_sub(started) > 10_000
                    || activity.is_some_and(|row| row.was_blocked))
            {
                working = working.or(Some(row));
            }
        } else if let Some(done) = activity.and_then(|row| row.completed_ms).or(row.exited_ms)
            && done <= now_ms
            && now_ms - done < 300_000
            && (done.saturating_sub(started) > 10_000
                || activity.is_some_and(|row| row.was_blocked))
            && finished.is_none_or(|(last, _)| done > last)
        {
            finished = Some((done, row));
        }
    }
    let (state, status_tag, row) = if let Some(row) = needs_input {
        (
            ActivityPhase::ApprovalNeeded,
            ActivityStatusTag::ApprovalNeeded,
            row,
        )
    } else if let Some(row) = working {
        (ActivityPhase::Working, ActivityStatusTag::Running, row)
    } else if active_procs == 0 {
        (
            ActivityPhase::Ready,
            ActivityStatusTag::Finished,
            finished?.1,
        )
    } else {
        return None;
    };
    Some(LiveActivitySnapshot {
        state,
        active_procs,
        blocked_count,
        host_label: overview
            .activity_labels
            .hosts
            .get(&row.host)
            .cloned()
            .unwrap_or_else(|| "Host".into()),
        session_title: (!hide_titles)
            .then(|| {
                overview
                    .activity_labels
                    .sessions
                    .get(&row.session_id)
                    .cloned()
            })
            .flatten(),
        status_tag,
        deep_link: format!("octoii://session/{}", row.session_id),
        updated_at_ms: now_ms,
    })
}
