use std::collections::{BTreeMap, BTreeSet};

use octoii_core::{
    BlockKind, BlockRef, DriverKind, HostId, ProcId, ProcInstance, ProcRecord, ProcState,
    SessionAddr, SessionId, SessionRecord, TerminalActivity, TerminalProgramState,
    TerminalProgressState, TerminalShellBoundary, WorkspaceId,
};

use super::{ChromeMode, HostEffect, NavTarget, Overlay, PaneContent, WindowState, nonempty};

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum RadarStatus {
    Blocked,
    Error,
    Working,
    Done,
    #[default]
    Idle,
}

impl RadarStatus {
    #[cfg(unix)]
    pub(crate) fn from_proc_state(state: &ProcState) -> Self {
        proc_state(state).0
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blocked => "Blocked",
            Self::Error => "Error",
            Self::Working => "Working",
            Self::Done => "Done",
            Self::Idle => "Idle",
        }
    }
}

/// Presentation data from an authenticated terminal feed for one exact Proc.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalPresentation {
    pub activity: TerminalActivity,
    pub notice: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct Workspace<'a> {
    pub host: HostId,
    pub id: WorkspaceId,
    pub title: &'a str,
    pub cwd: &'a str,
}

/// The caller supplies authorized snapshots and a monotonic publication sequence.
/// Session and Proc records can be borrowed directly from the client projection.
#[derive(Clone, Copy)]
pub struct Catalog<'a> {
    pub sequence: u64,
    pub hosts: &'a [(HostId, &'a str)],
    pub workspaces: &'a [Workspace<'a>],
    pub sessions: &'a [SessionRecord],
    pub procs: &'a [ProcRecord],
    pub terminal: &'a BTreeMap<ProcInstance, TerminalPresentation>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RadarFilter {
    pub statuses: BTreeSet<RadarStatus>,
    pub query: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RadarCounts {
    pub blocked: usize,
    pub error: usize,
    pub working: usize,
    pub done: usize,
    pub idle: usize,
}

