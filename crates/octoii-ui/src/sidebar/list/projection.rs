use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
};

use octoii_core::{
    catalog::{ThreadStatus, ThreadSummary},
    driver::{DriverBinding, HarnessInstanceRef},
};
use octoii_ui_core::bridge::Attention;

use crate::bridge::thread_title_text;

use super::super::ProjectFilter;

type HostId = [u8; 32];

#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::sidebar) enum Folder {
    Host(Option<HostId>),
    Workspace(String),
    Native,
    Harness(&'static str, String),
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(in crate::sidebar) enum RowKey {
    Thread(String),
    Folder(Vec<Folder>),
    Archived,
    Empty,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Connector {
    Rail,
    Branch,
    Elbow,
    Stem,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FolderRow {
    pub label: String,
    pub expanded: bool,
    pub hidden: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SidebarRow {
    pub key: RowKey,
    pub attention: Attention,
    pub folder: Option<FolderRow>,
    pub connectors: Vec<Connector>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Observed {
    pub attention: Attention,
    pub binding: Option<DriverBinding>,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Locations {
    pub hosts: BTreeMap<HostId, String>,
    pub workspaces: BTreeMap<String, WorkspaceLocation>,
    pub harnesses: Vec<(HarnessInstanceRef, String)>,
    pub local: HostId,
}

#[derive(PartialEq, Eq)]
pub(super) struct WorkspaceLocation {
    pub label: String,
    pub host: Option<HostId>,
}

impl RowKey {
    pub fn test_id(&self) -> String {
        match self {
            Self::Thread(id) => format!("sidebar-thread-{id}"),
            Self::Folder(path) => format!("sidebar-folder-{path:?}"),
            Self::Archived => "sidebar-settled-toggle".into(),
            Self::Empty => "sidebar-empty".into(),
        }
    }
}

pub(super) struct Projection<'a> {
    pub query: &'a str,
    pub filter: &'a ProjectFilter,
    pub selected: Option<&'a str>,
    pub expanded: &'a HashMap<RowKey, bool>,
    pub locations: &'a Locations,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SidebarSummary {
    id: String,
    title: String,
    workspace_id: Option<String>,
    status: ThreadStatus,
    pinned: bool,
    archived: bool,
    updated: (u64, u32, u32),
}

impl SidebarSummary {
    pub fn from(summary: &ThreadSummary) -> Self {
        let updated = summary.updated_hlc;
        Self {
            id: summary.id.clone(),
            title: thread_title_text(Some(summary)).into(),
            workspace_id: summary.workspace_id.clone(),
            status: summary.status,
            pinned: summary.pinned,
            archived: summary.archived,
            updated: (updated.physical_ms, updated.logical, updated.node_id),
        }
    }
}

struct Thread<'a> {
    summary: &'a SidebarSummary,
    attention: Attention,
    selected: bool,
}

impl Thread<'_> {
    fn row(&self, connectors: Vec<Connector>) -> SidebarRow {
        SidebarRow {
            key: RowKey::Thread(self.summary.id.clone()),
            attention: self.attention,
            folder: None,
            connectors,
        }
    }
}

#[derive(Default)]
struct Tree<'a> {
    threads: Vec<Thread<'a>>,
    folders: BTreeMap<Folder, Tree<'a>>,
}

impl<'a> Tree<'a> {
    fn folder(&mut self, path: Vec<Folder>) -> &mut Tree<'a> {
        path.into_iter()
            .fold(self, |group, part| group.folders.entry(part).or_default())
    }

    fn settled_count(&self) -> usize {
        self.threads
            .iter()
            .filter(|thread| !thread.selected)
            .count()
            + self
                .folders
                .values()
                .map(Self::settled_count)
                .sum::<usize>()
    }

    fn selected(&self) -> Option<&Thread<'a>> {
        self.threads
            .iter()
            .find(|thread| thread.selected)
            .or_else(|| self.folders.values().find_map(Self::selected))
    }
}

