//! Resident admission, durability, and recovery for local Worktree effects.

use octoii_core::{
    GateError, ProcInstance, ProcIsolation, ProcRecord, ProcState, SessionId, WorkspaceRegistration,
};
use octoii_storage::{WorktreeLease, WorktreeLeaseState};

use crate::{
    exec::{ExecContext, Result},
    store::host_error,
};

use super::{
    owned::{CollectedWorktree, lease_instance, workspace},
    service::WorktreeCreation,
};

impl ExecContext {
    pub(crate) async fn create_owned_worktree(
        &self,
        session: SessionId,
        instance: ProcInstance,
        parent: Option<ProcInstance>,
        source: &WorkspaceRegistration,
    ) -> Result<(WorkspaceRegistration, WorktreeLease, WorktreeCreation)> {
        let state = self.clone();
        let source = source.clone();
        // Finish the pin/publication handoff even if the RPC future is
        // cancelled. A dropped result releases the creation permit, and the
        // uninstalled checkout can then be reclaimed from the durable lease.
        tokio::task::spawn_local(async move {
            state
                .finish_owned_creation(session, instance, parent, &source)
                .await
        })
        .await
        .map_err(host_error)?
    }

    async fn finish_owned_creation(
        &self,
        session: SessionId,
        instance: ProcInstance,
        parent: Option<ProcInstance>,
        source: &WorkspaceRegistration,
    ) -> Result<(WorkspaceRegistration, WorktreeLease, WorktreeCreation)> {
        let creation = self
            .worktrees
            .begin_creation(instance)
            .map_err(host_error)?;
        let record = self.check_worktree_start(session, instance, source)?;
        let parent_lease = if let Some(parent) = parent {
            let parent_record = self.kernel.proc(parent)?;
            if matches!(parent_record.isolation, ProcIsolation::Worktree { .. }) {
                let lease = self
                    .store
                    .worktree_lease(parent_record.session_id, parent)
                    .await?
                    .ok_or(GateError::StaleWorkspace)?;
                self.check_worktree_scope(&parent_record, &lease)?;
                Some(lease)
            } else {
                None
            }
        } else {
            None
        };
        let mut previous = self
            .worktrees
            .plan_owned(record, source.clone(), parent_lease, self.clock.now_ms())
            .await
            .map_err(host_error)?;
        self.check_worktree_start(session, instance, source)?;
        self.store.write_worktree(None, Some(&previous)).await?;

        let mut pinned = previous.clone();
        let result = async {
            self.check_worktree_start(session, instance, source)?;
            pinned.checkout_identity = Some(
                self.worktrees
                    .pin_owned(previous.clone())
                    .await
                    .map_err(host_error)?,
            );
            self.check_worktree_start(session, instance, source)?;
            self.store
                .write_worktree(Some(&previous), Some(&pinned))
                .await?;
            previous = pinned.clone();
            self.check_worktree_start(session, instance, source)?;
            let checkout = self
                .worktrees
                .populate_owned(pinned.clone())
                .await
                .map_err(host_error)?;
            self.check_worktree_start(session, instance, source)?;
            let active = WorktreeLease {
                state: WorktreeLeaseState::Active,
                ..pinned.clone()
            };
            self.store
                .write_worktree(Some(&previous), Some(&active))
                .await?;
            Ok::<_, crate::error::DaemonError>((checkout, active))
        }
        .await;
        if let Err(error) = &result {
            // Before Active no native Proc can have used the checkout. The
            // pinned reservation allows immediate local rollback even if a
            // concurrent Stop is waiting for the Session store owner.
            let removed =
                pinned.checkout_identity.is_none() || self.rollback_owned_worktree(&pinned).await;
            if removed
                && self.ensure_session_writer(session).is_ok()
                && let Err(error) = self.store.write_worktree(Some(&previous), None).await
            {
                tracing::debug!(%error, proc = %instance.proc_id, "Worktree reservation removal deferred");
            }
            let mut state = self.clone();
            let outcome = ProcState::Failed {
                reason: error.to_string(),
            };
            if let Err(error) = state.publish_start_or_stop_outcome(instance, outcome).await {
                tracing::debug!(%error, proc = %instance.proc_id, "Worktree launch failure publication deferred");
            }
        }
        result.map(|(checkout, lease)| (checkout, lease, creation))
    }

