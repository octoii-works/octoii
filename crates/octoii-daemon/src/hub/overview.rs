//! Reconcile consecutive authorized snapshots into bounded overview events.

use std::collections::BTreeMap;

use octoii_protocol::overview::{OverviewEvent, OverviewSnapshot};
pub(crate) fn changes(before: OverviewSnapshot, after: &OverviewSnapshot) -> Vec<OverviewEvent> {
    let mut events = Vec::new();
    let removed_hosts = changed(
        before.hosts,
        &after.hosts,
        |row| row.host_id,
        OverviewEvent::HostUpdated,
        &mut events,
    );
    let removed_workspaces = changed(
        before.workspaces,
        &after.workspaces,
        |row| row.id,
        OverviewEvent::WorkspaceUpdated,
        &mut events,
    );
    let removed_sessions = changed(
        before.sessions,
        &after.sessions,
        |row| row.id,
        OverviewEvent::SessionUpdated,
        &mut events,
    );
    let removed_procs = changed(
        before.procs,
        &after.procs,
        |row| row.id,
        |row| OverviewEvent::ProcUpdated(Box::new(row)),
        &mut events,
    );
    if !removed_hosts.is_empty() || !removed_sessions.is_empty() || !removed_procs.is_empty() {
        return vec![OverviewEvent::ResyncRequired];
    }
    events.extend(
        removed_workspaces
            .into_iter()
            .map(OverviewEvent::WorkspaceRemoved),
    );
    events
}

fn changed<T: Clone + Eq, K: Copy + Ord>(
    before: Vec<T>,
    after: &[T],
    key: impl Fn(&T) -> K,
    update: impl Fn(T) -> OverviewEvent,
    events: &mut Vec<OverviewEvent>,
) -> Vec<K> {
    let mut before: BTreeMap<_, _> = before.into_iter().map(|row| (key(&row), row)).collect();
    events.extend(
        after
            .iter()
            .filter(|row| before.remove(&key(row)).as_ref() != Some(row))
            .cloned()
            .map(update),
    );
    before.into_keys().collect()
}
