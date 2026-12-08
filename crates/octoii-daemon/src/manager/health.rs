//! Write admission and retry timing for each locally owned Session.

use std::{cell::RefCell, collections::BTreeSet};

use crate::error::DaemonError;
use octoii_protocol::rpc::SessionHealthView;
use octoii_storage::{FenceState, StoreError};

use super::*;

const FIRST_RETRY_MS: u64 = 1_000;
const MAX_RETRY_MS: u64 = 30_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SessionHealth {
    Healthy {
        lease_gen: u64,
    },
    Degraded {
        since_ms: u64,
        reason: StoreError,
        attempts: u32,
        next_retry_ms: u64,
    },
    FenceLost {
        observed_at_ms: u64,
        reason: StoreError,
    },
}

impl SessionHealth {
    fn view(&self) -> SessionHealthView {
        match *self {
            Self::Healthy { lease_gen } => SessionHealthView::Healthy { lease_gen },
            Self::Degraded {
                since_ms,
                attempts,
                next_retry_ms,
                ..
            } => SessionHealthView::Degraded {
                since_ms,
                attempts,
                next_retry_ms,
            },
            Self::FenceLost { observed_at_ms, .. } => {
                SessionHealthView::FenceLost { observed_at_ms }
            }
        }
    }
}

pub(super) struct SessionHealthTable {
    writer: [u8; 32],
    rows: BTreeMap<SessionId, SessionHealth>,
    streams: BTreeMap<SessionId, watch::Sender<SessionHealthView>>,
    recovering: Rc<RefCell<BTreeSet<SessionId>>>,
}

struct RecoveryPermit {
    session: SessionId,
    recovering: Rc<RefCell<BTreeSet<SessionId>>>,
}

impl Drop for RecoveryPermit {
    fn drop(&mut self) {
        self.recovering.borrow_mut().remove(&self.session);
    }
}

struct RecoverySnapshot {
    session: SessionId,
    row: Option<SessionRecord>,
    expected: SessionHealth,
    workspaces: BTreeMap<WorkspaceId, WorkspaceRegistration>,
}

impl RecoverySnapshot {
    fn new(
        kernel: &Kernel,
        session: SessionId,
        row: Option<SessionRecord>,
        expected: SessionHealth,
    ) -> Self {
        let workspace =
            |registration: &WorkspaceRegistration| (registration.id, registration.clone());
        // Catalog recovery may discover a Session whose local row has not been installed.
        let workspaces = match &row {
            Some(row) => kernel
                .workspace(row.workspace)
                .into_iter()
                .map(workspace)
                .collect(),
            None => kernel.workspaces().map(workspace).collect(),
        };
        Self {
            session,
            row,
            expected,
            workspaces,
        }
    }