    fn check_worktree_start(
        &self,
        session: SessionId,
        instance: ProcInstance,
        source: &WorkspaceRegistration,
    ) -> Result<ProcRecord> {
        self.ensure_session_writer(session)?;
        let current = self.kernel.proc(instance)?;
        if self
            .kernel
            .session(session)
            .is_none_or(|row| row.workspace != source.id)
            || self.kernel.workspace(source.id).as_ref() != Some(source)
            || current.session_id != session
            || current.host != self.kernel.host()
            || self.kernel.policy(instance)?.checkout_generation != source.generation
        {
            return Err(GateError::StaleWorkspace.into());
        }
        if current.state != ProcState::Starting || self.kernel.is_stopping(instance) {
            return Err(GateError::Stopping.into());
        }
        Ok(current)
    }

    fn check_worktree_scope(&self, record: &ProcRecord, lease: &WorktreeLease) -> Result<()> {
        let source = workspace(lease);
        self.ensure_session_writer(record.session_id)?;
        let current = self.kernel.proc(record.instance())?;
        if current.session_id.0 != lease.session
            || lease_instance(lease) != record.instance()
            || current.host != self.kernel.host()
            || lease.host.0 != current.host.0
            || !matches!(current.isolation, ProcIsolation::Worktree { .. })
            || self
                .kernel
                .session(current.session_id)
                .is_none_or(|row| row.workspace != source.id)
            || self.kernel.workspace(source.id).is_none_or(|registration| {
                registration != source
                    && (!current.state.is_terminal()
                        || registration.generation <= source.generation)
            })
            || self.kernel.policy(current.instance())?.checkout_generation != source.generation
        {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(())
    }

    pub(crate) async fn collect_owned_worktree(
        &self,
        record: &ProcRecord,
    ) -> Result<Option<CollectedWorktree>> {
        if record.host != self.kernel.host()
            || !matches!(record.isolation, ProcIsolation::Worktree { .. })
            || record.state != (ProcState::Exited { code: Some(0) })
        {
            return Ok(None);
        }
        let Some(lease) = self
            .store
            .worktree_lease(record.session_id, record.instance())
            .await?
        else {
            return Ok(None);
        };
        self.check_worktree_scope(record, &lease)?;
        if !matches!(
            lease.state,
            WorktreeLeaseState::Active | WorktreeLeaseState::Retained { .. }
        ) {
            return Ok(None);
        }
        if record.cwd_hint != lease.path.to_string_lossy() {
            return Err(GateError::StaleWorkspace.into());
        }
        let collected = self
            .worktrees
            .collect_owned(lease.clone())
            .await
            .map_err(host_error)?;
        let current = self
            .store
            .worktree_lease(record.session_id, record.instance())
            .await?;
        self.check_worktree_scope(record, &lease)?;
        if current.as_ref() != Some(&lease) {
            return Err(GateError::StaleInstance.into());
        }
        Ok(collected)
    }

    pub(crate) async fn retain_owned_worktree(
        &self,
        lease: &WorktreeLease,
        now_ms: u64,
        ttl_secs: Option<u64>,
    ) -> Result<()> {
        let record = self.kernel.proc(lease_instance(lease))?;
        self.check_worktree_scope(&record, lease)?;
        if !matches!(lease.state, WorktreeLeaseState::Active) {
            return Err(GateError::InvalidTransition.into());
        }
        self.store
            .write_worktree(Some(lease), Some(&retained_lease(lease, now_ms, ttl_secs)))
            .await
    }

    pub(crate) async fn reap_owned_worktree(
        &self,
        session: SessionId,
        instance: ProcInstance,
    ) -> Result<()> {
        self.ensure_session_writer(session)?;
        let Some(lease) = self.store.worktree_lease(session, instance).await? else {
            return Ok(());
        };
        let record = self.kernel.proc(instance)?;
        self.check_worktree_scope(&record, &lease)?;
        if self.worktrees.creating(instance) || !self.worktree_execution_finished(&record) {
            return Err(GateError::Stopping.into());
        }
        self.reclaim_worktree(lease).await
    }

    /// The caller owes proof that native launch never occurred or the orphan
    /// was actually reaped. No shared lease mutation is required before this
    /// exact holder-local rollback.
    pub(crate) async fn abort_owned_worktree(&self, lease: &WorktreeLease) {
        if self.rollback_owned_worktree(lease).await
            && self.ensure_session_writer(SessionId(lease.session)).is_ok()
            && let Err(error) = self.store.write_worktree(Some(lease), None).await
        {
            tracing::debug!(%error, proc = %lease_instance(lease).proc_id, "aborted Worktree record removal deferred");
        }
    }

    async fn rollback_owned_worktree(&self, lease: &WorktreeLease) -> bool {
        match self.worktrees.reap_owned(lease.clone()).await {
            Ok(()) => true,
            Err(error) => {
                tracing::debug!(%error, proc = %lease_instance(lease).proc_id, "aborted Worktree cleanup deferred");
                false
            }
        }
    }

    async fn reclaim_worktree(&self, lease: WorktreeLease) -> Result<()> {
        self.ensure_session_writer(SessionId(lease.session))?;
        if lease.host.0 != self.kernel.host().0
            || self.worktrees.creating(lease_instance(&lease))
            || self.workspace_pending.is_editing(workspace(&lease).id)
        {
            return Err(GateError::StaleWorkspace.into());
        }
        let reclaiming = WorktreeLease {
            state: WorktreeLeaseState::Reclaiming,
            ..lease.clone()
        };
        self.store
            .write_worktree(Some(&lease), Some(&reclaiming))
            .await?;
        self.worktrees
            .reap_owned(reclaiming.clone())
            .await
            .map_err(host_error)?;
        self.store.write_worktree(Some(&reclaiming), None).await
    }

    pub(crate) async fn maintain_worktrees(&self, now_ms: u64) -> Result<()> {
        if !self
            .worktrees
            .cleanup_due(now_ms)
            .await
            .map_err(host_error)?
        {
            return Ok(());
        }
        let sessions: Vec<_> = self.kernel.sessions().map(|session| session.id).collect();
        for session in sessions {
            if self.ensure_session_writer(session).is_err() {
                continue;
            }
            let leases = match self.store.worktree_leases(session).await {
                Ok(leases) => leases,
                Err(error) => {
                    tracing::debug!(%session, %error, "could not read Session Worktree leases");
                    continue;
                }
            };
            for lease in leases {
                let instance = lease_instance(&lease);
                if lease.host.0 == self.kernel.host().0
                    && !self.worktrees.creating(instance)
                    && let Err(error) = self.maintain_worktree(lease, now_ms).await
                {
                    tracing::debug!(%error, proc = %instance.proc_id, "owned Worktree cleanup deferred");
                }
            }
        }
        Ok(())
    }

    async fn maintain_worktree(&self, lease: WorktreeLease, now_ms: u64) -> Result<()> {
        match lease.state {
            // A crash before Active cannot have launched a process.
            WorktreeLeaseState::Reserved | WorktreeLeaseState::Reclaiming => {
                self.reclaim_worktree(lease).await
            }
            WorktreeLeaseState::Retained {
                expires_ms: Some(expiry),
                ..
            } if now_ms >= expiry => {
                self.reap_owned_worktree(SessionId(lease.session), lease_instance(&lease))
                    .await
            }
            WorktreeLeaseState::Retained { .. } => Ok(()),
            WorktreeLeaseState::Active => {
                let Ok(record) = self.kernel.proc(lease_instance(&lease)) else {
                    return Ok(());
                };
                self.check_worktree_scope(&record, &lease)?;
                // The native launch cannot begin before this exact path is
                // durably installed. With no launch permit, a checkout never
                // installed on the Proc is an interrupted preparation.
                if record.cwd_hint != lease.path.to_string_lossy()
                    && matches!(record.state, ProcState::Starting | ProcState::Unknown)
                {
                    let instance = record.instance();
                    self.reclaim_worktree(lease).await?;
                    return self
                        .clone()
                        .publish_start_or_stop_outcome(
                            instance,
                            ProcState::Failed {
                                reason: "Worktree launch ended before the checkout was installed"
                                    .into(),
                            },
                        )
                        .await
                        .map(drop);
                }
                if !self.worktree_execution_finished(&record) {
                    return Ok(());
                }
                if record.state != (ProcState::Exited { code: Some(0) }) {
                    return self.reclaim_worktree(lease).await;
                }
                if self.collect_owned_worktree(&record).await?.is_none() {
                    return self.reclaim_worktree(lease).await;
                }
                // The mailbox owner commits delivery and Retained together for
                // delegated Procs. An independent Proc has no parent mailbox.
                if record.spawned_by.is_none() {
                    self.retain_owned_worktree(&lease, now_ms, record.budget.idle_ttl_secs)
                        .await?;
                }
                Ok(())
            }
        }
    }
}

pub(crate) fn retained_lease(
    lease: &WorktreeLease,
    now_ms: u64,
    ttl_secs: Option<u64>,
) -> WorktreeLease {
    let published_ms = now_ms.max(lease.created_ms);
    let expires_ms = ttl_secs.map(|ttl| published_ms.saturating_add(ttl.saturating_mul(1_000)));
    WorktreeLease {
        state: WorktreeLeaseState::Retained {
            published_ms,
            expires_ms,
        },
        ..lease.clone()
    }
}