pub(super) fn project_sidebar<'a>(
    summaries: impl IntoIterator<Item = (&'a SidebarSummary, Option<&'a Observed>)>,
    projection: &Projection<'_>,
) -> Vec<SidebarRow> {
    let locations = projection.locations;
    let query = projection.query.trim().to_lowercase();
    let mut sorted = Vec::new();
    for (summary, observed) in summaries {
        let selected = projection.selected == Some(summary.id.as_str());
        let attention = thread_attention(summary, observed);
        let binding = observed.and_then(|runtime| runtime.binding.as_ref());
        let harness = binding.and_then(harness_instance);
        let workspace = summary
            .workspace_id
            .as_deref()
            .and_then(|id| locations.workspaces.get(id));
        let host = if let Some(harness) = harness {
            Some(harness.host.0)
        } else if let Some(workspace) = workspace {
            workspace.host
        } else {
            Some(locations.local)
        };
        let matches = projection.filter.includes(summary.workspace_id.as_deref())
            && (query.is_empty()
                || summary.title.to_lowercase().contains(&query)
                || workspace
                    .is_some_and(|workspace| workspace.label.to_lowercase().contains(&query))
                || harness.is_some_and(|harness| {
                    locations
                        .harness_label(harness)
                        .to_lowercase()
                        .contains(&query)
                })
                || host.is_some_and(|host| {
                    locations
                        .host_label(Some(host))
                        .to_lowercase()
                        .contains(&query)
                }));
        if matches {
            sorted.push((
                Thread {
                    summary,
                    attention,
                    selected,
                },
                host,
                binding,
            ));
        }
    }
    sorted.sort_unstable_by_key(|(thread, _, _)| {
        (
            priority(thread.attention),
            !thread.summary.pinned,
            Reverse(thread.summary.updated),
            &thread.summary.id,
        )
    });
    let mut rows = Vec::new();
    let mut tree = Tree::default();
    let mut archive = Vec::new();
    let show_hosts = locations.hosts.len() > 1
        || sorted
            .iter()
            .any(|(_, host, _)| host.is_some_and(|host| host != locations.local));
    let show_harnesses = !locations.harnesses.is_empty()
        || sorted
            .iter()
            .any(|(_, _, binding)| binding.and_then(harness_instance).is_some());

    if query.is_empty() && *projection.filter == ProjectFilter::All {
        for (id, workspace) in &locations.workspaces {
            tree.folder(folder_path(show_hosts, workspace.host, Some(id), None));
        }
        if show_hosts {
            for &host in locations.hosts.keys() {
                tree.folder(vec![Folder::Host(Some(host))]);
            }
        }
        // An unused registered Harness is still a navigable folder.
        let used = sorted
            .iter()
            .filter_map(|(_, _, binding)| binding.and_then(harness_instance))
            .collect::<HashSet<_>>();
        for (harness, _) in &locations.harnesses {
            if !used.contains(harness) {
                tree.folder(folder_path(
                    show_hosts,
                    Some(harness.host.0),
                    None,
                    Some(Folder::of_harness(harness)),
                ));
            }
        }
    }
    for (thread, host, binding) in sorted {
        if thread.summary.archived && thread.attention == Attention::Settled {
            archive.push(thread);
            continue;
        }
        let driver = binding
            .filter(|_| show_harnesses)
            .map(|binding| match binding {
                DriverBinding::OctoiiNative => Folder::Native,
                DriverBinding::External { instance, .. } => Folder::of_harness(instance),
            });
        let folder = tree.folder(folder_path(
            show_hosts,
            host,
            thread.summary.workspace_id.as_deref(),
            driver,
        ));
        // Keep attention rows ahead of the folder tree even when the source
        // folder is closed. Settled threads remain in their source folder.
        if thread.attention == Attention::Settled {
            folder.threads.push(thread);
        } else {
            rows.push(thread.row(Vec::new()));
        }
    }
    append_tree(
        &mut rows,
        &tree,
        projection,
        &mut Vec::new(),
        &[],
        !query.is_empty(),
    );

    if !archive.is_empty() {
        let expanded = projection
            .expanded
            .get(&RowKey::Archived)
            .copied()
            .unwrap_or(false)
            || !query.is_empty();
        let hidden = if expanded {
            0
        } else {
            archive.iter().filter(|thread| !thread.selected).count()
        };
        rows.push(folder_row(
            RowKey::Archived,
            "Archived".into(),
            expanded,
            hidden,
            Vec::new(),
        ));
        let shown = archive.iter().filter(|thread| expanded || thread.selected);
        let count = shown.clone().count();
        for (index, thread) in shown.enumerate() {
            rows.push(thread.row(connector_slice(&[index + 1 < count])));
        }
    }
    if rows.is_empty() {
        rows.push(SidebarRow {
            key: RowKey::Empty,
            attention: Attention::Settled,
            folder: None,
            connectors: Vec::new(),
        });
    }
    rows
}

