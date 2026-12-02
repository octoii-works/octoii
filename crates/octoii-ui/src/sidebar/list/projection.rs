use std::{cmp::Reverse, collections::BTreeMap};

use octoii_core::catalog::{ThreadStatus, ThreadSummary};
use octoii_ui_core::bridge::Attention;

use crate::bridge::thread_title_text;

use super::super::Pins;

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
    Workspace(Option<String>),
    Empty,
}

impl RowKey {
    pub fn test_id(&self) -> String {
        match self {
            Self::Thread(id) => format!("sidebar-thread-{id}"),
            Self::Section(section) => format!("sidebar-section-{}", section.id()),
            Self::Workspace(Some(id)) => format!("sidebar-workspace-{id}"),
            Self::Workspace(None) => "sidebar-workspace-personal".into(),
            Self::Empty => "sidebar-empty".into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Metadata {
    pub workspace: Option<String>,
    pub personal_badge: bool,
    pub parent_title: Option<String>,
    pub diff: Option<(u64, u64)>,
    pub remote_host: Option<(String, bool)>,
    pub external_harness: Option<String>,
}

impl Metadata {
    pub fn visible(&self) -> bool {
        self.workspace.is_some()
            || self.personal_badge
            || self.parent_title.is_some()
            || self.diff.is_some()
            || self.remote_host.is_some()
            || self.external_harness.is_some()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ThreadSignals {
    pub diff: Option<(u64, u64)>,
    pub host_key: Option<String>,
    pub remote_host: Option<(String, bool)>,
    pub external_harness: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SidebarRow {
    Thread {
        status: RunStatus,
        section: Section,
        is_fork: bool,
        metadata: Metadata,
    },
    Section,
    Workspace {
        first: bool,
        host_tag: Option<String>,
    },
    Empty,
}

pub(super) struct Projection<'a> {
    pub query: &'a str,
    pub active: bool,
    pub grouped: bool,
    pub host_filter: Option<&'a str>,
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
    summaries: impl IntoIterator<Item = (&'a SidebarSummary, Option<RunStatus>, &'a ThreadSignals)>,
    projection: &Projection<'_>,
) -> Vec<(RowKey, SidebarRow)> {
    let query = projection.query.trim().to_lowercase();
    let entries = summaries.into_iter().collect::<Vec<_>>();
    let titles: BTreeMap<&str, &str> = entries
        .iter()
        .map(|(summary, _, _)| (summary.id.as_str(), summary.title.as_str()))
        .collect();
    let group_recent = projection.grouped && !projection.workspaces.is_empty() && query.is_empty();
    let has_workspaces = !projection.workspaces.is_empty();

    let mut needs_you = Vec::new();
    let mut pinned = Vec::new();
    let mut recent = Vec::new();
    for (summary, observed, signals) in entries {
        let status = RunStatus::merge(summary.status, observed);
        let is_subagent = summary.lineage.is_subagent();
        if is_subagent && status != RunStatus::Waiting {
            continue;
        }
        if projection.active && status == RunStatus::Quiet {
            continue;
        }
        if let Some(wanted_host) = projection.host_filter
            && signals.host_key.as_deref() != Some(wanted_host)
        {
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
        let workspace_name = workspace.map_or("Personal", |id| {
            projection.workspaces.get(id).map_or(id, String::as_str)
        });
        let host_matches = signals
            .remote_host
            .as_ref()
            .is_some_and(|(host, _)| host.to_lowercase().contains(query.trim_start_matches('@')));
        if !query.is_empty()
            && !summary.title.to_lowercase().contains(&query)
            && !workspace_name.to_lowercase().contains(&query)
            && !host_matches
        {
            continue;
        }
        let is_fork = matches!(
            summary.lineage,
            octoii_core::schema::ThreadLineage::Fork { .. }
        );
        let parent_title = summary
            .lineage
            .subagent_parent()
            .map(|parent| titles.get(parent).copied().unwrap_or("Parent").to_owned());
        let entry = (summary, status, is_fork, parent_title, signals);
        if status.needs_attention() {
            needs_you.push(entry);
        } else if projection.pins.contains(&summary.id) && !summary.archived {
            pinned.push(entry);
        } else {
            recent.push(entry);
        }
    }
    needs_you.sort_unstable_by_key(|(summary, _, _, _, _)| (Reverse(summary.updated), &summary.id));
    pinned.sort_unstable_by_key(|(summary, _, _, _, _)| {
        (
            projection.pins.rank(&summary.id).unwrap_or(usize::MAX),
            Reverse(summary.updated),
            &summary.id,
        )
    });
    recent.sort_unstable_by_key(|(summary, _, _, _, _)| (Reverse(summary.updated), &summary.id));

    let make_metadata = |summary: &SidebarSummary,
                         parent_title: Option<String>,
                         signals: &ThreadSignals,
                         show_workspace_badge: bool| {
        let is_subagent = summary.lineage.is_subagent();
        let workspace = summary
            .workspace_id
            .as_ref()
            .filter(|_| show_workspace_badge && !is_subagent)
            .cloned();
        let personal_badge = show_workspace_badge
            && !is_subagent
            && summary.workspace_id.is_none()
            && has_workspaces;
        Metadata {
            workspace,
            personal_badge,
            parent_title,
            diff: signals.diff,
            remote_host: signals.remote_host.clone(),
            external_harness: signals.external_harness.clone(),
        }
    };

    let show_flat_workspace = has_workspaces;
    let mut rows = Vec::new();
    let has_top_sections = !needs_you.is_empty() || !pinned.is_empty();
    let flat_headings = [needs_you.is_empty(), pinned.is_empty(), recent.is_empty()]
        .into_iter()
        .filter(|empty| !empty)
        .count()
        > 1;

    if !needs_you.is_empty() {
        rows.push((RowKey::Section(Section::NeedsYou), SidebarRow::Section));
        rows.extend(needs_you.into_iter().map(
            |(summary, status, is_fork, parent_title, signals)| {
                (
                    RowKey::Thread(summary.id.clone()),
                    SidebarRow::Thread {
                        status,
                        section: Section::NeedsYou,
                        is_fork,
                        metadata: make_metadata(
                            summary,
                            parent_title,
                            signals,
                            show_flat_workspace,
                        ),
                    },
                )
            },
        ));
    }
    if !pinned.is_empty() {
        rows.push((RowKey::Section(Section::Pinned), SidebarRow::Section));
        rows.extend(
            pinned
                .into_iter()
                .map(|(summary, status, is_fork, parent_title, signals)| {
                    (
                        RowKey::Thread(summary.id.clone()),
                        SidebarRow::Thread {
                            status,
                            section: Section::Pinned,
                            is_fork,
                            metadata: make_metadata(
                                summary,
                                parent_title,
                                signals,
                                show_flat_workspace,
                            ),
                        },
                    )
                }),
        );
    }

    if !recent.is_empty() {
        if group_recent {
            let mut groups: BTreeMap<Option<String>, Vec<_>> = BTreeMap::new();
            for entry in recent {
                groups
                    .entry(entry.0.workspace_id.clone())
                    .or_default()
                    .push(entry);
            }
            let mut ordered: Vec<_> = groups.into_iter().collect();
            ordered.sort_by(|(left_id, left_items), (right_id, right_items)| {
                // Keep Personal last; sort workspaces by most recently active thread.
                match (left_id.is_some(), right_id.is_some()) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    _ => {
                        let left_top = left_items.first().map(|item| item.0.updated);
                        let right_top = right_items.first().map(|item| item.0.updated);
                        right_top.cmp(&left_top).then_with(|| left_id.cmp(right_id))
                    }
                }
            });
            for (index, (workspace_id, items)) in ordered.into_iter().enumerate() {
                let mut remote_hosts = std::collections::BTreeSet::new();
                let mut has_local = false;
                for (_, _, _, _, signals) in &items {
                    if let Some((host, _)) = &signals.remote_host {
                        remote_hosts.insert(host.clone());
                    } else {
                        has_local = true;
                    }
                }
                let host_tag = if remote_hosts.is_empty() {
                    None
                } else if !has_local && remote_hosts.len() == 1 {
                    remote_hosts.into_iter().next()
                } else {
                    let count = remote_hosts.len() + usize::from(has_local);
                    Some(format!("{count} hosts"))
                };
                rows.push((
                    RowKey::Workspace(workspace_id),
                    SidebarRow::Workspace {
                        first: index == 0 && !has_top_sections,
                        host_tag,
                    },
                ));
                rows.extend(items.into_iter().map(
                    |(summary, status, is_fork, parent_title, signals)| {
                        (
                            RowKey::Thread(summary.id.clone()),
                            SidebarRow::Thread {
                                status,
                                section: Section::Recent,
                                is_fork,
                                metadata: make_metadata(summary, parent_title, signals, false),
                            },
                        )
                    },
                ));
            }
        } else {
            if flat_headings {
                rows.push((RowKey::Section(Section::Recent), SidebarRow::Section));
            }
            rows.extend(recent.into_iter().map(
                |(summary, status, is_fork, parent_title, signals)| {
                    (
                        RowKey::Thread(summary.id.clone()),
                        SidebarRow::Thread {
                            status,
                            section: Section::Recent,
                            is_fork,
                            metadata: make_metadata(
                                summary,
                                parent_title,
                                signals,
                                show_flat_workspace,
                            ),
                        },
                    )
                },
            ));
        }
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
            active: false,
            grouped: false,
            host_filter: None,
            selected: None,
            pins: &pins,
            workspaces: &BTreeMap::new(),
        };
        let empty = ThreadSignals::default();
        let entries = [
            (&waiting, None, &empty),
            (&resumed, Some(RunStatus::Running), &empty),
            (&pinned, None, &empty),
            (&other, None, &empty),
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
        let empty = ThreadSignals::default();
        let rows = project_sidebar(
            [(&archive, None, &empty), (&other, None, &empty)],
            &Projection {
                query: " studio ",
                active: false,
                grouped: true,
                host_filter: None,
                selected: None,
                pins: &Pins::default(),
                workspaces: &workspaces,
            },
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, RowKey::Thread("Retrospective".into()));
    }

    #[test]
    fn grouped_mode_orders_workspaces_before_personal_and_hides_redundant_badges() {
        let mut ws_thread = thread("alpha", ThreadStatus::Idle, 10);
        ws_thread.workspace_id = Some("octoii".into());
        let personal = thread("notes", ThreadStatus::Idle, 20);
        let workspaces = BTreeMap::from([("octoii".into(), "octoii".into())]);
        let empty = ThreadSignals::default();
        let grouped = project_sidebar(
            [(&ws_thread, None, &empty), (&personal, None, &empty)],
            &Projection {
                query: "",
                active: false,
                grouped: true,
                host_filter: None,
                selected: None,
                pins: &Pins::default(),
                workspaces: &workspaces,
            },
        );
        assert_eq!(
            grouped.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
            [
                RowKey::Workspace(Some("octoii".into())),
                RowKey::Thread("alpha".into()),
                RowKey::Workspace(None),
                RowKey::Thread("notes".into()),
            ]
        );
        assert!(matches!(
            &grouped[1].1,
            SidebarRow::Thread { metadata, .. } if metadata.workspace.is_none()
        ));
        let flat = project_sidebar(
            [(&ws_thread, None, &empty), (&personal, None, &empty)],
            &Projection {
                query: "",
                active: false,
                grouped: false,
                host_filter: None,
                selected: None,
                pins: &Pins::default(),
                workspaces: &workspaces,
            },
        );
        assert!(matches!(
            &flat[0].1,
            SidebarRow::Thread { metadata, .. } if metadata.personal_badge
        ));
        assert!(matches!(
            &flat[1].1,
            SidebarRow::Thread { metadata, .. } if metadata.workspace.as_deref() == Some("octoii")
        ));
    }

    #[test]
    fn host_filter_limits_visible_threads_by_execution_host() {
        let mut local_thread = thread("local-work", ThreadStatus::Idle, 20);
        local_thread.workspace_id = Some("octoii".into());
        let mut remote_thread = thread("remote-work", ThreadStatus::Idle, 30);
        remote_thread.workspace_id = Some("infra".into());
        let workspaces = BTreeMap::from([
            ("octoii".into(), "octoii".into()),
            ("infra".into(), "infra".into()),
        ]);
        let local_sig = ThreadSignals {
            host_key: Some("mac-local".into()),
            ..ThreadSignals::default()
        };
        let remote_sig = ThreadSignals {
            host_key: Some("prod-linux".into()),
            remote_host: Some(("prod-linux".into(), true)),
            ..ThreadSignals::default()
        };
        let rows = project_sidebar(
            [
                (&local_thread, None, &local_sig),
                (&remote_thread, None, &remote_sig),
            ],
            &Projection {
                query: "",
                active: false,
                grouped: true,
                host_filter: Some("prod-linux"),
                selected: None,
                pins: &Pins::default(),
                workspaces: &workspaces,
            },
        );
        assert_eq!(
            rows.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
            [
                RowKey::Workspace(Some("infra".into())),
                RowKey::Thread("remote-work".into()),
            ]
        );
    }
}
