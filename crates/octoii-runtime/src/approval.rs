use octoii_core::agent::{
    ApprovalError, ApprovalIntent, InboxItem, SignedApprovalResolution, propose_inbox,
};
use siphon_db::ScopeSnapshot;
use siphon_durable::Clock;
use siphon_store::{DeviceId, Permission, RefStore, ScopeId};

use crate::{ExecutionScope, LocalProfile, Node, Result, session::state_at};

pub(crate) fn authorize_signer(profile: &LocalProfile, scope: ScopeId, signer: DeviceId) -> bool {
    profile.roster(scope).is_ok_and(|roster| {
        roster
            .devices
            .get(&signer)
            .is_some_and(|member| member.permissions.contains(&Permission::Write))
    })
}

pub(crate) async fn sign_approval<R: RefStore>(
    profile: &LocalProfile,
    scope: &ExecutionScope<R>,
    snapshot: &ScopeSnapshot,
    epoch: u64,
    intent: ApprovalIntent,
) -> Result<InboxItem> {
    if !authorize_signer(profile, scope.id(), profile.device_id()) {
        return Err(ApprovalError::UnauthorizedSigner.into());
    }
    let state = state_at(scope, snapshot).await?;
    let pending = state
        .pending_approval
        .as_ref()
        .ok_or(ApprovalError::RequestChanged)?;
    let now = profile.clock().now_ms();
    let lease = snapshot
        .head()
        .and_then(|head| head.lease)
        .filter(|lease| lease.epoch == epoch && now < lease.expires_at.physical_ms)
        .ok_or(ApprovalError::NoActiveEpoch)?;
    let managed = crate::managed_tools::approvals(
        profile,
        scope.id(),
        lease,
        now,
        pending,
        intent.decision(),
    )
    .await?;
    Ok(InboxItem::ResolveApproval(
        SignedApprovalResolution::issue_managed(
            intent,
            pending,
            scope.id(),
            epoch,
            now,
            &profile.sync_signer(),
            managed,
        )?,
    ))
}

impl Node {
    pub(crate) async fn propose_approval(
        &self,
        thread: &str,
        intent: &ApprovalIntent,
    ) -> Result<bool> {
        let profile = self.profile();
        let scope = profile.scope(profile.thread(thread).await?.scope_id)?;
        let snapshot = scope.reader().snapshot().await?;
        let now = profile.clock().now_ms();
        let Some(lease) = snapshot.head().and_then(|head| head.lease).filter(|lease| {
            lease.owner != profile.device_id() && now < lease.expires_at.physical_ms
        }) else {
            return Ok(false);
        };
        let item = sign_approval(profile, &scope, &snapshot, lease.epoch, intent.clone()).await?;
        Ok(propose_inbox(&scope, profile.timestamp(), &item)
            .await?
            .is_some())
    }
}