fn thread_attention(summary: &SidebarSummary, observed: Option<&Observed>) -> Attention {
    let durable = Attention::derive(Some(summary.status), None);
    let live = observed.map_or(Attention::Settled, |thread| thread.attention);
    if priority(durable) <= priority(live) {
        durable
    } else {
        live
    }
}

fn priority(attention: Attention) -> u8 {
    match attention {
        Attention::NeedsYou => 0,
        Attention::Running => 1,
        Attention::Settled => 2,
    }
}

impl Locations {
    fn host_label(&self, host: Option<HostId>) -> &str {
        match host {
            Some(host) => self.hosts.get(&host).map_or(
                if host == self.local {
                    "This device"
                } else {
                    "Remote host"
                },
                String::as_str,
            ),
            None => "Unassigned host",
        }
    }

    fn harness_label<'a>(&'a self, reference: &HarnessInstanceRef) -> &'a str {
        self.harnesses
            .iter()
            .find(|(identity, _)| identity == reference)
            .map_or_else(|| reference.driver.as_str(), |(_, label)| label)
    }

    fn folder_label(&self, folder: &Folder, path: &[Folder]) -> String {
        match folder {
            Folder::Host(host) => self.host_label(*host).into(),
            Folder::Workspace(id) => self
                .workspaces
                .get(id)
                .map_or_else(|| id.clone(), |workspace| workspace.label.clone()),
            Folder::Native => "Octoii".into(),
            Folder::Harness(driver, id) => {
                let host = path.iter().find_map(|part| match part {
                    Folder::Host(host) => *host,
                    _ => None,
                });
                self.harnesses
                    .iter()
                    .find(|(identity, _)| {
                        &identity.instance_id == id
                            && identity.driver.as_str() == *driver
                            && host.is_none_or(|host| identity.host.0 == host)
                    })
                    .map_or_else(|| (*driver).into(), |(_, label)| label.clone())
            }
        }
    }
}

impl Folder {
    fn of_harness(instance: &HarnessInstanceRef) -> Self {
        Self::Harness(instance.driver.as_str(), instance.instance_id.clone())
    }
}

fn harness_instance(binding: &DriverBinding) -> Option<&HarnessInstanceRef> {
    match binding {
        DriverBinding::OctoiiNative => None,
        DriverBinding::External { instance, .. } => Some(instance),
    }
}

fn folder_path(
    show_hosts: bool,
    host: Option<HostId>,
    workspace: Option<&str>,
    driver: Option<Folder>,
) -> Vec<Folder> {
    let mut path = Vec::with_capacity(3);
    if show_hosts {
        path.push(Folder::Host(host));
    }
    if let Some(workspace) = workspace {
        path.push(Folder::Workspace(workspace.into()));
    }
    path.extend(driver);
    path
}

fn append_tree(
    rows: &mut Vec<SidebarRow>,
    tree: &Tree<'_>,
    projection: &Projection<'_>,
    path: &mut Vec<Folder>,
    ancestors: &[bool],
    searching: bool,
) {
    let child_count = tree.threads.len() + tree.folders.len();
    for (index, thread) in tree.threads.iter().enumerate() {
        rows.push(thread.row(child_connectors(ancestors, index + 1 < child_count)));
    }
    let mut folders = tree
        .folders
        .iter()
        .map(|(part, node)| {
            let label = projection.locations.folder_label(part, path);
            (label, part, node)
        })
        .collect::<Vec<_>>();
    folders.sort_unstable_by(|left, right| (&left.0, left.1).cmp(&(&right.0, right.1)));
    for (index, (label, part, child)) in folders.into_iter().enumerate() {
        let has_more = tree.threads.len() + index + 1 < child_count;
        path.push(part.clone());
        let key = RowKey::Folder(path.clone());
        let expanded = searching || projection.expanded.get(&key).copied().unwrap_or(true);
        let hidden = if expanded { 0 } else { child.settled_count() };
        rows.push(folder_row(
            key,
            label,
            expanded,
            hidden,
            child_connectors(ancestors, has_more),
        ));
        let mut child_ancestors = ancestors.to_vec();
        child_ancestors.push(has_more);
        if expanded {
            append_tree(rows, child, projection, path, &child_ancestors, searching);
        } else if let Some(thread) = child.selected() {
            rows.push(thread.row(child_connectors(&child_ancestors, false)));
        }
        path.pop();
    }
}