    fn check_current(&self, kernel: &Kernel, health: &SessionHealthTable) -> Result<()> {
        if health.rows.get(&self.session) != Some(&self.expected)
            || kernel.session(self.session) != self.row.as_ref()
            || self
                .row
                .as_ref()
                .is_some_and(|row| !self.workspace_matches(kernel, row.workspace))
        {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(())
    }

    fn check_canonical(&self, kernel: &Kernel, canonical: &SessionRecord) -> Result<()> {
        // The verified head can update metadata for the same Session and Workspace.
        if canonical.id != self.session
            || self
                .row
                .as_ref()
                .is_some_and(|row| row.workspace != canonical.workspace)
            || !self.workspace_matches(kernel, canonical.workspace)
        {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(())
    }

    fn workspace_matches(&self, kernel: &Kernel, id: WorkspaceId) -> bool {
        self.workspaces
            .get(&id)
            .is_some_and(|workspace| kernel.workspace(id) == Some(workspace))
    }
}

pub(super) struct LocalOutcome {
    pub(super) session: SessionId,
    pub(super) status: ProcState,
    pub(super) reconcile: bool,
}

const INITIAL: SessionHealth = SessionHealth::Healthy { lease_gen: 0 };

impl SessionHealthTable {
    pub(super) fn new(writer: [u8; 32]) -> Self {
        Self {
            writer,
            rows: BTreeMap::new(),
            streams: BTreeMap::new(),
            recovering: Default::default(),
        }
    }

    fn observe(&mut self, session: SessionId) -> watch::Receiver<SessionHealthView> {
        let current = self.rows.get(&session).unwrap_or(&INITIAL).view();
        self.streams
            .entry(session)
            .or_insert_with(|| watch::channel(current).0)
            .subscribe()
    }

    pub(super) fn check(&self, session: SessionId) -> Result<()> {
        match self.rows.get(&session).unwrap_or(&INITIAL) {
            SessionHealth::Healthy { .. } => Ok(()),
            SessionHealth::Degraded { reason, .. } | SessionHealth::FenceLost { reason, .. } => {
                Err(DaemonError::Store(reason.clone()))
            }
        }
    }

    pub(super) fn is_degraded(&self, session: SessionId) -> bool {
        matches!(
            self.rows.get(&session),
            Some(SessionHealth::Degraded { .. })
        )
    }

    pub(super) fn healthy(&mut self, session: SessionId, lease_gen: u64) {
        if !matches!(
            self.rows.get(&session),
            Some(SessionHealth::FenceLost { .. })
        ) {
            self.replace(session, SessionHealth::Healthy { lease_gen });
        }
    }

    pub(super) fn failed(&mut self, session: SessionId, error: &DaemonError, now: u64) {
        let DaemonError::Store(reason) = error else {
            return;
        };
        if matches!(
            self.rows.get(&session),
            Some(SessionHealth::FenceLost { .. })
        ) {
            return;
        }
        let health = if matches!(
            reason,
            StoreError::EpochFenced(FenceState::Held { holder, .. }) if holder.0 != self.writer
        ) {
            SessionHealth::FenceLost {
                observed_at_ms: now,
                reason: reason.clone(),
            }
        } else {
            let (since_ms, attempts) = match self.rows.get(&session) {
                Some(SessionHealth::Degraded {
                    since_ms,
                    attempts,
                    next_retry_ms,
                    ..
                }) => {
                    if now < *next_retry_ms {
                        return;
                    }
                    (*since_ms, attempts.saturating_add(1))
                }
                _ if matches!(
                    reason,
                    StoreError::EpochFenced(_)
                        | StoreError::Persistence { .. }
                        | StoreError::Transient { .. }
                        | StoreError::HeadConflict { .. }
                        | StoreError::EngineClosed
                ) =>
                {
                    (now, 0)
                }
                _ => return,
            };
            let delay = (FIRST_RETRY_MS << attempts.min(5)).min(MAX_RETRY_MS);
            SessionHealth::Degraded {
                since_ms,
                reason: reason.clone(),
                attempts,
                next_retry_ms: now.saturating_add(delay),
            }
        };
        self.replace(session, health);
    }

    fn begin_recovery(&self, session: SessionId) -> Result<RecoveryPermit> {
        if !self.recovering.borrow_mut().insert(session) {
            return Err(StoreError::Transient {
                detail: "Session write recovery is already in progress".into(),
            }
            .into());
        }
        Ok(RecoveryPermit {
            session,
            recovering: self.recovering.clone(),
        })
    }

    pub(super) fn retry_due(&self, now: u64) -> Vec<SessionId> {
        let recovering = self.recovering.borrow();
        self.rows
            .iter()
            .filter_map(|(&session, health)| match health {
                SessionHealth::Degraded { next_retry_ms, .. }
                    if *next_retry_ms <= now && !recovering.contains(&session) =>
                {
                    Some(session)
                }
                _ => None,
            })
            .collect()
    }

    fn replace(&mut self, session: SessionId, health: SessionHealth) {
        if self.rows.get(&session).unwrap_or(&INITIAL) != &health {
            tracing::debug!(%session, ?health, "Session write health changed");
            if let Some(stream) = self.streams.get(&session) {
                stream.send_if_modified(|current| {
                    let view = health.view();
                    if *current == view {
                        return false;
                    }
                    *current = view;
                    true
                });
            }
            self.rows.insert(session, health);
        }
    }
}

impl State {
    pub(super) fn ensure_session_writer(&self, session: SessionId) -> Result<()> {
        if let Some(row) = self.kernel.session(session) {
            self.ensure_workspace_writer(row.workspace)?;
        }
        self.session_health.check(session)
    }
    pub(super) fn ensure_workspace_writer(&self, workspace: WorkspaceId) -> Result<()> {
        if self.workspace_pending == Some(workspace) {
            return self.ensure_writer();
        }
        Ok(())
    }
}

pub(super) fn replace_session_procs(
    snapshot: &mut KernelSnapshot,
    session: SessionId,
    rows: crate::state::SessionProcs,
) {
    let mut previous = std::collections::BTreeSet::new();
    snapshot.processes.retain(|row| {
        if row.session_id != session {
            return true;
        }
        previous.insert(row.instance());
        false
    });
    snapshot
        .policies
        .retain(|row| !previous.contains(&row.instance));
    snapshot.stopping.retain(|row| !previous.contains(row));
    snapshot.processes.extend(rows.processes);
    snapshot.policies.extend(rows.policies);
    snapshot.stopping.extend(rows.stopping);
    snapshot.next_display = snapshot.next_display.max(rows.next_display);
}

impl State {
    pub(super) async fn retry_local_outcomes(&mut self) {
        let ready = self
            .local_outcomes
            .iter()
            .filter_map(|(&instance, outcome)| {
                self.kernel.proc(instance).ok()?;
                self.ensure_session_writer(outcome.session).ok()?;
                Some((instance, outcome.status.clone(), outcome.reconcile))
            })
            .collect::<Vec<_>>();
        for (instance, status, reconcile) in ready {
            if let Err(error) = self.finish_local_outcome(instance, status, reconcile).await {
                tracing::debug!(%error, proc = %instance.proc_id, "retrying Proc outcome publication");
            }
        }
    }
}

impl LockedState<'_> {
    pub(super) async fn recover_write_health(&mut self, now: u64) {
        if self.workspace_pending.is_some() {
            let recovery = (|| {
                let mut snapshot = self.kernel.snapshot();
                snapshot.workspaces = self.store.load_workspaces()?;
                self.kernel = Kernel::rehydrate(snapshot)?;
                self.recover_workspace_relocation(now)
            })();
            match recovery {
                Ok(()) => self.workspace_pending = None,
                Err(error) => tracing::debug!(%error, "Workspace registry recovery deferred"),
            }
        }

        // Bound per-tick recovery work. Sessions whose retry is scheduled
        // later remain eligible for reads and do not delay other sessions.
        for session in self.session_health.retry_due(now).into_iter().take(1) {
            let expected = self.session_health.rows[&session].clone();
            let row = self.kernel.session(session).cloned();
            if row.is_none() {
                match self.store.load_session_index().await {
                    Ok(index) if !index.contains(&session) => {
                        self.session_health.rows.remove(&session);
                        self.local_outcomes
                            .retain(|_, outcome| outcome.session != session);
                        continue;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let now = self.clock.now_ms();
                        self.session_health.failed(session, &error, now);
                        continue;
                    }
                }
            }
            if let Err(error) = self.recover_session(session, row, expected, false).await {
                tracing::debug!(%session, %error, "Session write recovery deferred");
            }
        }
    }

    async fn recover_session(
        &mut self,
        session: SessionId,
        row: Option<SessionRecord>,
        expected: SessionHealth,
        explicit: bool,
    ) -> Result<SessionHealthView> {
        let _permit = self.session_health.begin_recovery(session)?;
        let snapshot = RecoverySnapshot::new(&self.kernel, session, row, expected);
        let recovered = match self.store.prepare_session_store(session) {
            Ok(store) => {
                self.unlocked(async move {
                    tokio::time::timeout(Duration::from_secs(5), store.recover_procs())
                        .await
                        .map_err(|_| StoreError::Transient {
                            detail: "Session write recovery timed out".into(),
                        })?
                })
                .await
            }
            Err(error) => Err(error),
        };

        snapshot.check_current(&self.kernel, &self.session_health)?;
        if let Some(row) = &snapshot.row {
            self.ensure_workspace_writer(row.workspace)?;
        }

        let (canonical_row, procs, generation) = match recovered {
            Ok(recovered) => recovered,
            Err(error) => {
                let now = self.clock.now_ms();
                self.session_health.failed(session, &error, now);
                return Err(error);
            }
        };
        snapshot.check_canonical(&self.kernel, &canonical_row)?;
        self.ensure_workspace_writer(canonical_row.workspace)?;
        let old = self.kernel.snapshot();
        let mut next = old.clone();
        next.sessions.retain(|row| row.id != session);
        next.sessions.push(canonical_row);
        replace_session_procs(&mut next, session, procs);
        self.install_published_kernel(&old, Kernel::rehydrate(next)?);
        let state = &mut **self;
        state.local_outcomes.retain(|instance, outcome| {
            outcome.session != session || state.kernel.proc(*instance).is_ok()
        });
        let health = SessionHealth::Healthy {
            lease_gen: generation,
        };
        if explicit {
            self.session_health.replace(session, health.clone());
        } else {
            self.session_health.healthy(session, generation);
        }
        Ok(health.view())
    }
}

impl ProcManager {
    pub(crate) async fn observe_session_health(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
    ) -> Result<watch::Receiver<SessionHealthView>> {
        let mut state = self.state.lock().await;
        state
            .kernel
            .authorize(principal, Operation::ReadSession(session), self.now())?;
        state
            .kernel
            .session(session)
            .ok_or(GateError::UnknownSession)?;
        Ok(state.session_health.observe(session))
    }

