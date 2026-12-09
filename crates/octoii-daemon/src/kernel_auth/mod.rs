//! Synchronous ownership of the canonical kernel and Gate decisions.

pub(crate) mod config_policy;
pub(crate) mod health;
mod host_catalog;
mod settings;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, RwLock},
};

use octoii_core::{
    CallerPrincipal, GateError, HostId, Kernel, KernelDelta, KernelSnapshot, KernelTransaction,
    Operation, ProcClaims, ProcInstance, ProcPolicy, ProcRecord, SessionId, SessionRecord,
    WorkspaceId, WorkspaceRegistration,
};
use tokio::sync::{broadcast, watch};

#[derive(Clone)]
pub(crate) struct KernelAuth(Arc<Authority>);

struct Authority {
    kernel: RwLock<Kernel>,
    publications: Mutex<PublicationState>,
    overview: broadcast::Sender<()>,
}

#[derive(Default)]
struct PublicationState {
    sessions: BTreeMap<SessionId, Option<watch::Sender<()>>>,
    allocating: bool,
}

pub(crate) struct PublicationPermit {
    authority: Arc<Authority>,
    sessions: BTreeSet<SessionId>,
    allocating: bool,
}

impl Drop for PublicationPermit {
    fn drop(&mut self) {
        let mut active = self
            .authority
            .publications
            .lock()
            .expect("publication lock");
        let mut released = Vec::new();
        for session in &self.sessions {
            if let Some(waiters) = active.sessions.remove(session).flatten() {
                released.push(waiters);
            }
        }
        if self.allocating {
            active.allocating = false;
        }
        drop(active);
        drop(released);
    }
}

impl KernelAuth {
    pub(crate) fn new(kernel: Kernel) -> Self {
        Self(Arc::new(Authority {
            kernel: RwLock::new(kernel),
            publications: Mutex::new(PublicationState::default()),
            overview: broadcast::channel(64).0,
        }))
    }

    pub(crate) fn publication_pending(&self, session: SessionId) -> bool {
        self.0
            .publications
            .lock()
            .expect("publication lock")
            .sessions
            .contains_key(&session)
    }

    /// A waiter is notified when the exact Session reservation is released.
    pub(crate) fn observe_publication(&self, session: SessionId) -> Option<watch::Receiver<()>> {
        self.0
            .publications
            .lock()
            .expect("publication lock")
            .sessions
            .get_mut(&session)
            .map(|released| {
                released
                    .get_or_insert_with(|| watch::channel(()).0)
                    .subscribe()
            })
    }

    /// Only one durable publication may claim a Session or display allocation.
    pub(crate) fn reserve_publication(&self, delta: &KernelDelta) -> Option<PublicationPermit> {
        let sessions: BTreeSet<_> = delta
            .sessions()
            .flat_map(|change| [change.before.as_ref(), change.after.as_ref()])
            .flatten()
            .map(|row| row.id)
            .chain(
                delta
                    .procs()
                    .flat_map(|change| [change.before.as_ref(), change.after.as_ref()])
                    .flatten()
                    .map(|row| row.record.session_id),
            )
            .collect();
        self.reserve(sessions, delta.next_display().is_some())
    }

    pub(crate) fn reserve_session(&self, session: SessionId) -> Option<PublicationPermit> {
        self.reserve(BTreeSet::from([session]), false)
    }

    fn reserve(
        &self,
        sessions: BTreeSet<SessionId>,
        allocating: bool,
    ) -> Option<PublicationPermit> {
        let mut active = self.0.publications.lock().expect("publication lock");
        if (allocating && active.allocating)
            || sessions.iter().any(|id| active.sessions.contains_key(id))
        {
            return None;
        }
        active
            .sessions
            .extend(sessions.iter().map(|&id| (id, None)));
        active.allocating |= allocating;
        Some(PublicationPermit {
            authority: self.0.clone(),
            sessions,
            allocating,
        })
    }

    pub(crate) fn inspect<T>(&self, read: impl FnOnce(&Kernel) -> T) -> T {
        read(&self.0.kernel.read().expect("kernel read lock"))
    }

