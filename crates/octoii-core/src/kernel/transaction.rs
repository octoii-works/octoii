use std::{collections::BTreeMap, ops::Deref};

use crate::verify::StateVerifier;

use super::*;

/// A complete process row and its admission metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcStateRow {
    pub record: ProcRecord,
    pub policy: ProcPolicy,
    pub stopping: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcChange {
    pub before: Option<ProcStateRow>,
    pub after: Option<ProcStateRow>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionChange {
    pub before: Option<SessionRecord>,
    pub after: Option<SessionRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceChange {
    pub before: Option<WorkspaceRegistration>,
    pub after: Option<WorkspaceRegistration>,
}

/// Touched canonical rows with exact undo images. The display allocation is
/// independent of Session publication so a failed start does not reuse it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelDelta {
    pub(super) host: HostId,
    pub(super) display: Option<(u64, u64)>,
    pub(super) procs: BTreeMap<ProcId, ProcChange>,
    pub(super) sessions: BTreeMap<SessionId, SessionChange>,
    pub(super) workspaces: BTreeMap<WorkspaceId, WorkspaceChange>,
}

impl KernelDelta {
    pub fn procs(&self) -> impl ExactSizeIterator<Item = &ProcChange> {
        self.procs.values()
    }

    pub fn sessions(&self) -> impl ExactSizeIterator<Item = &SessionChange> {
        self.sessions.values()
    }

    pub fn workspaces(&self) -> impl ExactSizeIterator<Item = &WorkspaceChange> {
        self.workspaces.values()
    }

    /// The old display allocator and its new value, if it advanced.
    pub fn next_display(&self) -> Option<(u64, u64)> {
        self.display
    }

    pub fn is_empty(&self) -> bool {
        self.display.is_none()
            && self.procs.is_empty()
            && self.sessions.is_empty()
            && self.workspaces.is_empty()
    }

    /// Retain Proc writes only for volumes that acknowledged the full write.
    /// Both Sessions are required if a row has two different coordinates.
    pub fn retain_procs_in_sessions(&mut self, mut committed: impl FnMut(SessionId) -> bool) {
        self.procs.retain(|_, change| {
            let before = change.before.as_ref().map(|row| row.record.session_id);
            let after = change.after.as_ref().map(|row| row.record.session_id);
            before.is_none_or(&mut committed)
                && (after == before || after.is_none_or(&mut committed))
        });
    }

    /// Session metadata has its own publication boundary, independent of its Procs.
    pub fn retain_session_changes(&mut self, mut committed: impl FnMut(SessionId) -> bool) {
        self.sessions.retain(|id, _| committed(*id));
    }
}

/// Stage mutations against a borrowed kernel. Dropping the transaction restores
/// the exact rows and indexes, and can never expose a partly staged mutation.
pub struct KernelTransaction<'a> {
    pub(super) kernel: &'a mut Kernel,
    journal: Option<Undo>,
}

struct Undo {
    display: u64,
    procs: BTreeMap<ProcId, Option<ProcStateRow>>,
    sessions: BTreeMap<SessionId, Option<SessionRecord>>,
    workspaces: BTreeMap<WorkspaceId, Option<WorkspaceRegistration>>,
}