    pub(crate) async fn authorize_session_health(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
    ) -> Result<()> {
        let state = self.state.lock().await;
        state
            .kernel
            .authorize(principal, Operation::ReadSession(session), self.now())?;
        state
            .kernel
            .session(session)
            .ok_or(GateError::UnknownSession)?;
        Ok(())
    }

    pub(crate) async fn recover_session_writer(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
    ) -> Result<SessionHealthView> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let state = self.state.clone();
        // Complete the exact lease check even if the caller disconnects.
        tokio::task::spawn_local(async move {
            let mut state = LockedState::lock(&state).await;
            let row = state
                .kernel
                .session(session)
                .ok_or(GateError::UnknownSession)?
                .clone();
            state.ensure_workspace_writer(row.workspace)?;
            let health = state
                .session_health
                .rows
                .get(&session)
                .unwrap_or(&INITIAL)
                .clone();
            if matches!(health, SessionHealth::Healthy { .. }) {
                return Ok(health.view());
            }
            state
                .recover_session(session, Some(row), health, true)
                .await
        })
        .await
        .map_err(host_error)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_storage::{HlcTimestamp, HostId};

    #[test]
    fn transient_retry_is_bounded_and_fence_loss_is_session_local() {
        let first = SessionId([1; 16]);
        let second = SessionId([2; 16]);
        let mut health = SessionHealthTable::new([1; 32]);
        let transient = DaemonError::Store(StoreError::Transient {
            detail: "offline".into(),
        });
        health.failed(first, &transient, 100);
        assert!(health.check(first).is_err());
        assert!(health.check(second).is_ok());
        assert!(health.retry_due(1_099).is_empty());
        assert_eq!(health.retry_due(1_100), vec![first]);
        health.failed(first, &transient, 1_100);
        assert!(health.retry_due(3_099).is_empty());
        assert_eq!(health.retry_due(3_100), vec![first]);
        let mut due = 3_100;
        for delay in [4_000, 8_000, 16_000, 30_000, 30_000, 30_000] {
            health.failed(first, &transient, due);
            assert!(health.retry_due(due + delay - 1).is_empty());
            due += delay;
            assert_eq!(health.retry_due(due), vec![first]);
        }
        health.healthy(first, 3);
        assert!(health.check(first).is_ok());

        let fence = DaemonError::Store(StoreError::EpochFenced(FenceState::Held {
            holder: HostId([2; 32]),
            epoch: 4,
            expires_hlc: HlcTimestamp {
                physical_ms: 50_000,
                logical: 0,
                node_id: 0,
            },
        }));
        health.failed(first, &fence, due + 1);
        health.healthy(first, 4);
        assert!(health.check(first).is_err());
        assert!(health.check(second).is_ok());
        assert!(health.retry_due(u64::MAX).is_empty());
    }