    pub(crate) fn stage<T>(
        &self,
        edit: impl FnOnce(&mut KernelTransaction<'_>) -> Result<T, GateError>,
    ) -> Result<(T, KernelDelta), GateError> {
        let mut core = self.0.kernel.write().expect("kernel write lock");
        let mut tx = core.transaction();
        let outcome = edit(&mut tx)?;
        Ok((outcome, tx.into_delta()?))
    }

    pub(crate) fn mutate<T>(
        &self,
        edit: impl FnOnce(&mut KernelTransaction<'_>) -> Result<T, GateError>,
    ) -> Result<T, GateError> {
        let mut core = self.0.kernel.write().expect("kernel write lock");
        let result = core.mutate(edit)?;
        self.overview_changed();
        Ok(result)
    }

    pub(crate) fn amend_delta(
        &self,
        delta: KernelDelta,
        edit: impl FnOnce(&mut KernelTransaction<'_>) -> Result<(), GateError>,
    ) -> Result<KernelDelta, GateError> {
        self.0
            .kernel
            .write()
            .expect("kernel write lock")
            .amend_delta(delta, edit)
    }

    pub(crate) fn apply_delta(&self, delta: KernelDelta) -> Result<(), GateError> {
        let changed = !delta.is_empty();
        let mut core = self.0.kernel.write().expect("kernel write lock");
        core.apply_delta(delta)?;
        if changed {
            self.overview_changed();
        }
        Ok(())
    }

    pub(crate) fn replace_verified(&self, kernel: Kernel) {
        let mut core = self.0.kernel.write().expect("kernel write lock");
        *core = kernel;
        self.overview_changed();
    }

    pub(crate) fn overview_changed(&self) {
        let _ = self.0.overview.send(());
    }

    pub(crate) fn subscribe_overview(&self) -> broadcast::Receiver<()> {
        self.0.overview.subscribe()
    }

    pub(crate) fn snapshot(&self) -> KernelSnapshot {
        self.inspect(Kernel::snapshot)
    }

    pub(crate) fn host(&self) -> HostId {
        self.inspect(Kernel::host)
    }

    pub(crate) fn proc(&self, instance: ProcInstance) -> Result<ProcRecord, GateError> {
        self.inspect(|core| core.proc(instance).cloned())
    }

    pub(crate) fn session(&self, id: SessionId) -> Option<SessionRecord> {
        self.inspect(|core| core.session(id).cloned())
    }

    pub(crate) fn workspace(&self, id: WorkspaceId) -> Option<WorkspaceRegistration> {
        self.inspect(|core| core.workspace(id).cloned())
    }

    pub(crate) fn policy(&self, instance: ProcInstance) -> Result<ProcPolicy, GateError> {
        self.inspect(|core| core.policy(instance).cloned())
    }

    pub(crate) fn processes(&self) -> impl Iterator<Item = ProcRecord> {
        self.inspect(|core| core.processes().cloned().collect::<Vec<_>>())
            .into_iter()
    }

    pub(crate) fn sessions(&self) -> impl Iterator<Item = SessionRecord> {
        self.inspect(|core| core.sessions().cloned().collect::<Vec<_>>())
            .into_iter()
    }

    pub(crate) fn workspaces(&self) -> impl Iterator<Item = WorkspaceRegistration> {
        self.inspect(|core| core.workspaces().cloned().collect::<Vec<_>>())
            .into_iter()
    }

    pub(crate) fn proc_claims(
        &self,
        instance: ProcInstance,
        expires: u64,
    ) -> Result<ProcClaims, GateError> {
        self.inspect(|core| core.proc_claims(instance, expires))
    }

    pub(crate) fn authorize(
        &self,
        principal: &CallerPrincipal,
        op: Operation,
        now: u64,
    ) -> Result<(), GateError> {
        self.inspect(|core| core.authorize(principal, op, now))
    }

    pub(crate) fn resolve_at(&self, host: HostId, handle: &str) -> Result<ProcRecord, GateError> {
        self.inspect(|core| core.resolve_at(host, handle).cloned())
    }

    pub(crate) fn resolve_at_in_session(
        &self,
        host: HostId,
        handle: &str,
        session: Option<SessionId>,
    ) -> Result<ProcRecord, GateError> {
        self.inspect(|core| core.resolve_at_in_session(host, handle, session).cloned())
    }

    pub(crate) fn is_stopping(&self, instance: ProcInstance) -> bool {
        self.inspect(|core| core.is_stopping(instance))
    }

    pub(crate) fn fence_workspace_relocation(
        &self,
        current: &WorkspaceRegistration,
        destination: &WorkspaceRegistration,
    ) -> Result<(), GateError> {
        self.inspect(|core| core.fence_workspace_relocation(current, destination))
    }

    pub(crate) fn list(
        &self,
        principal: &CallerPrincipal,
        session: Option<SessionId>,
        now: u64,
    ) -> Result<Vec<ProcRecord>, GateError> {
        self.inspect(|core| {
            core.authorize(principal, Operation::ListProcesses, now)?;
            Ok(core
                .processes()
                .filter(|record| session.is_none_or(|session| session == record.session_id))
                .filter(|record| {
                    core.authorize(principal, Operation::ReadProc(record.instance()), now)
                        .is_ok()
                })
                .cloned()
                .collect())
        })
    }
}

/// Serializes catalog replacement and fences execution in its edited Workspace.
#[derive(Clone, Default)]
pub(crate) struct WorkspaceFence(Arc<Mutex<WorkspaceWrites>>);

#[derive(Default)]
struct WorkspaceWrites {
    pending: Option<WorkspaceId>,
    editing: Option<WorkspaceId>,
}

pub(crate) struct WorkspaceEdit(WorkspaceFence);

impl Drop for WorkspaceEdit {
    fn drop(&mut self) {
        self.0.0.lock().expect("workspace fence").editing = None;
    }
}

impl WorkspaceFence {
    pub(crate) fn current(&self) -> Option<WorkspaceId> {
        self.0.lock().expect("workspace fence").pending
    }

    pub(crate) fn is_editing(&self, workspace: WorkspaceId) -> bool {
        self.0.lock().expect("workspace fence").editing == Some(workspace)
    }

    pub(crate) fn set(&self, workspace: Option<WorkspaceId>) {
        self.0.lock().expect("workspace fence").pending = workspace;
    }

    pub(crate) fn reserve(&self, workspace: WorkspaceId) -> Result<WorkspaceEdit, GateError> {
        let mut writes = self.0.lock().expect("workspace fence");
        if writes.editing.is_some() {
            return Err(GateError::Stopping);
        }
        writes.editing = Some(workspace);
        Ok(WorkspaceEdit(self.clone()))
    }
}