impl RadarCounts {
    pub fn active(self) -> usize {
        self.blocked + self.error + self.working + self.done
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NavItem {
    pub target: NavTarget,
    pub session: SessionId,
    pub title: String,
    pub status: RadarStatus,
    pub summary: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceGroup<'a> {
    pub id: WorkspaceId,
    pub title: &'a str,
    pub items: Vec<NavItem>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostGroup<'a> {
    pub id: HostId,
    pub title: &'a str,
    pub workspaces: Vec<WorkspaceGroup<'a>>,
}

impl<'a> Catalog<'a> {
    pub(super) fn session(&self, host: HostId, session: SessionId) -> Option<&'a SessionRecord> {
        if !self.hosts.iter().any(|(id, _)| *id == host) {
            return None;
        }
        let record = self.sessions.iter().find(|record| record.id == session)?;
        self.workspace(host, record.workspace)?;
        Some(record)
    }

    pub(super) fn workspace(&self, host: HostId, id: WorkspaceId) -> Option<&'a Workspace<'a>> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.host == host && workspace.id == id)
    }

    pub(super) fn process(&self, host: HostId, instance: ProcInstance) -> Option<&'a ProcRecord> {
        let record = self
            .procs
            .iter()
            .filter(|proc| proc.host == host && proc.id == instance.proc_id)
            .max_by_key(|proc| proc.instance_gen)?;
        self.session(host, record.session_id)?;
        (record.instance() == instance).then_some(record)
    }

    pub(super) fn current_procs(&self) -> BTreeMap<(HostId, ProcId), &'a ProcRecord> {
        let mut current = BTreeMap::<_, &ProcRecord>::new();
        for proc in self.procs {
            let record = current.entry((proc.host, proc.id)).or_insert(proc);
            if proc.instance_gen > record.instance_gen {
                *record = proc;
            }
        }
        current.retain(|_, proc| self.session(proc.host, proc.session_id).is_some());
        current
    }

    fn observation(&self, proc: &ProcRecord) -> Option<&'a TerminalPresentation> {
        if !matches!(proc.driver, DriverKind::Pty { .. }) || !live(proc) {
            return None;
        }
        self.terminal.get(&proc.instance()).filter(|value| {
            value.activity.target == proc.instance() && value.activity.session == proc.session_id
        })
    }

    pub(super) fn proc_cwd(&self, proc: &'a ProcRecord) -> Option<&'a str> {
        self.observation(proc)
            .and_then(|obs| obs.activity.metadata.cwd.as_deref())
            .and_then(nonempty)
            .or_else(|| nonempty(&proc.cwd_hint))
    }

    fn session_directories(
        &self,
        processes: impl Iterator<Item = &'a ProcRecord>,
    ) -> BTreeMap<SessionAddr, &'a str> {
        let mut directories = BTreeMap::<_, ((u64, ProcId), &str)>::new();
        for proc in processes.filter(|proc| {
            live(proc)
                && (matches!(proc.driver, DriverKind::Pty { .. }) || proc.driver.has_entries())
        }) {
            let Some(cwd) = self.proc_cwd(proc) else {
                continue;
            };
            let order = (proc.created_ms, proc.id);
            let entry = directories
                .entry(SessionAddr::new(proc.host, proc.session_id))
                .or_insert((order, cwd));
            if order < entry.0 {
                *entry = (order, cwd);
            }
        }
        directories
            .into_iter()
            .map(|(key, (_, cwd))| (key, cwd))
            .collect()
    }

    pub fn session_cwd(&self, host: HostId, session: SessionId) -> Option<&'a str> {
        let record = self.session(host, session)?;
        self.session_directories(
            self.current_procs()
                .into_values()
                .filter(|proc| proc.host == host && proc.session_id == session),
        )
        .get(&SessionAddr::new(host, session))
        .copied()
        .or_else(|| nonempty(self.workspace(host, record.workspace)?.cwd))
    }

    pub fn session_title(&self, host: HostId, session: SessionId) -> Option<&'a str> {
        let record = self.session(host, session)?;
        let workspace = self.workspace(host, record.workspace)?;
        Some(session_label(
            record,
            workspace,
            self.session_cwd(host, session),
        ))
    }

    pub(super) fn content(&self, proc: &'a ProcRecord) -> PaneContent {
        let kind = if matches!(proc.driver, DriverKind::Pty { .. }) {
            BlockKind::Terminal(proc.id)
        } else {
            BlockKind::Agent(proc.id)
        };
        PaneContent {
            block: BlockRef::for_kind(proc.session_id, &kind),
            kind,
            title: proc_title(proc).to_owned(),
            instance: Some(proc.instance()),
            cwd: self.proc_cwd(proc).map(str::to_owned),
        }
    }

    pub fn status(&self, proc: &ProcRecord) -> RadarStatus {
        self.status_and_note(proc).0
    }

    fn status_and_note<'b>(&'b self, proc: &'b ProcRecord) -> (RadarStatus, RadarNote<'b>) {
        effective_status(proc, self.observation(proc))
    }

    fn summary(&self, proc: &ProcRecord, radar: bool) -> String {
        let (status, note) = self.status_and_note(proc);
        let mut summary = note.render(status);
        if radar
            && matches!(proc.state, ProcState::Running | ProcState::Idle)
            && let Some(notice) = self
                .observation(proc)
                .and_then(|value| value.notice.as_deref())
        {
            let notice = bounded_summary(notice);
            if !notice.is_empty() && summary != notice {
                summary.push_str(" · ");
                summary.push_str(&notice);
                summary = bounded_summary(&summary);
            }
        }
        summary
    }

    #[cfg(unix)]
    pub(crate) fn activity(&self) -> Vec<NavItem> {
        use std::cmp::Reverse;

        let mut rows: Vec<_> = self
            .current_procs()
            .into_values()
            .map(|proc| (self.status(proc), proc))
            .filter(|(status, _)| *status != RadarStatus::Idle)
            .collect();
        rows.sort_by_key(|&(status, proc)| {
            (status, Reverse(proc.exited_ms.unwrap_or(proc.created_ms)))
        });
        let mut done = 0;
        rows.into_iter()
            .filter_map(|(status, proc)| {
                if status == RadarStatus::Done {
                    done += 1;
                    if done > 12 {
                        return None;
                    }
                }
                let host = self.hosts.iter().find(|(id, _)| *id == proc.host)?.1;
                let session = self.session_title(proc.host, proc.session_id)?;
                let title = format!("{} · {}", proc_title(proc), session);
                let summary = format!("{} · {host}", self.summary(proc, true));
                Some(NavItem {
                    target: NavTarget::Proc {
                        host: proc.host,
                        instance: proc.instance(),
                    },
                    session: proc.session_id,
                    title,
                    status,
                    summary,
                })
            })
            .collect()
    }

    #[cfg(unix)]
    pub(crate) fn session_badges(&self) -> BTreeMap<SessionAddr, (RadarStatus, u32)> {
        let mut badges = BTreeMap::new();
        for proc in self.current_procs().into_values() {
            let addr = SessionAddr::new(proc.host, proc.session_id);
            let badge = badges.entry(addr).or_insert((RadarStatus::Idle, 0));
            badge.0 = badge.0.min(self.status(proc));
            badge.1 += 1;
        }
        badges
    }

    pub fn radar_counts(&self) -> RadarCounts {
        let mut counts = RadarCounts::default();
        for proc in self.current_procs().values() {
            *match self.status(proc) {
                RadarStatus::Blocked => &mut counts.blocked,
                RadarStatus::Error => &mut counts.error,
                RadarStatus::Working => &mut counts.working,
                RadarStatus::Done => &mut counts.done,
                RadarStatus::Idle => &mut counts.idle,
            } += 1;
        }
        counts
    }
}