fn folder_row(
    key: RowKey,
    label: String,
    expanded: bool,
    hidden: usize,
    connectors: Vec<Connector>,
) -> SidebarRow {
    SidebarRow {
        key,
        attention: Attention::Settled,
        folder: Some(FolderRow {
            label,
            expanded,
            hidden,
        }),
        connectors,
    }
}

fn child_connectors(ancestors: &[bool], has_more: bool) -> Vec<Connector> {
    if ancestors.is_empty() {
        return Vec::new();
    }
    let mut segments = ancestors.to_vec();
    *segments.last_mut().expect("child has a parent") = has_more;
    connector_slice(&segments)
}

fn connector_slice(siblings: &[bool]) -> Vec<Connector> {
    let Some((&continues, ancestors)) = siblings.split_last() else {
        return Vec::new();
    };
    ancestors
        .iter()
        .map(|&more| {
            if more {
                Connector::Rail
            } else {
                Connector::Stem
            }
        })
        .chain(std::iter::once(if continues {
            Connector::Branch
        } else {
            Connector::Elbow
        }))
        .collect()
}

pub(super) fn catalog_hosts(
    mut hosts: BTreeMap<HostId, String>,
    extra: impl IntoIterator<Item = HostId>,
    local: HostId,
) -> BTreeMap<HostId, String> {
    hosts.entry(local).or_insert_with(|| "This device".into());
    for id in extra {
        hosts.entry(id).or_insert_with(|| "Remote host".into());
    }
    hosts
}

#[cfg(test)]
mod tests {
    use octoii_core::driver::{ExternalBindingState, HarnessDriverKind};
    use serde_json::json;

    use super::*;

    fn thread(id: &str, status: ThreadStatus) -> SidebarSummary {
        SidebarSummary {
            id: id.into(),
            title: id.into(),
            workspace_id: None,
            status,
            pinned: false,
            archived: false,
            updated: (0, 0, 0),
        }
    }

