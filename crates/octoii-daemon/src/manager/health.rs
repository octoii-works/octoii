//! Write admission and retry timing for each locally owned Session.

use octoii_client::rpc::SessionHealthView;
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
    recovering: std::collections::BTreeSet<SessionId>,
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
                Err(RpcError::Store(reason.clone()))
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

    pub(super) fn failed(&mut self, session: SessionId, error: &RpcError, now: u64) {
        let RpcError::Store(reason) = error else {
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
                        | StoreError::InjectedFault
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

    pub(super) fn retry_due(&self, now: u64) -> Vec<SessionId> {
        self.rows
            .iter()
            .filter_map(|(&session, health)| match health {
                SessionHealth::Degraded { next_retry_ms, .. }
                    if *next_retry_ms <= now && !self.recovering.contains(&session) =>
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
                let now = self.clock.now_ms();
                self.session_health.failed(session, &error, now);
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
        let workspace = row
            .as_ref()
            .and_then(|row| self.kernel.workspace(row.workspace))
            .cloned();
        let store = self.store.prepare_session_store(session)?;
        if !self.session_health.recovering.insert(session) {
            return Err(GateError::Stopping.into());
        }
        let recovered = self
            .unlocked(async move {
                tokio::time::timeout(Duration::from_secs(5), store.recover_procs())
                    .await
                    .map_err(|_| octoii_storage::StoreError::Transient {
                        detail: "Session write recovery timed out".into(),
                    })?
            })
            .await;
        self.session_health.recovering.remove(&session);
        let (canonical_row, procs, generation) = recovered?;
        if self.session_health.rows.get(&session) != Some(&expected)
            || self.kernel.session(session) != row.as_ref()
            || workspace
                .as_ref()
                .is_some_and(|workspace| self.kernel.workspace(workspace.id) != Some(workspace))
            || row.as_ref().is_some_and(|row| row != &canonical_row)
        {
            return Err(GateError::StaleWorkspace.into());
        }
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
        let transient = RpcError::Store(StoreError::Transient {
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

        let fence = RpcError::Store(StoreError::EpochFenced(FenceState::Held {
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
}
