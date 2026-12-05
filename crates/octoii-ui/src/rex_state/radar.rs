use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use octoii_core::proc_kernel::{
    BlockKind, BlockRef, DriverKind, HostId, ProcRecord, ProcState, WorkspaceId,
};

use super::{
    ActivateTarget, CommandError, PaneContent, PaneTarget, ProcTarget, SessionKey, TabTarget,
    WindowId, WorkbenchModel, nonempty,
};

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
    pub fn active(self) -> bool {
        self != Self::Idle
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

/// The semantic values delivered by the host's OSC 7501 decoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OscStatus {
    Blocked,
    Error,
    Working,
    Done,
    Idle,
    Clear,
}

impl FromStr for OscStatus {
    type Err = CommandError;

    fn from_str(token: &str) -> Result<Self, Self::Err> {
        match token {
            "blocked" => Ok(Self::Blocked),
            "error" => Ok(Self::Error),
            "working" => Ok(Self::Working),
            "done" => Ok(Self::Done),
            "idle" => Ok(Self::Idle),
            "clear" => Ok(Self::Clear),
            _ => Err(CommandError::UnknownTarget),
        }
    }
}

impl OscStatus {
    fn radar(self) -> Option<RadarStatus> {
        Some(match self {
            Self::Blocked => RadarStatus::Blocked,
            Self::Error => RadarStatus::Error,
            Self::Working => RadarStatus::Working,
            Self::Done => RadarStatus::Done,
            Self::Idle => RadarStatus::Idle,
            Self::Clear => return None,
        })
    }
}

/// Snapshot loads are silent. Live events can produce background edges.
/// Sequences are monotonic within each exact Proc instance and input source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    Snapshot(u64),
    Live(u64),
}

