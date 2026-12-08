use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use crate::{HostId, ProcId, ProcRecord, SessionId, WorkspaceId, WorkspaceRegistration};

use super::{Kernel, display_number};

/// Derived indexes rebuilt after recovery and maintained with each row write.
/// Canonical snapshots persist the rows only.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Indices {
    pub(super) roots: BTreeMap<PathBuf, WorkspaceId>,
    pub(super) identities: BTreeMap<(u64, u64), WorkspaceId>,
    pub(super) displays: BTreeMap<HostId, BTreeMap<u64, ProcId>>,
    pub(super) names: BTreeMap<SessionId, BTreeMap<String, ProcId>>,
    pub(super) host_names: BTreeMap<HostId, BTreeMap<String, BTreeSet<ProcId>>>,
    pub(super) children: BTreeMap<ProcId, BTreeSet<ProcId>>,
    pub(super) active_workspaces: BTreeMap<WorkspaceId, BTreeSet<ProcId>>,
    pub(super) active_children: BTreeMap<ProcId, u64>,
    pub(super) spent: BTreeMap<ProcId, u64>,
}

impl Indices {
    pub(super) fn rebuild(kernel: &Kernel) -> Self {
        let mut indices = Self::default();
        for workspace in kernel.workspaces() {
            indices.insert_workspace(workspace);
        }
        for proc in kernel.processes() {
            let workspace = kernel.sessions[&proc.session_id].workspace;
            indices.insert_proc(
                proc,
                workspace,
                kernel.ancestry(proc.spawned_by).map(|p| p.id),
            );
        }
        indices
    }

    pub(super) fn workspace_conflicts(&self, row: &WorkspaceRegistration) -> bool {
        self.roots.get(&row.root).is_some_and(|&id| id != row.id)
            || self
                .identities
                .get(&(row.identity.device, row.identity.inode))
                .is_some_and(|&id| id != row.id)
    }

    pub(super) fn insert_workspace(&mut self, row: &WorkspaceRegistration) {
        self.roots.insert(row.root.clone(), row.id);
        self.identities
            .insert((row.identity.device, row.identity.inode), row.id);
    }

    pub(super) fn remove_workspace(&mut self, row: &WorkspaceRegistration) {
        self.roots.remove(&row.root);
        self.identities
            .remove(&(row.identity.device, row.identity.inode));
    }

    pub(super) fn proc_conflicts(&self, row: &ProcRecord) -> bool {
        display_number(&row.display_ref)
            .and_then(|number| self.displays.get(&row.host)?.get(&number))
            .is_some_and(|&id| id != row.id)
            || row
                .name
                .as_deref()
                .and_then(|name| self.names.get(&row.session_id)?.get(name))
                .is_some_and(|&id| id != row.id)
    }

    pub(super) fn insert_proc(
        &mut self,
        row: &ProcRecord,
        workspace: WorkspaceId,
        ancestors: impl Iterator<Item = ProcId>,
    ) {
        let display = display_number(&row.display_ref).expect("validated Proc display reference");
        self.displays
            .entry(row.host)
            .or_default()
            .insert(display, row.id);
        if let Some(name) = &row.name {
            self.names
                .entry(row.session_id)
                .or_default()
                .insert(name.clone(), row.id);
            self.host_names
                .entry(row.host)
                .or_default()
                .entry(name.clone())
                .or_default()
                .insert(row.id);
        }
        if let Some(parent) = row.spawned_by {
            self.children.entry(parent).or_default().insert(row.id);
        }
        if !row.state.is_terminal() {
            self.add_active(row, workspace);
        }
        for ancestor in ancestors {
            increment(&mut self.spent, ancestor);
        }
    }

    pub(super) fn remove_proc(
        &mut self,
        row: &ProcRecord,
        workspace: WorkspaceId,
        ancestors: impl Iterator<Item = ProcId>,
    ) {
        let display = display_number(&row.display_ref).expect("validated Proc display reference");
        remove_bucket(&mut self.displays, &row.host, |map| {
            map.remove(&display);
            map.is_empty()
        });
        if let Some(name) = &row.name {
            remove_bucket(&mut self.names, &row.session_id, |map| {
                map.remove(name);
                map.is_empty()
            });
            remove_bucket(&mut self.host_names, &row.host, |map| {
                remove_bucket(map, name, |ids| {
                    ids.remove(&row.id);
                    ids.is_empty()
                });
                map.is_empty()
            });
        }
        if let Some(parent) = row.spawned_by {
            remove_bucket(&mut self.children, &parent, |ids| {
                ids.remove(&row.id);
                ids.is_empty()
            });
        }
        if !row.state.is_terminal() {
            self.remove_active(row, workspace);
        }
        for ancestor in ancestors {
            decrement(&mut self.spent, ancestor);
        }
    }

    pub(super) fn update_activity(
        &mut self,
        before: &ProcRecord,
        after: &ProcRecord,
        workspace: WorkspaceId,
    ) {
        match (before.state.is_terminal(), after.state.is_terminal()) {
            (true, false) => self.add_active(after, workspace),
            (false, true) => self.remove_active(before, workspace),
            _ => {}
        }
    }

    fn add_active(&mut self, row: &ProcRecord, workspace: WorkspaceId) {
        self.active_workspaces
            .entry(workspace)
            .or_default()
            .insert(row.id);
        if let Some(parent) = row.spawned_by {
            increment(&mut self.active_children, parent);
        }
    }

    fn remove_active(&mut self, row: &ProcRecord, workspace: WorkspaceId) {
        remove_bucket(&mut self.active_workspaces, &workspace, |ids| {
            ids.remove(&row.id);
            ids.is_empty()
        });
        if let Some(parent) = row.spawned_by {
            decrement(&mut self.active_children, parent);
        }
    }
}

fn increment(counts: &mut BTreeMap<ProcId, u64>, id: ProcId) {
    *counts.entry(id).or_default() += 1;
}

fn decrement(counts: &mut BTreeMap<ProcId, u64>, id: ProcId) {
    let count = counts
        .get_mut(&id)
        .expect("an indexed Proc has a recorded charge");
    *count -= 1;
    if *count == 0 {
        counts.remove(&id);
    }
}

fn remove_bucket<K: Ord, V>(
    map: &mut BTreeMap<K, V>,
    key: &K,
    remove: impl FnOnce(&mut V) -> bool,
) {
    if map.get_mut(key).is_some_and(remove) {
        map.remove(key);
    }
}