#[derive(Clone, Copy)]
enum RadarNote<'a> {
    Text(&'a str),
    Progress(&'static str, Option<u8>),
    Exit(i32),
}

impl RadarNote<'_> {
    fn render(self, status: RadarStatus) -> String {
        match self {
            Self::Text(text) => {
                let summary = bounded_summary(text);
                if summary.is_empty() {
                    status.label().into()
                } else {
                    summary
                }
            }
            Self::Progress(label, Some(percent)) if percent <= 100 => {
                format!("{label} · {percent}%")
            }
            Self::Progress(label, _) => label.into(),
            Self::Exit(code) => format!("Command exited with status {code}"),
        }
    }
}

pub(crate) fn bounded_summary(value: &str) -> String {
    let text: String = value
        .split_whitespace()
        .flat_map(|word| word.chars().filter(|ch| !ch.is_control()).chain([' ']))
        .take(96)
        .collect();
    text.trim_end().to_owned()
}

fn proc_state(state: &ProcState) -> (RadarStatus, RadarNote<'_>) {
    let (status, note) = match state {
        ProcState::Blocked { summary, .. } | ProcState::NeedsHandoff { reason: summary } => {
            (RadarStatus::Blocked, summary.as_str())
        }
        ProcState::Failed { reason } => (RadarStatus::Error, reason.as_str()),
        ProcState::Exited { code: Some(0) } => (RadarStatus::Done, "Exited successfully"),
        ProcState::Exited { .. } => (RadarStatus::Error, "Process exited"),
        ProcState::Lost => (RadarStatus::Error, "Process lost"),
        ProcState::Unknown => (RadarStatus::Error, "Outcome unknown"),
        ProcState::Starting => (RadarStatus::Working, "Starting"),
        ProcState::Running => (RadarStatus::Working, ""),
        ProcState::Idle => (RadarStatus::Idle, ""),
    };
    (status, RadarNote::Text(note))
}

fn effective_status<'a>(
    proc: &'a ProcRecord,
    terminal: Option<&'a TerminalPresentation>,
) -> (RadarStatus, RadarNote<'a>) {
    let kernel = proc_state(&proc.state);
    if matches!(proc.state, ProcState::Running | ProcState::Idle) {
        terminal
            .and_then(|value| terminal_status(&value.activity))
            .unwrap_or(kernel)
    } else {
        kernel
    }
}

#[cfg(unix)]
pub(crate) fn terminal_radar_status(
    proc: &ProcRecord,
    terminal: Option<&TerminalPresentation>,
) -> RadarStatus {
    effective_status(proc, terminal).0
}

fn terminal_status(activity: &TerminalActivity) -> Option<(RadarStatus, RadarNote<'_>)> {
    if let Some(status) = &activity.metadata.status {
        return Some((
            match status.state {
                TerminalProgramState::Blocked => RadarStatus::Blocked,
                TerminalProgramState::Error => RadarStatus::Error,
                TerminalProgramState::Working => RadarStatus::Working,
                TerminalProgramState::Done => RadarStatus::Done,
                TerminalProgramState::Idle => RadarStatus::Idle,
            },
            RadarNote::Text(&status.summary),
        ));
    }
    if let Some(progress) = activity.metadata.progress {
        let (status, label) = match progress.state {
            TerminalProgressState::Normal => (RadarStatus::Working, "Terminal progress"),
            TerminalProgressState::Indeterminate => (RadarStatus::Working, "Terminal progress"),
            TerminalProgressState::Error => (RadarStatus::Error, "Terminal progress failed"),
            TerminalProgressState::Paused => (RadarStatus::Blocked, "Terminal progress paused"),
            TerminalProgressState::Clear => return boundary_status(activity.boundary),
        };
        let percent = if progress.state == TerminalProgressState::Indeterminate {
            None
        } else {
            progress.percent
        };
        return Some((status, RadarNote::Progress(label, percent)));
    }
    boundary_status(activity.boundary)
}