impl Observation {
    fn sequence(self) -> u64 {
        match self {
            Self::Snapshot(seq) | Self::Live(seq) => seq,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalObservation {
    pub order: Observation,
    pub status: Option<OscStatus>,
    pub summary: String,
    /// A decoded working directory, for example from OSC 7.
    pub cwd: Option<String>,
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
pub struct RadarEdge {
    pub target: ProcTarget,
    pub before: Option<RadarStatus>,
    pub after: RadarStatus,
    pub summary: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NavigationItem {
    pub title: String,
    pub status: RadarStatus,
    pub summary: String,
    pub target: ActivateTarget,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TabGroup {
    pub target: TabTarget,
    pub title: String,
    pub status: RadarStatus,
    pub summary: String,
    pub items: Vec<NavigationItem>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionGroup {
    pub target: SessionKey,
    pub title: String,
    pub tabs: Vec<TabGroup>,
    pub background: Vec<NavigationItem>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceGroup {
    pub id: WorkspaceId,
    pub title: String,
    pub sessions: Vec<SessionGroup>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostGroup {
    pub id: HostId,
    pub title: String,
    pub workspaces: Vec<WorkspaceGroup>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Navigation {
    pub hosts: Vec<HostGroup>,
    pub counts: RadarCounts,
}

pub(super) struct ObservedProc {
    pub(super) target: ProcTarget,
    pub(super) alias: Option<String>,
    pub(super) handle: String,
    pub(super) block: BlockRef,
    pub(super) started_at: u64,
    state: ProcState,
    driver: DriverKind,
    cwd: String,
    sequence: u64,
    terminal: TerminalState,
}

#[derive(Default)]
struct TerminalState {
    sequence: Option<u64>,
    status: Option<(RadarStatus, String)>,
    cwd: Option<String>,
}

impl ObservedProc {
    fn from_record(record: &ProcRecord, observation: Observation, terminal: TerminalState) -> Self {
        let target = ProcTarget {
            session: SessionKey {
                host: record.host,
                session: record.session_id,
            },
            instance: record.instance(),
        };
        let block = BlockRef::for_kind(record.session_id, &block_kind(record.id, &record.driver));
        Self {
            target,
            alias: record.alias.clone(),
            handle: record.display_ref.clone(),
            block,
            started_at: record.created_ms,
            state: record.state.clone(),
            driver: record.driver.clone(),
            cwd: record.cwd_hint.clone(),
            sequence: observation.sequence(),
            terminal,
        }
    }

    fn title(&self) -> &str {
        self.alias
            .as_deref()
            .and_then(nonempty)
            .unwrap_or(&self.handle)
    }

    pub(super) fn cwd(&self) -> Option<&str> {
        self.terminal.cwd.as_deref().or_else(|| nonempty(&self.cwd))
    }

    pub(super) fn is_live(&self) -> bool {
        !matches!(
            self.state,
            ProcState::Exited { .. }
                | ProcState::Failed { .. }
                | ProcState::Lost
                | ProcState::Unknown
        )
    }

    pub(super) fn follows_directory(&self) -> bool {
        self.is_live()
            && (matches!(self.driver, DriverKind::Pty { .. }) || self.driver.has_entries())
    }

    pub(super) fn content(&self) -> PaneContent {
        PaneContent {
            block: self.block,
            kind: block_kind(self.target.instance.proc_id, &self.driver),
            title: self.title().into(),
            instance: Some(self.target.instance),
            cwd: self.cwd().map(str::to_owned),
        }
    }

    fn status(&self) -> RadarStatus {
        self.status_and_note().0
    }

    fn status_and_note(&self) -> (RadarStatus, &str) {
        match &self.state {
            ProcState::Blocked { summary, .. } | ProcState::NeedsHandoff { reason: summary } => {
                (RadarStatus::Blocked, summary)
            }
            ProcState::Failed { reason } => (RadarStatus::Error, reason),
            ProcState::Exited { code: Some(0) } => (RadarStatus::Done, "Exited successfully"),
            ProcState::Exited { .. } => (RadarStatus::Error, "Process exited"),
            ProcState::Lost => (RadarStatus::Error, "Process lost"),
            ProcState::Unknown => (RadarStatus::Error, "Outcome unknown"),
            ProcState::Starting => (RadarStatus::Working, "Starting"),
            ProcState::Running | ProcState::Idle => self
                .terminal
                .status
                .as_ref()
                .map(|(status, note)| (*status, note.as_str()))
                .unwrap_or_else(|| {
                    if self.state == ProcState::Idle {
                        (RadarStatus::Idle, "")
                    } else {
                        (RadarStatus::Working, "")
                    }
                }),
        }
    }

    fn summary(&self) -> String {
        let (status, note) = self.status_and_note();
        let line = short_line(note);
        nonempty(&line).map_or_else(|| status.label().into(), str::to_owned)
    }
}

fn block_kind(id: octoii_core::proc_kernel::ProcId, driver: &DriverKind) -> BlockKind {
    if matches!(driver, DriverKind::Pty { .. }) {
        BlockKind::Terminal(id)
    } else {
        BlockKind::Agent(id)
    }
}

fn short_line(note: &str) -> String {
    note.split_whitespace()
        .flat_map(|word| word.chars().chain([' ']))
        .filter(|ch| !ch.is_control())
        .take(96)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

impl WorkbenchModel {
    pub(super) fn process(&self, target: ProcTarget) -> Option<&ObservedProc> {
        self.procs
            .get(&(target.session, target.instance.proc_id))
            .filter(|proc| proc.target.instance == target.instance)
    }

    pub fn observe_proc(
        &mut self,
        record: &ProcRecord,
        order: Observation,
    ) -> Result<Option<RadarEdge>, CommandError> {
        let session = SessionKey {
            host: record.host,
            session: record.session_id,
        };
        if !self.sessions.contains_key(&session) {
            return Err(CommandError::UnknownTarget);
        }
        let key = (session, record.id);
        let previous = self.procs.get(&key);
        if previous.is_some_and(|proc| {
            proc.target.instance.instance_gen > record.instance_gen
                || (proc.target.instance.instance_gen == record.instance_gen
                    && proc.sequence >= order.sequence())
        }) {
            return Ok(None);
        }
        let before = previous
            .filter(|proc| proc.target.instance == record.instance())
            .map(ObservedProc::status);
        let terminal = if before.is_some() {
            let proc = self
                .procs
                .get_mut(&key)
                .expect("previous observation exists");
            if record.driver == proc.driver && matches!(record.driver, DriverKind::Pty { .. }) {
                std::mem::take(&mut proc.terminal)
            } else {
                TerminalState::default()
            }
        } else {
            TerminalState::default()
        };
        self.procs
            .insert(key, ObservedProc::from_record(record, order, terminal));
        Ok(self.edge(order, before, &self.procs[&key]))
    }

    pub fn observe_terminal(
        &mut self,
        target: ProcTarget,
        update: TerminalObservation,
    ) -> Option<RadarEdge> {
        let key = (target.session, target.instance.proc_id);
        let proc = self.procs.get_mut(&key)?;
        if proc.target != target
            || !proc.is_live()
            || !matches!(proc.driver, DriverKind::Pty { .. })
            || proc
                .terminal
                .sequence
                .is_some_and(|sequence| sequence >= update.order.sequence())
        {
            return None;
        }
        let before = proc.status();
        proc.terminal.sequence = Some(update.order.sequence());
        if let Some(status) = update.status {
            proc.terminal.status = status
                .radar()
                .map(|status| (status, short_line(&update.summary)));
        }
        if let Some(cwd) = update.cwd {
            proc.terminal.cwd = nonempty(&cwd).map(str::to_owned);
        }
        self.edge(update.order, Some(before), &self.procs[&key])
    }

    fn edge(
        &self,
        order: Observation,
        before: Option<RadarStatus>,
        proc: &ObservedProc,
    ) -> Option<RadarEdge> {
        let after = proc.status();
        if !matches!(order, Observation::Live(_)) || !after.active() || before == Some(after) {
            return None;
        }
        let foreground = self.foreground.and_then(|id| self.windows.get(&id));
        if foreground.is_some_and(|window| {
            window.selection == Some(proc.target.session)
                && window
                    .focused()
                    .is_some_and(|pane| pane.content.instance == Some(proc.target.instance))
        }) {
            return None;
        }
        Some(RadarEdge {
            target: proc.target,
            before,
            after,
            summary: proc.summary(),
        })
    }

    pub(super) fn session_procs(&self, key: SessionKey) -> impl Iterator<Item = &ObservedProc> {
        use octoii_core::proc_kernel::ProcId;
        self.procs
            .range((key, ProcId([0; 16]))..=(key, ProcId([u8::MAX; 16])))
            .map(|(_, proc)| proc)
    }

    /// Independent of window layout, active filters and duplicate views of the same Proc.
    pub fn radar_counts(&self) -> RadarCounts {
        let mut counts = RadarCounts::default();
        for proc in self.procs.values() {
            *match proc.status() {
                RadarStatus::Blocked => &mut counts.blocked,
                RadarStatus::Error => &mut counts.error,
                RadarStatus::Working => &mut counts.working,
                RadarStatus::Done => &mut counts.done,
                RadarStatus::Idle => &mut counts.idle,
            } += 1;
        }
        counts
    }

    pub fn navigation(&self, window: WindowId) -> Result<Navigation, CommandError> {
        let window = self.window(window)?;
        let radar = window.nav.radar_active.then_some(&window.filter);
        Ok(self.project(
            window,
            radar,
            radar.map_or("", |filter| &filter.query),
            true,
        ))
    }

    /// The overview searches every tab in the window's catalog regardless of Radar filters.
    pub fn tabs_overview(&self, window: WindowId, query: &str) -> Result<Navigation, CommandError> {
        Ok(self.project(self.window(window)?, None, query, false))
    }

    fn project(
        &self,
        window: &super::WindowState,
        radar: Option<&RadarFilter>,
        query: &str,
        workers: bool,
    ) -> Navigation {
        let words: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut groups = BTreeMap::<HostId, BTreeMap<WorkspaceId, Vec<SessionGroup>>>::new();
        if radar.is_none() && words.is_empty() {
            for &host in self.hosts.keys() {
                groups.entry(host).or_default();
            }
            for &(host, workspace) in self.workspaces.keys() {
                groups
                    .entry(host)
                    .or_default()
                    .entry(workspace)
                    .or_default();
            }
        }
        for (&key, session) in &self.sessions {
            let title = self.session_title(key).expect("registered session");
            let host = &self.hosts[&key.host];
            let workspace = &self.workspaces[&(key.host, session.workspace)].title;
            let mut group = SessionGroup {
                target: key,
                title,
                tabs: Vec::new(),
                background: Vec::new(),
            };
            let preferred = window.preferred_proc_panes(key);
            for tab in window.tabs(key) {
                let target = TabTarget {
                    session: key,
                    tab: tab.id,
                };
                let panes = tab.tree.panes();
                let title = tab
                    .title
                    .clone()
                    .unwrap_or_else(|| panes[0].content.title.clone());
                let mut items = Vec::new();
                for pane in panes {
                    let address = PaneTarget {
                        tab: target,
                        pane: pane.id,
                    };
                    let proc = pane.content.instance.and_then(|instance| {
                        self.process(ProcTarget {
                            session: key,
                            instance,
                        })
                    });
                    if radar.is_some()
                        && proc.is_some_and(|proc| {
                            preferred.get(&proc.target.instance) != Some(&address)
                        })
                    {
                        continue;
                    }
                    let status = proc.map_or(RadarStatus::Idle, ObservedProc::status);
                    let summary = proc.map_or_else(|| status.label().into(), ObservedProc::summary);
                    let labels: [&str; 8] = [
                        host,
                        workspace,
                        &group.title,
                        &title,
                        &pane.content.title,
                        &summary,
                        status.label(),
                        proc.map_or("", |p| p.handle.as_str()),
                    ];
                    if matches_filter(radar, status, &words, &labels) {
                        items.push(NavigationItem {
                            title: pane.content.title.clone(),
                            status,
                            summary,
                            target: ActivateTarget::Pane(address),
                        });
                    }
                }
                if !items.is_empty() {
                    let strongest = items
                        .iter()
                        .min_by_key(|item| item.status)
                        .expect("nonempty tab");
                    group.tabs.push(TabGroup {
                        target,
                        title,
                        status: strongest.status,
                        summary: strongest.summary.clone(),
                        items,
                    });
                }
            }
            if workers {
                for proc in self.session_procs(key) {
                    if preferred.contains_key(&proc.target.instance) {
                        continue;
                    }
                    let status = proc.status();
                    let summary = proc.summary();
                    let labels = [
                        host,
                        workspace,
                        &group.title,
                        proc.title(),
                        &summary,
                        status.label(),
                        &proc.handle,
                    ];
                    if matches_filter(radar, status, &words, &labels) {
                        group.background.push(NavigationItem {
                            title: proc.title().into(),
                            status,
                            summary,
                            target: ActivateTarget::Proc(proc.target),
                        });
                    }
                }
            }
            let matches_session =
                radar.is_none() && contains_words(&words, &[host, workspace, &group.title]);
            if matches_session || !group.tabs.is_empty() || !group.background.is_empty() {
                groups
                    .entry(key.host)
                    .or_default()
                    .entry(session.workspace)
                    .or_default()
                    .push(group);
            }
        }
        let hosts = groups
            .into_iter()
            .map(|(id, workspaces)| HostGroup {
                id,
                title: self.hosts[&id].clone(),
                workspaces: workspaces
                    .into_iter()
                    .map(|(workspace, sessions)| WorkspaceGroup {
                        id: workspace,
                        title: self.workspaces[&(id, workspace)].title.clone(),
                        sessions,
                    })
                    .collect(),
            })
            .collect();
        Navigation {
            hosts,
            counts: self.radar_counts(),
        }
    }
}

fn matches_filter(
    radar: Option<&RadarFilter>,
    status: RadarStatus,
    words: &[String],
    labels: &[&str],
) -> bool {
    radar.is_none_or(|filter| {
        status.active() && (filter.statuses.is_empty() || filter.statuses.contains(&status))
    }) && contains_words(words, labels)
}

fn contains_words(words: &[String], labels: &[&str]) -> bool {
    if words.is_empty() {
        return true;
    }
    let labels: Vec<_> = labels.iter().map(|label| label.to_lowercase()).collect();
    words
        .iter()
        .all(|word| labels.iter().any(|label| label.contains(word)))
}