    #[test]
    fn canonical_title_may_change_while_the_local_scope_is_unchanged() {
        let session = SessionId([1; 16]);
        let workspace = WorkspaceId([2; 16]);
        let other = WorkspaceId([3; 16]);
        let registration = |id, root: &str, inode| WorkspaceRegistration {
            id,
            root: root.into(),
            generation: 1,
            identity: octoii_core::WorkspaceIdentity { device: 1, inode },
        };
        let previous = SessionRecord {
            id: session,
            workspace,
            title: "Cached title".into(),
            created_ms: 1,
        };
        let mut kernel_rows = Kernel::new(octoii_core::HostId([4; 32])).snapshot();
        kernel_rows
            .workspaces
            .push(registration(workspace, "/current", 1));
        kernel_rows
            .workspaces
            .push(registration(other, "/other", 2));
        kernel_rows.sessions.push(previous.clone());
        let kernel = Kernel::rehydrate(kernel_rows.clone()).unwrap();

        let mut health = SessionHealthTable::new([4; 32]);
        let unobserved = DaemonError::Store(StoreError::EpochFenced(FenceState::Unobserved));
        health.failed(session, &unobserved, 10);
        let snapshot = RecoverySnapshot::new(
            &kernel,
            session,
            Some(previous.clone()),
            health.rows[&session].clone(),
        );
        let canonical = SessionRecord {
            title: "Verified foreign title".into(),
            ..previous
        };
        assert!(snapshot.check_current(&kernel, &health).is_ok());
        assert!(snapshot.check_canonical(&kernel, &canonical).is_ok());

        let changed_binding = SessionRecord {
            workspace: other,
            ..canonical.clone()
        };
        assert!(matches!(
            snapshot.check_canonical(&kernel, &changed_binding),
            Err(DaemonError::Gate(GateError::StaleWorkspace)),
        ));

        let mut changed_local = kernel_rows.clone();
        changed_local.sessions[0].title = "Local metadata changed while waiting".into();
        assert!(matches!(
            snapshot.check_current(&Kernel::rehydrate(changed_local).unwrap(), &health),
            Err(DaemonError::Gate(GateError::StaleWorkspace)),
        ));

        kernel_rows.workspaces[0].generation += 1;
        let relocated = Kernel::rehydrate(kernel_rows).unwrap();
        assert!(matches!(
            snapshot.check_current(&relocated, &health),
            Err(DaemonError::Gate(GateError::StaleWorkspace)),
        ));
        assert!(matches!(
            snapshot.check_canonical(&relocated, &canonical),
            Err(DaemonError::Gate(GateError::StaleWorkspace)),
        ));
    }