impl Kernel {
    pub fn transaction(&mut self) -> KernelTransaction<'_> {
        let journal = Undo {
            display: self.next_display,
            procs: BTreeMap::new(),
            sessions: BTreeMap::new(),
            workspaces: BTreeMap::new(),
        };
        KernelTransaction {
            kernel: self,
            journal: Some(journal),
        }
    }

    /// Apply and verify an immediate in-memory mutation.
    pub fn mutate<T>(
        &mut self,
        mutate: impl FnOnce(&mut KernelTransaction<'_>) -> Result<T, GateError>,
    ) -> Result<T, GateError> {
        let mut transaction = self.transaction();
        let result = mutate(&mut transaction)?;
        transaction.commit()?;
        Ok(result)
    }

    /// Install acknowledged mutations only if their exact original rows still match.
    pub fn apply_delta(&mut self, delta: KernelDelta) -> Result<(), GateError> {
        let mut transaction = self.transaction();
        transaction.stage_delta(delta)?;
        transaction.commit()
    }

    /// Resume staging after a caller has prepared data outside the kernel borrow.
    pub fn amend_delta(
        &mut self,
        delta: KernelDelta,
        edit: impl FnOnce(&mut KernelTransaction<'_>) -> Result<(), GateError>,
    ) -> Result<KernelDelta, GateError> {
        let mut transaction = self.transaction();
        transaction.stage_delta(delta)?;
        edit(&mut transaction)?;
        transaction.into_delta()
    }

    pub(super) fn matches_proc_row(&self, id: ProcId, expected: Option<&ProcStateRow>) -> bool {
        match expected {
            Some(expected) => {
                self.procs.records.get(&id) == Some(&expected.record)
                    && self.procs.policies.get(&id) == Some(&expected.policy)
                    && self.is_stopping(expected.record.instance()) == expected.stopping
            }
            None => !self.procs.records.contains_key(&id),
        }
    }

    pub(super) fn proc_row(&self, id: ProcId) -> Option<ProcStateRow> {
        let record = self.procs.records.get(&id)?.clone();
        Some(ProcStateRow {
            policy: self.procs.policies[&id].clone(),
            stopping: self.is_stopping(record.instance()),
            record,
        })
    }

    fn set_workspace(&mut self, id: WorkspaceId, after: Option<WorkspaceRegistration>) {
        if let Some(before) = self.workspaces.remove(&id) {
            self.indices.remove_workspace(&before);
        }
        if let Some(after) = after {
            self.indices.insert_workspace(&after);
            self.workspaces.insert(id, after);
        }
    }

    fn set_session(&mut self, id: SessionId, after: Option<SessionRecord>) {
        if let Some(after) = after {
            self.sessions.insert(id, after);
        } else {
            self.sessions.remove(&id);
        }
    }

    fn set_proc(&mut self, id: ProcId, after: Option<ProcStateRow>) {
        let before = self.procs.records.remove(&id);
        if let Some(before) = &before {
            self.procs.stopping.remove(&before.instance());
        }
        match (before.as_ref(), after.as_ref()) {
            // A staged update cannot change the Proc identity or lineage.
            (Some(before), Some(after)) => {
                let workspace = self.sessions[&before.session_id].workspace;
                self.indices
                    .update_activity(before, &after.record, workspace);
            }
            (Some(before), None) => {
                let workspace = self.sessions[&before.session_id].workspace;
                let ancestors = ancestor_ids(self, before.spawned_by);
                self.indices
                    .remove_proc(before, workspace, ancestors.into_iter().flatten());
            }
            (None, Some(after)) => {
                let workspace = self.sessions[&after.record.session_id].workspace;
                let ancestors = ancestor_ids(self, after.record.spawned_by);
                self.indices
                    .insert_proc(&after.record, workspace, ancestors.into_iter().flatten());
            }
            (None, None) => {}
        }
        if let Some(after) = after {
            if after.stopping {
                self.procs.stopping.insert(after.record.instance());
            }
            self.procs.policies.insert(id, after.policy);
            self.procs.records.insert(id, after.record);
        } else {
            self.procs.policies.remove(&id);
        }
    }
}

fn ancestor_ids(
    kernel: &Kernel,
    parent: Option<ProcId>,
) -> [Option<ProcId>; ProcBudget::DEPTH_LIMIT as usize + 1] {
    let mut ids = [None; ProcBudget::DEPTH_LIMIT as usize + 1];
    for (slot, ancestor) in ids.iter_mut().zip(kernel.ancestry(parent)) {
        *slot = Some(ancestor.id);
    }
    ids
}

impl KernelTransaction<'_> {
    fn stage_delta(&mut self, delta: KernelDelta) -> Result<(), GateError> {
        if self.host != delta.host
            || delta
                .display
                .is_some_and(|(before, _)| before != self.next_display)
            || delta
                .workspaces
                .iter()
                .any(|(id, change)| self.workspace(*id) != change.before.as_ref())
            || delta
                .sessions
                .iter()
                .any(|(id, change)| self.session(*id) != change.before.as_ref())
            || delta
                .procs
                .iter()
                .any(|(&id, change)| !self.matches_proc_row(id, change.before.as_ref()))
        {
            return Err(GateError::StaleInstance);
        }
        for (id, change) in delta.workspaces {
            self.put_workspace(id, change.after)?;
        }
        for (id, change) in delta.sessions {
            self.put_session(id, change.after);
        }
        // The parent can be in a different Session. Install additions before
        // their descendants regardless of ProcId order.
        let mut procs: Vec<_> = delta.procs.into_iter().collect();
        procs.sort_unstable_by_key(|(_, change)| {
            change.after.as_ref().map(|row| row.record.depth())
        });
        for (id, change) in procs {
            self.put_proc(id, change.after)?;
        }
        if let Some((_, after)) = delta.display {
            self.kernel.next_display = after;
        }
        Ok(())
    }

    /// Verify the staged state and keep it in memory.
    pub fn commit(mut self) -> Result<(), GateError> {
        StateVerifier::verify_mutation(self.kernel, &self.delta())?;
        self.journal = None;
        Ok(())
    }

    /// Verify the staged state and return the write set, restoring the live
    /// kernel so storage can publish the change before it becomes visible.
    pub fn into_delta(self) -> Result<KernelDelta, GateError> {
        let delta = self.delta();
        StateVerifier::verify_mutation(self.kernel, &delta)?;
        Ok(delta)
    }

    fn delta(&self) -> KernelDelta {
        let journal = self.journal.as_ref().expect("live kernel transaction");
        KernelDelta {
            host: self.kernel.host,
            display: (journal.display != self.kernel.next_display)
                .then_some((journal.display, self.kernel.next_display)),
            procs: journal
                .procs
                .iter()
                .filter_map(|(&id, before)| {
                    let after = self.kernel.proc_row(id);
                    (before != &after).then(|| {
                        (
                            id,
                            ProcChange {
                                before: before.clone(),
                                after,
                            },
                        )
                    })
                })
                .collect(),
            sessions: journal
                .sessions
                .iter()
                .filter_map(|(&id, before)| {
                    let after = self.kernel.session(id).cloned();
                    (before != &after).then(|| {
                        (
                            id,
                            SessionChange {
                                before: before.clone(),
                                after,
                            },
                        )
                    })
                })
                .collect(),
            workspaces: journal
                .workspaces
                .iter()
                .filter_map(|(&id, before)| {
                    let after = self.kernel.workspace(id).cloned();
                    (before != &after).then(|| {
                        (
                            id,
                            WorkspaceChange {
                                before: before.clone(),
                                after,
                            },
                        )
                    })
                })
                .collect(),
        }
    }

    pub(super) fn put_workspace(
        &mut self,
        id: WorkspaceId,
        after: Option<WorkspaceRegistration>,
    ) -> Result<(), GateError> {
        if after
            .as_ref()
            .is_some_and(|row| self.kernel.indices.workspace_conflicts(row))
        {
            return Err(GateError::AlreadyExists);
        }
        let before = self.kernel.workspace(id);
        self.journal
            .as_mut()
            .expect("live kernel transaction")
            .workspaces
            .entry(id)
            .or_insert_with(|| before.cloned());
        self.kernel.set_workspace(id, after);
        Ok(())
    }

    pub(super) fn put_session(&mut self, id: SessionId, after: Option<SessionRecord>) {
        let before = self.kernel.session(id);
        self.journal
            .as_mut()
            .expect("live kernel transaction")
            .sessions
            .entry(id)
            .or_insert_with(|| before.cloned());
        self.kernel.set_session(id, after);
    }

    pub(super) fn put_proc(
        &mut self,
        id: ProcId,
        after: Option<ProcStateRow>,
    ) -> Result<(), GateError> {
        if let Some(after) = &after {
            let record = &after.record;
            if self.kernel.indices.proc_conflicts(record) {
                return Err(GateError::AlreadyExists);
            }
            if let Some(before) = self.kernel.procs.records.get(&id)
                && (
                    before.session_id,
                    before.host,
                    &before.display_ref,
                    &before.name,
                    before.spawned_by,
                ) != (
                    record.session_id,
                    record.host,
                    &record.display_ref,
                    &record.name,
                    record.spawned_by,
                )
            {
                return Err(GateError::StaleInstance);
            }
            if display_number(&record.display_ref).is_none()
                || self.kernel.session(record.session_id).is_none()
                || record
                    .spawned_by
                    .is_some_and(|parent| !self.kernel.procs.records.contains_key(&parent))
            {
                return Err(invalid_snapshot("invalid process coordinate"));
            }
        }
        self.journal
            .as_mut()
            .expect("live kernel transaction")
            .procs
            .entry(id)
            .or_insert_with(|| self.kernel.proc_row(id));
        self.kernel.set_proc(id, after);
        Ok(())
    }
}

impl Deref for KernelTransaction<'_> {
    type Target = Kernel;

    fn deref(&self) -> &Kernel {
        self.kernel
    }
}

impl Drop for KernelTransaction<'_> {
    fn drop(&mut self) {
        let Some(undo) = self.journal.take() else {
            return;
        };
        let mut procs: Vec<_> = undo.procs.into_iter().collect();
        // Undo child additions before their parents, including forks across Sessions.
        procs.sort_unstable_by_key(|(id, _)| {
            std::cmp::Reverse(self.kernel.procs.records.get(id).map(ProcRecord::depth))
        });
        for (id, before) in procs {
            self.kernel.set_proc(id, before);
        }
        for (id, before) in undo.sessions {
            self.kernel.set_session(id, before);
        }
        for (id, before) in undo.workspaces {
            self.kernel.set_workspace(id, before);
        }
        self.kernel.next_display = undo.display;
    }
}
