//! Exact linked checkout ownership in the Proc's Session volume.

use octoii_core::MailboxEnvelope;
use octoii_storage::{WorktreeLease, keys::WORKTREE_LEASE_PREFIX};

use super::*;

impl StoreActor {
    pub(crate) async fn worktree_lease(
        &self,
        session: SessionId,
        instance: ProcInstance,
    ) -> Result<Option<WorktreeLease>> {
        self.call(move |store| Box::pin(store.worktree_lease(session, instance)))
            .await
    }

    pub(crate) async fn worktree_leases(&self, session: SessionId) -> Result<Vec<WorktreeLease>> {
        self.call(move |store| Box::pin(store.worktree_leases(session)))
            .await
    }

    pub(crate) async fn write_worktree(
        &self,
        previous: Option<&WorktreeLease>,
        next: Option<&WorktreeLease>,
    ) -> Result<()> {
        let previous = previous.cloned();
        let next = next.cloned();
        self.call(move |store| {
            Box::pin(async move { store.write_worktree(previous.as_ref(), next.as_ref()).await })
        })
        .await
    }
}

impl StateStore {
    async fn worktree_lease(
        &self,
        session: SessionId,
        instance: ProcInstance,
    ) -> Result<Option<WorktreeLease>> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let row = read_lease(&view, session, instance.proc_id).await?;
        if row
            .as_ref()
            .is_some_and(|row| row.instance_gen.get() != instance.instance_gen)
        {
            return Err(octoii_core::GateError::StaleInstance.into());
        }
        Ok(row)
    }

    async fn worktree_leases(&self, session: SessionId) -> Result<Vec<WorktreeLease>> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let mut after = None;
        let mut rows = Vec::new();
        loop {
            let page = view
                .scan_prefix(
                    WORKTREE_LEASE_PREFIX,
                    ScanOrder::Asc,
                    after.as_deref(),
                    PAGE,
                )
                .await?;
            if let Some(blob) = page.cold_gap {
                return Err(StoreError::ColdSegmentUnavailable { blob }.into());
            }
            for (key, value) in page.entries {
                let Some(StoreKey::WorktreeLease(proc)) = StoreKey::decode(&key) else {
                    return Err(invalid_store("invalid Worktree lease key"));
                };
                rows.push(WorktreeLease::decode_at(session.0, proc, &value)?);
            }
            after = page.next_cursor;
            if after.is_none() {
                return Ok(rows);
            }
        }
    }

    async fn write_worktree(
        &self,
        previous: Option<&WorktreeLease>,
        next: Option<&WorktreeLease>,
    ) -> Result<()> {
        let row = next
            .or(previous)
            .ok_or_else(|| invalid_store("missing Worktree lease mutation"))?;
        let session = SessionId(row.session);
        let volume = Volume::Session(row.session);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        if row.host != lease.holder {
            return Err(StoreError::Unauthorized.into());
        }
        let view = self.volumes.open_view(volume).await?;
        let current = read_lease(&view, session, ProcId(row.proc)).await?;
        if current.as_ref() == next {
            return Ok(());
        }
        if current.as_ref() != previous {
            return Err(octoii_core::GateError::InvalidTransition.into());
        }
        let mut batch = self
            .volumes
            .orchestration_batch::<MailboxEnvelope>(session.0, &view)?;
        match next {
            Some(next) => batch.put_worktree(previous, next)?,
            None => batch.remove_worktree(row)?,
        }
        self.volumes
            .commit_orchestration(&lease, batch, Vec::new())
            .await?;
        Ok(())
    }
}

async fn read_lease(
    view: &impl ReadView,
    session: SessionId,
    proc: ProcId,
) -> Result<Option<WorktreeLease>> {
    let key = StoreKey::WorktreeLease(proc.0).encode();
    view.get(&key)
        .await?
        .as_deref()
        .map(|wire| WorktreeLease::decode_at(session.0, proc.0, wire).map_err(Into::into))
        .transpose()
}