    #[test]
    fn observed_foreign_fence_promotes_unobserved_before_retry_and_sticks() {
        let session = SessionId([1; 16]);
        let mut health = SessionHealthTable::new([4; 32]);
        let mut updates = health.observe(session);
        let unobserved = DaemonError::Store(StoreError::EpochFenced(FenceState::Unobserved));
        health.failed(session, &unobserved, 10);
        assert_eq!(
            *updates.borrow_and_update(),
            SessionHealthView::Degraded {
                since_ms: 10,
                attempts: 0,
                next_retry_ms: 1_010,
            }
        );

        let foreign = StoreError::EpochFenced(FenceState::Held {
            holder: HostId([5; 32]),
            epoch: 7,
            expires_hlc: HlcTimestamp {
                physical_ms: 20_000,
                logical: 0,
                node_id: 0,
            },
        });
        health.failed(session, &DaemonError::Store(foreign.clone()), 20);
        assert_eq!(
            *updates.borrow_and_update(),
            SessionHealthView::FenceLost { observed_at_ms: 20 }
        );

        health.failed(session, &unobserved, 32_000);
        health.healthy(session, 8);
        assert!(
            matches!(health.check(session), Err(DaemonError::Store(error)) if error == foreign)
        );
        assert!(!updates.has_changed().unwrap());
        assert!(health.retry_due(u64::MAX).is_empty());
    }

