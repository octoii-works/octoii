use octoii_client::ipc::ApprovalPresenceError;
use octoii_core::agent::{
    ApprovalError, ApprovalIntent, ApprovalKind, ApprovalRequest, InboxItem,
    SignedApprovalResolution, propose_inbox,
};
use siphon_db::ScopeSnapshot;
use siphon_durable::Clock;
use siphon_store::{DeviceId, Permission, RefStore, ScopeId};
use tokio::{sync::watch, time::Instant};

use crate::{ExecutionScope, LocalProfile, Node, Result, session::state_at};

/// An in-process handoff from a host that verified presence for this exact IPC decision.
pub struct ResidentApproval {
    intent: ApprovalIntent,
    scope: ScopeId,
    deadline: Instant,
    connection: watch::Receiver<()>,
}

impl ResidentApproval {
    pub fn new(
        intent: ApprovalIntent,
        scope: ScopeId,
        deadline: Instant,
        connection: watch::Receiver<()>,
    ) -> Self {
        Self {
            intent,
            scope,
            deadline,
            connection,
        }
    }

    fn require_current(&self, scope: ScopeId) -> Result<()> {
        if self.scope != scope {
            return Err(ApprovalError::RequestChanged.into());
        }
        if self.connection.has_changed().is_err() {
            return Err(ApprovalPresenceError::Cancelled.into());
        }
        if Instant::now() >= self.deadline {
            return Err(ApprovalPresenceError::Expired.into());
        }
        Ok(())
    }
}

pub(crate) enum ApprovalSubmission {
    Local(ApprovalIntent),
    ResidentUnverified(ApprovalIntent),
    Resident(ResidentApproval),
}

impl From<ApprovalIntent> for ApprovalSubmission {
    fn from(intent: ApprovalIntent) -> Self {
        Self::Local(intent)
    }
}

impl ApprovalSubmission {
    pub(crate) fn for_resident_operation(
        intent: ApprovalIntent,
        presence: Option<ResidentApproval>,
    ) -> Result<Self> {
        match presence {
            Some(presence) if presence.intent == intent => Ok(Self::Resident(presence)),
            Some(_) => Err(ApprovalError::RequestChanged.into()),
            None => Ok(Self::ResidentUnverified(intent)),
        }
    }

    fn intent(&self) -> &ApprovalIntent {
        match self {
            Self::Local(intent) | Self::ResidentUnverified(intent) => intent,
            Self::Resident(presence) => &presence.intent,
        }
    }

    pub(crate) fn require_current(&self, scope: ScopeId) -> Result<()> {
        if let Self::Resident(presence) = self {
            presence.require_current(scope)?;
        }
        Ok(())
    }
}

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
    approval: &ApprovalSubmission,
) -> Result<InboxItem> {
    approval.require_current(scope.id())?;
    let intent = approval.intent();
    if !authorize_signer(profile, scope.id(), profile.device_id()) {
        return Err(ApprovalError::UnauthorizedSigner.into());
    }
    let state = state_at(scope, snapshot).await?;
    let pending = state
        .pending_approval
        .as_ref()
        .ok_or(ApprovalError::RequestChanged)?;
    intent.validate_request(pending)?;
    if matches!(approval, ApprovalSubmission::ResidentUnverified(_))
        && intent.decision().approves()
        && matches!(&pending.kind, ApprovalKind::ToolCalls(_))
    {
        return Err(ApprovalPresenceError::Rejected.into());
    }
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
    approval.require_current(scope.id())?;
    Ok(InboxItem::ResolveApproval(
        SignedApprovalResolution::issue_managed(
            intent.clone(),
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
    pub async fn current_approval(
        &self,
        thread: &str,
        intent: &ApprovalIntent,
    ) -> Result<(ScopeId, ApprovalRequest)> {
        let profile = self.profile();
        let scope = profile.scope(profile.thread(thread).await?.scope_id)?;
        let snapshot = scope.reader().snapshot().await?;
        let pending = state_at(&scope, &snapshot)
            .await?
            .pending_approval
            .ok_or(ApprovalError::RequestChanged)?;
        intent.validate_request(&pending)?;
        Ok((scope.id(), pending))
    }

    pub(crate) async fn propose_approval(
        &self,
        thread: &str,
        approval: &ApprovalSubmission,
    ) -> Result<bool> {
        let profile = self.profile();
        let scope = profile.scope(profile.thread(thread).await?.scope_id)?;
        approval.require_current(scope.id())?;
        let snapshot = scope.reader().snapshot().await?;
        let now = profile.clock().now_ms();
        let Some(lease) = snapshot.head().and_then(|head| head.lease).filter(|lease| {
            lease.owner != profile.device_id() && now < lease.expires_at.physical_ms
        }) else {
            return Ok(false);
        };
        let item = sign_approval(profile, &scope, &snapshot, lease.epoch, approval).await?;
        approval.require_current(scope.id())?;
        Ok(propose_inbox(&scope, profile.timestamp(), &item)
            .await?
            .is_some())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use octoii_core::agent::{ApprovalDecision, ApprovalResolution};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn resident_approval_is_scoped_to_one_intent_live_connection_and_deadline() {
        let pending = ApprovalRequest {
            id: "approval-1".into(),
            kind: ApprovalKind::ToolCalls(Vec::new()),
            review_reason: None,
        };
        let intent = |decision| {
            ApprovalIntent::new(
                &pending,
                ApprovalResolution {
                    id: pending.id.clone(),
                    decision,
                    answer: None,
                },
            )
            .unwrap()
        };
        let scope = ScopeId([1; 16]);
        let (connected, connection) = watch::channel(());
        let deadline = Instant::now() + Duration::from_secs(5);
        let proof = || {
            ResidentApproval::new(
                intent(ApprovalDecision::Approve),
                scope,
                deadline,
                connection.clone(),
            )
        };
        assert!(matches!(
            ApprovalSubmission::for_resident_operation(
                intent(ApprovalDecision::Always),
                Some(proof())
            ),
            Err(crate::Error::Approval(ApprovalError::RequestChanged))
        ));
        let approval = ApprovalSubmission::for_resident_operation(
            intent(ApprovalDecision::Approve),
            Some(proof()),
        )
        .unwrap();
        approval.require_current(scope).unwrap();
        assert!(matches!(
            approval.require_current(ScopeId([2; 16])),
            Err(crate::Error::Approval(ApprovalError::RequestChanged))
        ));
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(matches!(
            approval.require_current(scope),
            Err(crate::Error::ApprovalPresence(
                ApprovalPresenceError::Expired
            ))
        ));
        drop(connected);
        assert!(matches!(
            approval.require_current(scope),
            Err(crate::Error::ApprovalPresence(
                ApprovalPresenceError::Cancelled
            ))
        ));
    }
}