    fn project<'a>(
        summaries: impl IntoIterator<Item = (&'a SidebarSummary, Option<&'a Observed>)>,
        locations: &Locations,
        expanded: &HashMap<RowKey, bool>,
        selected: Option<&str>,
    ) -> Vec<SidebarRow> {
        project_sidebar(
            summaries,
            &Projection {
                query: "",
                filter: &ProjectFilter::All,
                selected,
                expanded,
                locations,
            },
        )
    }

    fn id(id: &str) -> RowKey {
        RowKey::Thread(id.into())
    }

    #[test]
    fn attention_precedes_pins_and_a_collapsed_archive_retains_selection() {
        let mut settled = thread("settled", ThreadStatus::Idle);
        settled.pinned = true;
        let running = thread("running", ThreadStatus::Running);
        let needs_you = thread("needs-you", ThreadStatus::WaitingApproval);
        let mut archived = thread("old", ThreadStatus::Idle);
        archived.archived = true;
        let mut other = thread("other", ThreadStatus::Idle);
        other.archived = true;
        let live = Observed {
            attention: Attention::NeedsYou,
            binding: None,
        };
        let rows = project(
            [
                (&settled, None),
                (&running, None),
                (&needs_you, Some(&live)),
                (&archived, None),
                (&other, None),
            ],
            &Locations::default(),
            &HashMap::new(),
            Some("old"),
        );
        assert_eq!(
            rows.iter().map(|row| &row.key).collect::<Vec<_>>(),
            [
                &id("needs-you"),
                &id("running"),
                &id("settled"),
                &RowKey::Archived,
                &id("old"),
            ]
        );
        assert_eq!(rows[3].folder.as_ref().unwrap().hidden, 1);
        assert_eq!(rows[4].connectors, [Connector::Elbow]);
    }

    #[test]
    fn fold_aggregates_only_hidden_threads_and_clears_when_opened() {
        let mut settled = thread("settled", ThreadStatus::Idle);
        settled.workspace_id = Some("work".into());
        let mut selected = thread("selected", ThreadStatus::Idle);
        selected.workspace_id = settled.workspace_id.clone();
        let mut urgent = thread("urgent", ThreadStatus::Running);
        urgent.workspace_id = settled.workspace_id.clone();
        let locations = Locations {
            workspaces: BTreeMap::from([(
                "work".into(),
                WorkspaceLocation {
                    label: "Project files".into(),
                    host: Some([0; 32]),
                },
            )]),
            ..Locations::default()
        };
        let folder = RowKey::Folder(vec![Folder::Workspace("work".into())]);
        let expanded = HashMap::from([(folder.clone(), false)]);
        let threads = [(&settled, None), (&selected, None), (&urgent, None)];
        let rows = project(threads, &locations, &expanded, Some("selected"));
        assert_eq!(
            rows.iter().map(|row| &row.key).collect::<Vec<_>>(),
            [&id("urgent"), &folder, &id("selected")]
        );
        assert_eq!(rows[1].folder.as_ref().unwrap().hidden, 1);
        let rows = project(threads, &locations, &HashMap::new(), Some("selected"));
        assert_eq!(rows[1].folder.as_ref().unwrap().hidden, 0);
        assert_eq!(rows[2].connectors, [Connector::Branch]);
        assert_eq!(rows[3].connectors, [Connector::Elbow]);
    }

    #[test]
    fn hierarchy_reveals_host_and_harness_as_they_are_added() {
        let mut native = thread("native", ThreadStatus::Idle);
        native.workspace_id = Some("work".into());
        let external = thread("external", ThreadStatus::Idle);
        let remote = [1; 32];
        let identity = serde_json::from_value::<HarnessInstanceRef>(json!({
            "host": "01".repeat(32),
            "instance_id": "one",
            "driver": "codex",
        }))
        .unwrap();
        let live = Observed {
            attention: Attention::Settled,
            binding: Some(DriverBinding::External {
                instance: identity.clone(),
                state: ExternalBindingState::Ready,
            }),
        };
        let mut locations = Locations {
            hosts: BTreeMap::from([([0; 32], "Laptop".into())]),
            workspaces: BTreeMap::from([(
                "work".into(),
                WorkspaceLocation {
                    label: "Local project".into(),
                    host: Some([0; 32]),
                },
            )]),
            ..Locations::default()
        };
        let rows = project([(&native, None)], &locations, &HashMap::new(), None);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].folder.as_ref().unwrap().label, "Local project");
        assert_eq!(rows[1].key, id("native"));

        locations.hosts.insert(remote, "Build host".into());
        locations.harnesses.push((identity, "Codex CLI".into()));
        let native_binding = Observed {
            attention: Attention::Settled,
            binding: Some(DriverBinding::OctoiiNative),
        };
        let rows = project(
            [(&native, Some(&native_binding)), (&external, Some(&live))],
            &locations,
            &HashMap::new(),
            None,
        );
        assert_eq!(rows[0].folder.as_ref().unwrap().label, "Build host");
        assert_eq!(
            rows[1].key,
            RowKey::Folder(vec![
                Folder::Host(Some(remote)),
                Folder::Harness(HarnessDriverKind::Codex.as_str(), "one".into()),
            ])
        );
        assert_eq!(rows[1].folder.as_ref().unwrap().label, "Codex CLI");
        assert_eq!(rows[2].key, id("external"));
        assert_eq!(rows[2].connectors, [Connector::Rail, Connector::Elbow]);
        assert_eq!(rows[6].key, id("native"));
    }

    #[test]
    fn filters_project_empty_results_and_search_can_reveal_archived_threads() {
        let settled = thread("Release planner", ThreadStatus::Idle);
        let mut archived = thread("release notes", ThreadStatus::Dormant);
        archived.archived = true;
        let expanded = HashMap::new();
        let locations = Locations::default();
        let threads = [(&settled, None), (&archived, None)];
        let mut filter = Projection {
            query: "  RELEASE ",
            filter: &ProjectFilter::All,
            selected: None,
            expanded: &expanded,
            locations: &locations,
        };
        let rows = project_sidebar(threads, &filter);
        assert_eq!(
            rows.iter().map(|row| &row.key).collect::<Vec<_>>(),
            [
                &id("Release planner"),
                &RowKey::Archived,
                &id("release notes"),
            ]
        );
        filter.query = "unmatched";
        assert_eq!(project_sidebar(threads, &filter)[0].key, RowKey::Empty);
        filter.query = "";
        let workspace = ProjectFilter::Workspace("missing".into());
        filter.filter = &workspace;
        assert_eq!(project_sidebar(threads, &filter)[0].key, RowKey::Empty);
    }
}
