use std::{cmp::Reverse, collections::BTreeMap};

use octoii_core::catalog::{ThreadStatus, ThreadSummary};
use octoii_ui_core::bridge::Attention;

use crate::bridge::thread_title_text;

use super::super::{Pins, ProjectFilter};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(in crate::sidebar) enum Section {
    NeedsYou,
    Pinned,
    Recent,
}

impl Section {
    pub fn label(self) -> &'static str {
        match self {
            Self::NeedsYou => "Needs You",
            Self::Pinned => "Pinned",
            Self::Recent => "Recent",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs-you",
            Self::Pinned => "pinned",
            Self::Recent => "recent",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum RunStatus {
    Waiting,
    Running,
    Failed,
    #[default]
    Quiet,
}

impl RunStatus {
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Waiting | Self::Failed)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Waiting => "Needs You",
            Self::Running => "Running",
            Self::Failed => "Failed",
            Self::Quiet => "Settled",
        }
    }

    pub fn working(self) -> bool {
        matches!(self, Self::Waiting | Self::Running)
    }

    fn merge(durable: ThreadStatus, observed: Option<Self>) -> Self {
        match (Attention::derive(Some(durable), None), observed) {
            (_, Some(Self::Waiting)) | (Attention::NeedsYou, None) => Self::Waiting,
            (Attention::Running, _) | (_, Some(Self::Running)) => Self::Running,
            (_, Some(Self::Failed)) => Self::Failed,
            _ if durable == ThreadStatus::Failed => Self::Failed,
            _ => Self::Quiet,
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(in crate::sidebar) enum RowKey {
    Thread(String),
    Section(Section),
    Empty,
}

impl RowKey {
    pub fn test_id(&self) -> String {
        match self {
            Self::Thread(id) => format!("sidebar-thread-{id}"),
            Self::Section(section) => format!("sidebar-section-{}", section.id()),
            Self::Empty => "sidebar-empty".into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Metadata {
    pub workspace: Option<String>,
    pub parent_title: Option<String>,
    pub stats: Vec<String>,
}

impl Metadata {
    pub fn visible(&self) -> bool {
        self.workspace.is_some() || self.parent_title.is_some() || !self.stats.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SidebarRow {
    Thread {
        status: RunStatus,
        section: Section,
        metadata: Metadata,
    },
    Section,
    Empty,
}

pub(super) struct Projection<'a> {
    pub query: &'a str,
    pub filter: &'a ProjectFilter,
    pub active: bool,
    pub selected: Option<&'a str>,
    pub pins: &'a Pins,
    pub workspaces: &'a BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SidebarSummary {
    pub id: String,
    pub workspace_id: Option<String>,
    pub lineage: octoii_core::schema::ThreadLineage,
    title: String,
    status: ThreadStatus,
    archived: bool,
    pub updated: (u64, u32, u32),
}

impl SidebarSummary {
    pub fn from(summary: &ThreadSummary) -> Self {
        let updated = summary.updated_hlc;
        Self {
            id: summary.id.clone(),
            title: thread_title_text(Some(summary)).into(),
            workspace_id: summary.workspace_id.clone(),
            lineage: summary.lineage.clone(),
            status: summary.status,
            archived: summary.archived,
            updated: (updated.physical_ms, updated.logical, updated.node_id),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::sidebar) struct Activity {
    pub waiting: usize,
    pub running: bool,
}

pub(super) fn activity<'a>(
    threads: impl Iterator<Item = (&'a SidebarSummary, Option<RunStatus>)>,
) -> Activity {
    let mut activity = Activity::default();
    for (thread, observed) in threads {
        match RunStatus::merge(thread.status, observed) {
            RunStatus::Waiting => activity.waiting += 1,
            RunStatus::Failed if !thread.archived => activity.waiting += 1,
            RunStatus::Running => activity.running = true,
            _ => {}
        }
    }
    activity
}

pub(super) fn project_sidebar<'a>(
    summaries: impl IntoIterator<Item = (&'a SidebarSummary, Option<RunStatus>, &'a [String])>,
    projection: &Projection<'_>,
) -> Vec<(RowKey, SidebarRow)> {
    let query = projection.query.trim().to_lowercase();
    let entries = summaries.into_iter().collect::<Vec<_>>();
    let titles: BTreeMap<&str, &str> = entries
        .iter()
        .map(|(summary, _, _)| (summary.id.as_str(), summary.title.as_str()))
        .collect();
    let mut needs_you = Vec::new();
    let mut pinned = Vec::new();
    let mut recent = Vec::new();
    for (summary, observed, stats) in entries {
        let status = RunStatus::merge(summary.status, observed);
        let is_subagent = summary.lineage.is_subagent();
        if is_subagent && status != RunStatus::Waiting {
            continue;
        }
        if projection.active && status == RunStatus::Quiet {
            continue;
        }
        if summary.archived
            && !status.working()
            && query.is_empty()
            && projection.selected != Some(summary.id.as_str())
        {
            continue;
        }
        let workspace = summary.workspace_id.as_deref();
        if !projection.filter.matches(workspace) {
            continue;
        }
        let workspace_name = workspace.map_or("Personal", |id| {
            projection.workspaces.get(id).map_or(id, String::as_str)
        });
        if !query.is_empty()
            && !summary.title.to_lowercase().contains(&query)
            && !workspace_name.to_lowercase().contains(&query)
        {
            continue;
        }
        let show_workspace = !is_subagent
            && workspace.is_some()
            && *projection.filter == ProjectFilter::All
            && !projection.workspaces.is_empty();
        let parent_title = summary
            .lineage
            .subagent_parent()
            .map(|parent| titles.get(parent).copied().unwrap_or("Parent").to_owned());
        let metadata = Metadata {
            workspace: workspace.filter(|_| show_workspace).map(str::to_owned),
            parent_title,
            stats: stats
                .iter()
                .take(if show_workspace { 2 } else { 3 })
                .cloned()
                .collect(),
        };
        let entry = (summary, status, metadata);
        if status.needs_attention() {
            needs_you.push(entry);
        } else if projection.pins.contains(&summary.id) && !summary.archived {
            pinned.push(entry);
        } else {
            recent.push(entry);
        }
    }
    needs_you.sort_unstable_by_key(|(summary, _, _)| (Reverse(summary.updated), &summary.id));
    pinned.sort_unstable_by_key(|(summary, _, _)| {
        (
            projection.pins.rank(&summary.id).unwrap_or(usize::MAX),
            Reverse(summary.updated),
            &summary.id,
        )
    });
    recent.sort_unstable_by_key(|(summary, _, _)| (Reverse(summary.updated), &summary.id));
    let sections = [
        (Section::NeedsYou, needs_you),
        (Section::Pinned, pinned),
        (Section::Recent, recent),
    ];
    let headings = sections
        .iter()
        .filter(|(_, entries)| !entries.is_empty())
        .count()
        > 1;
    let mut rows = Vec::new();
    for (section, entries) in sections {
        if entries.is_empty() {
            continue;
        }
        if headings || section != Section::Recent {
            rows.push((RowKey::Section(section), SidebarRow::Section));
        }
        rows.extend(entries.into_iter().map(|(summary, status, metadata)| {
            (
                RowKey::Thread(summary.id.clone()),
                SidebarRow::Thread {
                    status,
                    section,
                    metadata,
                },
            )
        }));
    }
    if rows.is_empty() {
        rows.push((RowKey::Empty, SidebarRow::Empty));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str, status: ThreadStatus, updated: u64) -> SidebarSummary {
        SidebarSummary {
            id: id.into(),
            title: id.into(),
            workspace_id: None,
            lineage: octoii_core::schema::ThreadLineage::Root,
            status,
            archived: false,
            updated: (updated, 0, 0),
        }
    }

    #[test]
    fn flat_sections_preserve_waiting_fallback_and_order_pins() {
        assert_eq!(
            RunStatus::merge(ThreadStatus::Failed, None),
            RunStatus::Failed
        );
        let waiting = thread("waiting", ThreadStatus::WaitingApproval, 1);
        let resumed = thread("resumed", ThreadStatus::WaitingApproval, 10);
        let pinned = thread("pinned", ThreadStatus::Idle, 7);
        let other = thread("other", ThreadStatus::Idle, 8);
        let mut pins = Pins::default();
        pins.toggle("pinned");
        pins.toggle("other");
        let mut projection = Projection {
            query: "",
            filter: &ProjectFilter::All,
            active: false,
            selected: None,
            pins: &pins,
            workspaces: &BTreeMap::new(),
        };
        let entries = [
            (&waiting, None, &[][..]),
            (&resumed, Some(RunStatus::Running), &[]),
            (&pinned, None, &[]),
            (&other, None, &[]),
        ];
        assert_eq!(
            project_sidebar(entries, &projection)
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>(),
            [
                RowKey::Section(Section::NeedsYou),
                RowKey::Thread("waiting".into()),
                RowKey::Section(Section::Pinned),
                RowKey::Thread("other".into()),
                RowKey::Thread("pinned".into()),
                RowKey::Section(Section::Recent),
                RowKey::Thread("resumed".into())
            ],
        );
        let mut manual = pins.clone();
        manual.order = vec!["pinned".into(), "other".into()];
        projection.pins = &manual;
        assert_eq!(
            project_sidebar(entries, &projection)[3].0,
            RowKey::Thread("pinned".into())
        );
    }

    #[test]
    fn searching_for_a_project_reveals_its_archived_threads() {
        let mut archive = thread("Retrospective", ThreadStatus::Idle, 1);
        archive.archived = true;
        archive.workspace_id = Some("studio".into());
        let other = thread("Personal notes", ThreadStatus::Idle, 2);
        let workspaces = BTreeMap::from([("studio".into(), "Studio".into())]);
        let rows = project_sidebar(
            [(&archive, None, &[][..]), (&other, None, &[])],
            &Projection {
                query: " studio ",
                filter: &ProjectFilter::All,
                active: false,
                selected: None,
                pins: &Pins::default(),
                workspaces: &workspaces,
            },
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, RowKey::Thread("Retrospective".into()));
    }
}