    #[test]
    fn cancelling_recovery_releases_only_its_session_permit() {
        super::super::test_hub::run_native_fixture(|| async {
            let profile_path = tempfile::tempdir().unwrap();
            let checkout = tempfile::tempdir().unwrap();
            let profile = crate::LocalProfile::init(profile_path.path())
                .await
                .unwrap();
            let runtime = Rc::new(
                ProcManager::open(&profile, profile_path.path().join("fixture.sock"), None)
                    .await
                    .unwrap(),
            );
            let human = CallerPrincipal::human_root();
            let SyscallReply::Workspace(workspace) = runtime
                .call(
                    &human,
                    Syscall::WorkspaceRegister {
                        path: checkout.path().to_owned(),
                        id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected Workspace");
            };
            let mut ids = Vec::new();
            for title in ["Cancelled recovery", "Independent recovery"] {
                let SyscallReply::Session(row) = runtime
                    .call(
                        &human,
                        Syscall::SessionCreate {
                            workspace: workspace.id,
                            title: title.into(),
                        },
                    )
                    .await
                    .unwrap()
                else {
                    panic!("expected Session");
                };
                ids.push(row.id);
            }
            let [session, other] = ids.try_into().expect("two Sessions");
            let other_permit = {
                let mut state = runtime.state.lock().await;
                let unobserved =
                    DaemonError::Store(StoreError::EpochFenced(FenceState::Unobserved));
                state.session_health.failed(session, &unobserved, 1);
                state.session_health.failed(other, &unobserved, 1);
                state.session_health.begin_recovery(other).unwrap()
            };

            let (started, waiting) = tokio::sync::oneshot::channel();
            let state = runtime.state.clone();
            let recovering = tokio::task::spawn_local(async move {
                let mut state = LockedState::lock(&state).await;
                let _permit = state.session_health.begin_recovery(session).unwrap();
                state
                    .unlocked(async move {
                        started.send(()).unwrap();
                        std::future::pending::<()>().await;
                    })
                    .await;
            });
            waiting.await.unwrap();

            assert!(matches!(
                runtime.recover_session_writer(&human, session).await,
                Err(DaemonError::Store(StoreError::Transient { .. })),
            ));
            {
                let state = runtime.state.lock().await;
                assert!(state.session_health.retry_due(u64::MAX).is_empty());
                assert!(matches!(
                    state.session_health.check(session),
                    Err(DaemonError::Store(StoreError::EpochFenced(
                        FenceState::Unobserved
                    ))),
                ));
            }

            recovering.abort();
            assert!(recovering.await.unwrap_err().is_cancelled());
            assert_eq!(
                runtime
                    .state
                    .lock()
                    .await
                    .session_health
                    .retry_due(u64::MAX),
                [session]
            );
            assert!(matches!(
                runtime.recover_session_writer(&human, session).await,
                Ok(SessionHealthView::Healthy { .. }),
            ));
            assert!(matches!(
                runtime.recover_session_writer(&human, other).await,
                Err(DaemonError::Store(StoreError::Transient { .. })),
            ));
            drop(other_permit);
            assert_eq!(
                runtime
                    .state
                    .lock()
                    .await
                    .session_health
                    .retry_due(u64::MAX),
                [other]
            );
        });
    }
}