fn boundary_status(
    boundary: Option<TerminalShellBoundary>,
) -> Option<(RadarStatus, RadarNote<'static>)> {
    Some(match boundary? {
        TerminalShellBoundary::PromptStart | TerminalShellBoundary::CommandStart => {
            (RadarStatus::Idle, RadarNote::Text("Shell prompt"))
        }
        TerminalShellBoundary::CommandExecuted => {
            (RadarStatus::Working, RadarNote::Text("Command running"))
        }
        TerminalShellBoundary::CommandFinished { exit_code: Some(0) } => {
            (RadarStatus::Done, RadarNote::Text("Command completed"))
        }
        TerminalShellBoundary::CommandFinished {
            exit_code: Some(code),
        } => (RadarStatus::Error, RadarNote::Exit(code)),
        TerminalShellBoundary::CommandFinished { exit_code: None } => {
            (RadarStatus::Done, RadarNote::Text("Command finished"))
        }
    })
}

pub(super) fn live(proc: &ProcRecord) -> bool {
    !proc.state.is_terminal() && !matches!(proc.state, ProcState::Unknown)
}

fn session_label<'a>(
    session: &'a SessionRecord,
    workspace: &Workspace<'a>,
    cwd: Option<&'a str>,
) -> &'a str {
    if let Some(title) = nonempty(&session.title).filter(|title| *title != "Untitled session") {
        return title;
    }
    let Some(cwd) = cwd.or_else(|| nonempty(workspace.cwd)) else {
        return workspace.title;
    };
    let trimmed = cwd.trim_end_matches(['/', '\\']);
    nonempty(trimmed.rsplit(['/', '\\']).next().unwrap_or("")).unwrap_or(cwd)
}

fn proc_title(proc: &ProcRecord) -> &str {
    proc.name
        .as_deref()
        .and_then(nonempty)
        .unwrap_or(&proc.display_ref)
}

/// Compare two published views of the same catalog. An initial load has no baseline,
/// and a repeated or out-of-order publication cannot generate another alert.
pub fn radar_notifications(
    previous: Option<Catalog<'_>>,
    current: Catalog<'_>,
    focused: Option<(HostId, ProcInstance)>,
) -> Vec<HostEffect> {
    let Some(previous) = previous.filter(|snapshot| snapshot.sequence < current.sequence) else {
        return Vec::new();
    };
    let previous_procs = previous.current_procs();
    current
        .current_procs()
        .into_iter()
        .filter_map(|(key, proc)| {
            let instance = proc.instance();
            let status = current.status(proc);
            if status == RadarStatus::Idle || focused == Some((proc.host, instance)) {
                return None;
            }
            if previous_procs.get(&key).is_some_and(|old| {
                old.instance_gen > proc.instance_gen
                    || (old.instance() == instance && previous.status(old) == status)
            }) {
                return None;
            }
            Some(HostEffect::Notify {
                host: proc.host,
                instance,
                status,
                summary: status.label().into(),
            })
        })
        .collect()
}

