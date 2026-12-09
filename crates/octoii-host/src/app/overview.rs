//! Normalized resident state and deterministic application-level grouping.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use futures_util::StreamExt;
use octoii_core::{
    HostId, HostProfile, ProcId, ProcInstance, ProcRecord, ProcState, SessionId, SessionRecord,
    WorkspaceId, WorkspaceRegistration,
};
use octoii_protocol::overview::OverviewEvent;
use octoii_runtime::HostClock;
use tokio::sync::watch;

use crate::{HostRuntime, Result, runtime::AbortOnDrop};

use super::{
    AppBackend, ConnectivityState, Retry,
    local_state::{self, LocalState, LocalUiState},
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OverviewState {
    pub local_host: Option<HostId>,
    pub connectivity: ConnectivityState,
    pub hosts: BTreeMap<HostId, HostProfile>,
    pub workspaces: BTreeMap<WorkspaceId, WorkspaceRegistration>,
    pub sessions: BTreeMap<SessionId, SessionRecord>,
    pub procs: BTreeMap<ProcId, ProcRecord>,
    pub local: LocalUiState,
    pub activity: BTreeMap<ProcInstance, ProcActivity>,
    pub worktree_changes: BTreeMap<SessionId, BTreeMap<[u8; 32], WorktreeReview>>,
    /// Labels explicitly published for lock-screen use by the operator.
    pub activity_labels: super::live_activity::ActivityLabels,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcActivity {
    pub started_ms: Option<u64>,
    pub completed_ms: Option<u64>,
    pub completed_seq: Option<u64>,
    pub unread_transition: bool,
    pub was_blocked: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorktreeReview {
    Pending,
    Reviewed,
}

impl OverviewState {
    pub fn apply(&mut self, event: OverviewEvent, now_ms: u64) -> bool {
        match event {
            OverviewEvent::Snapshot(snapshot) => {
                self.local_host = Some(snapshot.local_host);
                self.hosts = snapshot
                    .hosts
                    .into_iter()
                    .map(|row| (row.host_id, row))
                    .collect();
                self.workspaces = snapshot
                    .workspaces
                    .into_iter()
                    .map(|row| (row.id, row))
                    .collect();
                self.sessions = snapshot
                    .sessions
                    .into_iter()
                    .map(|row| (row.id, row))
                    .collect();
                let visible: BTreeSet<_> =
                    snapshot.procs.iter().map(ProcRecord::instance).collect();
                self.procs
                    .retain(|_, row| visible.contains(&row.instance()));
                self.activity.retain(|key, _| visible.contains(key));
                self.worktree_changes
                    .retain(|id, _| self.sessions.contains_key(id));
                for row in snapshot.procs {
                    self.update_proc(row, now_ms);
                }
            }
            OverviewEvent::WorkspaceUpdated(row) => {
                self.workspaces.insert(row.id, row);
            }
            OverviewEvent::WorkspaceRemoved(id) => {
                self.workspaces.remove(&id);
                self.sessions.retain(|_, session| session.workspace != id);
                self.procs
                    .retain(|_, proc| self.sessions.contains_key(&proc.session_id));
                self.activity.retain(|instance, _| {
                    self.procs
                        .get(&instance.proc_id)
                        .is_some_and(|row| row.instance() == *instance)
                });
                self.worktree_changes
                    .retain(|session, _| self.sessions.contains_key(session));
            }
            OverviewEvent::SessionUpdated(row) => {
                self.sessions.insert(row.id, row);
            }
            OverviewEvent::ProcUpdated(row) => self.update_proc(*row, now_ms),
            OverviewEvent::HostUpdated(row) => {
                self.hosts.insert(row.host_id, row);
            }
            OverviewEvent::ResyncRequired => return false,
        }
        true
    }

    fn update_proc(&mut self, row: ProcRecord, now_ms: u64) {
        let current = row.instance();
        let previous = self.procs.insert(row.id, row);
        let row = &self.procs[&current.proc_id];
        let previous = previous.filter(|old| {
            if old.instance() == current {
                true
            } else {
                self.activity.remove(&old.instance());
                false
            }
        });
        let activity = self.activity.entry(current).or_default();
        if busy(&row.state) {
            if previous.as_ref().is_none_or(|old| !busy(&old.state)) {
                *activity = ProcActivity {
                    started_ms: Some(now_ms),
                    ..ProcActivity::default()
                };
            }
            activity.was_blocked |= blocked(&row.state);
        } else if previous.is_some_and(|old| busy(&old.state)) {
            activity.completed_ms = Some(row.exited_ms.unwrap_or(now_ms));
            activity.unread_transition = true;
        } else if let Some(exited) = row.exited_ms {
            activity.started_ms.get_or_insert(row.created_ms);
            activity.completed_ms.get_or_insert(exited);
        }
    }
}

pub(crate) fn running(state: &ProcState) -> bool {
    matches!(state, ProcState::Starting | ProcState::Running)
}

pub(crate) fn blocked(state: &ProcState) -> bool {
    matches!(
        state,
        ProcState::Blocked { .. } | ProcState::NeedsHandoff { .. }
    )
}

pub(crate) fn busy(state: &ProcState) -> bool {
    running(state) || blocked(state) || matches!(state, ProcState::Waiting { .. })
}

pub struct OverviewStore {
    state: watch::Sender<OverviewState>,
    local_path: Option<PathBuf>,
    local_write: Mutex<()>,
    _task: AbortOnDrop,
    _runtime: Arc<HostRuntime>,
}

impl OverviewStore {
    pub(super) fn start(
        runtime: Arc<HostRuntime>,
        backend: Arc<dyn AppBackend>,
        local: LocalState,
    ) -> Self {
        let (state, _) = watch::channel(OverviewState {
            local: local.initial,
            ..OverviewState::default()
        });
        let task = runtime.handle().spawn(observe(backend, state.clone()));
        Self {
            state,
            local_path: local.path,
            local_write: Mutex::new(()),
            _task: AbortOnDrop(task.abort_handle()),
            _runtime: runtime,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<OverviewState> {
        self.state.subscribe()
    }

    pub fn project(&self, query: &OverviewQuery) -> Vec<OverviewGroup> {
        project_overview(&self.state.borrow(), query)
    }

    pub fn set_pinned(&self, id: SessionId, pinned: bool) -> Result<()> {
        self.edit_local(|state| set_member(&mut state.pinned_sessions, id, pinned))
    }

    pub fn set_collapsed(&self, group: &GroupKey, collapsed: bool) -> Result<()> {
        self.edit_local(|state| {
            set_member(&mut state.collapsed_groups, group.storage_key(), collapsed)
        })
    }

    pub fn mark_read(&self, proc: ProcId, seq: u64) -> Result<()> {
        let observed = {
            let state = self.state.borrow();
            state.procs.get(&proc).and_then(|row| {
                let target = row.instance();
                state
                    .activity
                    .get(&target)
                    .map(|activity| (target, activity.completed_ms))
            })
        };
        self.edit_local(|state| {
            let current = state.last_read_seq.entry(proc).or_default();
            *current = (*current).max(seq);
        })?;
        if let Some((target, completed_ms)) = observed {
            self.state.send_if_modified(|state| {
                let Some(activity) = state.activity.get_mut(&target) else {
                    return false;
                };
                if activity.completed_ms != completed_ms || !activity.unread_transition {
                    return false;
                }
                activity.unread_transition = false;
                true
            });
        }
        Ok(())
    }

    fn edit_local(&self, edit: impl FnOnce(&mut LocalUiState)) -> Result<()> {
        let _write = self.local_write.lock().expect("local UI state write");
        let mut local = self.state.borrow().local.clone();
        edit(&mut local);
        if let Some(path) = &self.local_path {
            local_state::save(path, &local)?;
        }
        self.state.send_modify(|state| state.local = local);
        Ok(())
    }

    pub fn set_activity_labels(&self, labels: super::live_activity::ActivityLabels) {
        self.state
            .send_modify(|state| state.activity_labels = labels);
    }

    pub fn mark_worktree_reviewed(&self, session: SessionId, digest: [u8; 32]) {
        self.state.send_if_modified(|state| {
            let Some(review) = state
                .worktree_changes
                .get_mut(&session)
                .and_then(|changes| changes.get_mut(&digest))
            else {
                return false;
            };
            if *review == WorktreeReview::Reviewed {
                return false;
            }
            *review = WorktreeReview::Reviewed;
            true
        });
    }

    pub(super) fn record_worktree(&self, session: SessionId, digest: [u8; 32]) {
        self.state.send_if_modified(|state| {
            if !state.sessions.contains_key(&session) {
                return false;
            }
            use std::collections::btree_map::Entry;
            match state
                .worktree_changes
                .entry(session)
                .or_default()
                .entry(digest)
            {
                Entry::Vacant(entry) => {
                    entry.insert(WorktreeReview::Pending);
                    true
                }
                Entry::Occupied(_) => false,
            }
        });
    }

    pub(super) fn complete_entry(&self, target: ProcInstance, seq: u64, timestamp_ms: Option<u64>) {
        self.state.send_if_modified(|state| {
            if !state
                .procs
                .get(&target.proc_id)
                .is_some_and(|row| row.instance() == target)
            {
                return false;
            }
            let activity = state.activity.entry(target).or_default();
            if activity.completed_seq.is_some_and(|old| old >= seq) {
                return false;
            }
            activity.completed_seq = Some(seq);
            if let Some(timestamp_ms) = timestamp_ms {
                activity.completed_ms = Some(timestamp_ms);
            }
            true
        });
    }
}

fn set_member<T: Ord>(set: &mut BTreeSet<T>, item: T, value: bool) {
    if value {
        set.insert(item);
    } else {
        set.remove(&item);
    }
}

async fn observe(backend: Arc<dyn AppBackend>, state: watch::Sender<OverviewState>) {
    let clock = HostClock::new();
    let mut retry = Retry::default();
    let mut connectivity = backend.connectivity();
    loop {
        if let Ok(mut stream) = backend.observe_overview().await {
            let mut initialized = false;
            loop {
                tokio::select! {
                    changed = connectivity.changed() => {
                        if changed.is_err() { break; }
                        let status = *connectivity.borrow_and_update();
                        state.send_modify(|view| view.connectivity = status);
                    }
                    frame = stream.next() => {
                        let Some(Ok(event)) = frame else { break };
                        if event == OverviewEvent::ResyncRequired
                            || (!initialized && !matches!(event, OverviewEvent::Snapshot(_))) { break; }
                        let status = *connectivity.borrow_and_update();
                        state.send_modify(|view| {
                            view.apply(event, clock.now_ms());
                            view.connectivity = status;
                        });
                        initialized = true;
                        retry.reset();
                    }
                }
            }
        }
        let delay = retry.delay();
        let status = match *connectivity.borrow_and_update() {
            ConnectivityState::SyncedOffline => ConnectivityState::SyncedOffline,
            _ => ConnectivityState::Degraded {
                retry_in_ms: Some(delay),
            },
        };
        state.send_modify(|view| view.connectivity = status);
        tokio::select! {
            _ = retry.wait() => {},
            Ok(()) = connectivity.changed() => {}
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GroupBy {
    #[default]
    Host,
    Workspace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionFilterKind {
    Blocked,
    Running,
    HasChanges,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OverviewQuery {
    pub group_by: GroupBy,
    pub focused_only: bool,
    pub filter_text: String,
    pub host_filter: Option<HostId>,
    pub status_filter: Option<SessionFilterKind>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum GroupKey {
    Host(Option<HostId>),
    Workspace(WorkspaceId),
    HostWorkspace {
        host: Option<HostId>,
        workspace: WorkspaceId,
    },
}

impl GroupKey {
    pub fn storage_key(self) -> String {
        let host =
            |host: Option<HostId>| host.map_or_else(|| "unknown".into(), |id| id.to_string());
        match self {
            Self::Host(id) => format!("host/{}", host(id)),
            Self::HostWorkspace {
                host: id,
                workspace,
            } => format!("host/{}/workspace/{workspace}", host(id)),
            Self::Workspace(workspace) => format!("workspace/{workspace}"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverviewGroup {
    pub key: GroupKey,
    pub label: String,
    pub collapsed: bool,
    pub children: Vec<OverviewGroup>,
    pub sessions: Vec<SessionRow>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionRow {
    pub session: SessionRecord,
    pub primary_host: Option<HostId>,
    pub primary_host_label: String,
    pub remote_hosts: Vec<HostId>,
    pub blocked: bool,
    pub running: bool,
    pub has_changes: bool,
    pub unreviewed_changes: bool,
    pub unread_done: bool,
    pub pinned: bool,
    pub needs_attention_dot: bool,
    pub summary: Option<String>,
    pub recent_ms: u64,
    pub child_procs: usize,
}

pub fn project_overview(state: &OverviewState, query: &OverviewQuery) -> Vec<OverviewGroup> {
    let mut procs = BTreeMap::<_, Vec<_>>::new();
    for proc in state.procs.values() {
        procs.entry(proc.session_id).or_default().push(proc);
    }
    let filter = query.filter_text.trim().to_lowercase();
    let mut groups = BTreeMap::<_, BTreeMap<_, Vec<SessionRow>>>::new();
    for session in state.sessions.values() {
        let processes = procs.get(&session.id).map_or(&[][..], Vec::as_slice);
        let row = session_row(state, session, processes);
        let workspace = workspace_label(state, session.workspace);
        let matches_host = |id| Some(id) == row.primary_host || row.remote_hosts.contains(&id);
        if query.focused_only
            && !(row.blocked
                || row.running
                || row.unreviewed_changes
                || row.unread_done
                || row.pinned)
            || query.host_filter.is_some_and(|id| !matches_host(id))
            || query.status_filter.is_some_and(|filter| match filter {
                SessionFilterKind::Blocked => !row.blocked,
                SessionFilterKind::Running => !row.running,
                SessionFilterKind::HasChanges => !row.has_changes,
            })
            || !filter.is_empty()
                && ![
                    session.title.as_str(),
                    workspace.as_str(),
                    &row.primary_host_label,
                ]
                .into_iter()
                .chain(
                    row.remote_hosts
                        .iter()
                        .filter_map(|id| state.hosts.get(id).map(|host| host.name.as_str())),
                )
                .any(|text| text.to_lowercase().contains(&filter))
        {
            continue;
        }
        let host_group = (query.group_by == GroupBy::Host).then_some(row.primary_host);
        groups
            .entry(host_group)
            .or_default()
            .entry(session.workspace)
            .or_default()
            .push(row);
    }

    let group = |key: GroupKey, label, children, sessions| OverviewGroup {
        key,
        label,
        collapsed: state.local.collapsed_groups.contains(&key.storage_key()),
        children,
        sessions,
    };
    let mut result = Vec::new();
    for (host_group, workspaces) in groups {
        let mut children: Vec<_> = workspaces
            .into_iter()
            .map(|(workspace, mut rows)| {
                rows.sort_by_key(|row| {
                    (Reverse(row.pinned), Reverse(row.recent_ms), row.session.id)
                });
                group(
                    match host_group {
                        Some(host) => GroupKey::HostWorkspace { host, workspace },
                        None => GroupKey::Workspace(workspace),
                    },
                    workspace_label(state, workspace),
                    vec![],
                    rows,
                )
            })
            .collect();
        children.sort_by(|a, b| (&a.label, a.key).cmp(&(&b.label, b.key)));
        if let Some(host) = host_group {
            result.push(group(
                GroupKey::Host(host),
                host_label(state, host),
                children,
                vec![],
            ));
        } else {
            result.extend(children);
        }
    }
    result.sort_by(|a, b| (&a.label, a.key).cmp(&(&b.label, b.key)));
    result
}

fn session_row(
    state: &OverviewState,
    session: &SessionRecord,
    procs: &[&ProcRecord],
) -> SessionRow {
    let primary_host = procs
        .iter()
        .min_by_key(|proc| {
            (
                proc.spawned_by.is_some(),
                !busy(&proc.state),
                Reverse(proc.created_ms),
                proc.id,
            )
        })
        .map(|proc| proc.host)
        .or(state.local_host);
    let remote_hosts: BTreeSet<_> = procs
        .iter()
        .filter_map(|proc| (Some(proc.host) != primary_host).then_some(proc.host))
        .collect();
    let mut blocked_now = false;
    let mut running_now = false;
    let mut unread_done = false;
    let mut recent_ms = session.created_ms;
    let mut child_procs = 0;
    let mut summary = None;
    for proc in procs {
        blocked_now |= blocked(&proc.state);
        running_now |= running(&proc.state);
        child_procs += usize::from(proc.spawned_by.is_some());
        let activity = state.activity.get(&proc.instance());
        recent_ms = recent_ms
            .max(proc.created_ms)
            .max(activity.and_then(|row| row.started_ms).unwrap_or(0))
            .max(
                activity
                    .and_then(|row| row.completed_ms)
                    .or(proc.exited_ms)
                    .unwrap_or(0),
            );
        let read = state
            .local
            .last_read_seq
            .get(&proc.id)
            .copied()
            .unwrap_or(0);
        unread_done |= activity.is_some_and(|activity| {
            activity.completed_seq.map_or(
                activity.unread_transition || read == 0 && activity.completed_ms.is_some(),
                |seq| seq > read,
            )
        });
        if summary.is_none() {
            let text = match &proc.state {
                ProcState::Blocked { summary, .. } => Some(summary.as_str()),
                ProcState::NeedsHandoff { reason } => Some(reason.as_str()),
                _ => None,
            };
            summary = text.and_then(|text| text.lines().next()).map(str::to_owned);
        }
    }
    SessionRow {
        session: session.clone(),
        primary_host,
        primary_host_label: host_label(state, primary_host),
        remote_hosts: remote_hosts.into_iter().collect(),
        blocked: blocked_now,
        running: running_now,
        has_changes: state
            .worktree_changes
            .get(&session.id)
            .is_some_and(|changes| !changes.is_empty()),
        unreviewed_changes: state
            .worktree_changes
            .get(&session.id)
            .is_some_and(|changes| {
                changes
                    .values()
                    .any(|review| *review == WorktreeReview::Pending)
            }),
        unread_done,
        pinned: state.local.pinned_sessions.contains(&session.id),
        needs_attention_dot: blocked_now || !running_now && unread_done,
        summary,
        recent_ms,
        child_procs,
    }
}

fn workspace_label(state: &OverviewState, id: WorkspaceId) -> String {
    state
        .workspaces
        .get(&id)
        .and_then(|workspace| workspace.root.file_name())
        .map_or_else(
            || id.to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
}

fn host_label(state: &OverviewState, id: Option<HostId>) -> String {
    id.and_then(|id| state.hosts.get(&id))
        .map_or_else(|| "Host".into(), |host| host.name.clone())
}