impl WindowState {
    /// One row per visible tab and per unmounted Proc. Filters prune only empty groups.
    pub fn navigation<'a>(&self, catalog: Catalog<'a>, filter: &RadarFilter) -> Vec<HostGroup<'a>> {
        let radar = matches!(
            self.chrome(),
            ChromeMode::Sidebar {
                radar_only: true,
                ..
            }
        ) || self.overlay() == Some(Overlay::Radar);
        let all_tabs = self.overlay() == Some(Overlay::AllTabs);
        let words: Vec<_> = filter
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        let processes = catalog.current_procs();
        let directories = if words.is_empty() {
            BTreeMap::new()
        } else {
            catalog.session_directories(processes.values().copied())
        };
        let represented: BTreeSet<_> =
            self.layouts()
                .iter()
                .flat_map(|tab| {
                    tab.tree.panes().into_iter().filter_map(move |pane| {
                        Some((tab.host, tab.session, pane.content.instance?))
                    })
                })
                .collect();
        let mut groups = BTreeMap::<(HostId, WorkspaceId), Vec<NavItem>>::new();
        for tab in self.layouts() {
            let Some(session) = catalog.session(tab.host, tab.session) else {
                continue;
            };
            let workspace = catalog
                .workspace(tab.host, session.workspace)
                .expect("resolved workspace");
            let session_title = session_label(
                session,
                workspace,
                directories
                    .get(&SessionAddr::new(tab.host, tab.session))
                    .copied(),
            );
            let title = tab.title.as_deref().unwrap_or(&tab.focused().content.title);
            let mut attention = None;
            for pane in tab.tree.panes() {
                let proc = pane.content.instance.and_then(|instance| {
                    processes
                        .get(&(tab.host, instance.proc_id))
                        .copied()
                        .filter(|proc| {
                            proc.instance() == instance && proc.session_id == tab.session
                        })
                });
                let status = proc.map_or(RadarStatus::Idle, |proc| catalog.status(proc));
                let summary = proc.map_or_else(
                    || status.label().into(),
                    |proc| catalog.summary(proc, radar),
                );
                let labels = [
                    workspace.title,
                    session_title,
                    title,
                    &pane.content.title,
                    &summary,
                    catalog
                        .hosts
                        .iter()
                        .find(|(id, _)| *id == tab.host)
                        .map_or("", |(_, label)| label),
                    proc.map_or("", |proc| &proc.display_ref),
                ];
                if matches_filter(radar, filter, status, &words, &labels)
                    && attention
                        .as_ref()
                        .is_none_or(|(strongest, _, _)| status < *strongest)
                {
                    attention = Some((status, summary, pane.id));
                }
            }
            if let Some((status, summary, pane)) = attention {
                groups
                    .entry((tab.host, session.workspace))
                    .or_default()
                    .push(NavItem {
                        target: NavTarget::Session {
                            session: tab.session,
                            pane: if radar { pane } else { tab.focused().id },
                        },
                        session: tab.session,
                        title: title.into(),
                        status,
                        summary,
                    });
            }
        }
        if !all_tabs {
            for proc in processes.values() {
                let instance = proc.instance();
                if represented.contains(&(proc.host, proc.session_id, instance)) {
                    continue;
                }
                let session = catalog
                    .session(proc.host, proc.session_id)
                    .expect("authorized process");
                let workspace = catalog
                    .workspace(proc.host, session.workspace)
                    .expect("resolved workspace");
                let status = catalog.status(proc);
                let summary = catalog.summary(proc, radar);
                let title = proc_title(proc);
                let labels = [
                    workspace.title,
                    session_label(
                        session,
                        workspace,
                        directories
                            .get(&SessionAddr::new(proc.host, proc.session_id))
                            .copied(),
                    ),
                    title,
                    &proc.display_ref,
                    &summary,
                    catalog
                        .hosts
                        .iter()
                        .find(|(id, _)| *id == proc.host)
                        .map_or("", |(_, label)| label),
                ];
                if matches_filter(radar, filter, status, &words, &labels) {
                    groups
                        .entry((proc.host, workspace.id))
                        .or_default()
                        .push(NavItem {
                            target: NavTarget::Proc {
                                host: proc.host,
                                instance,
                            },
                            session: proc.session_id,
                            title: title.into(),
                            status,
                            summary,
                        });
                }
            }
        }
        let prune_empty = radar || all_tabs || !words.is_empty();
        catalog
            .hosts
            .iter()
            .filter_map(|&(id, title)| {
                let workspaces: Vec<_> = catalog
                    .workspaces
                    .iter()
                    .filter(|workspace| workspace.host == id)
                    .filter_map(|workspace| {
                        let items = groups.remove(&(id, workspace.id)).unwrap_or_default();
                        (!prune_empty || !items.is_empty()).then_some(WorkspaceGroup {
                            id: workspace.id,
                            title: workspace.title,
                            items,
                        })
                    })
                    .collect();
                (!prune_empty || !workspaces.is_empty()).then_some(HostGroup {
                    id,
                    title,
                    workspaces,
                })
            })
            .collect()
    }
}

fn matches_filter(
    radar: bool,
    filter: &RadarFilter,
    status: RadarStatus,
    words: &[String],
    labels: &[&str],
) -> bool {
    if radar
        && (status == RadarStatus::Idle
            || (!filter.statuses.is_empty() && !filter.statuses.contains(&status)))
    {
        return false;
    }
    if words.is_empty() {
        return true;
    }
    let labels = labels.join(" ").to_lowercase();
    words.iter().all(|word| labels.contains(word))
}
