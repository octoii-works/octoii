use octoii_client::ipc::ApprovalPresenceError;
use octoii_core::{
    agent::{
        ApprovalError, ApprovalIntent, ApprovalKind, ApprovalRequest, InboxItem, SecretRequestMode,
        SignedApprovalResolution, propose_inbox,
    },
    secrets::{Redacted, collection_id},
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

pub(crate) struct ApprovalSubmission {
    origin: ApprovalOrigin,
    collected: Option<Redacted<String>>,
}

enum ApprovalOrigin {
    Local(ApprovalIntent),
    EmbeddedCollection(ApprovalIntent, watch::Receiver<()>),
    ResidentUnverified(ApprovalIntent),
    Resident(ResidentApproval),
}

impl From<ApprovalIntent> for ApprovalSubmission {
    fn from(intent: ApprovalIntent) -> Self {
        Self {
            origin: ApprovalOrigin::Local(intent),
            collected: None,
        }
    }
}

impl ApprovalSubmission {
    pub(crate) fn for_embedded_collection(
        intent: ApprovalIntent,
        connection: watch::Receiver<()>,
    ) -> Self {
        Self {
            origin: ApprovalOrigin::EmbeddedCollection(intent, connection),
            collected: None,
        }
    }

    pub(crate) fn for_resident_operation(
        intent: ApprovalIntent,
        presence: Option<ResidentApproval>,
    ) -> Result<Self> {
        let origin = match presence {
            Some(presence) if presence.intent == intent => ApprovalOrigin::Resident(presence),
            Some(_) => return Err(ApprovalError::RequestChanged.into()),
            None => ApprovalOrigin::ResidentUnverified(intent),
        };
        Ok(Self {
            origin,
            collected: None,
        })
    }

    pub(crate) fn collect(mut self, value: Redacted<String>) -> Result<Self> {
        if !matches!(
            self.origin,
            ApprovalOrigin::EmbeddedCollection(..) | ApprovalOrigin::Resident(_)
        ) {
            return Err(ApprovalPresenceError::Rejected.into());
        }
        if value.with(String::is_empty) || !self.intent().approves() {
            return Err(ApprovalError::InvalidToolCredentials.into());
        }
        self.collected = Some(value);
        Ok(self)
    }

    fn intent(&self) -> &ApprovalIntent {
        match &self.origin {
            ApprovalOrigin::Local(intent)
            | ApprovalOrigin::EmbeddedCollection(intent, _)
            | ApprovalOrigin::ResidentUnverified(intent) => intent,
            ApprovalOrigin::Resident(presence) => &presence.intent,
        }
    }

    pub(crate) fn require_current(&self, scope: ScopeId) -> Result<()> {
        match &self.origin {
            ApprovalOrigin::Resident(presence) => presence.require_current(scope),
            ApprovalOrigin::EmbeddedCollection(_, connection)
                if connection.has_changed().is_err() =>
            {
                Err(ApprovalPresenceError::Cancelled.into())
            }
            _ => Ok(()),
        }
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
    hub: Option<&crate::HubClient>,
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
    if matches!(approval.origin, ApprovalOrigin::ResidentUnverified(_))
        && intent.approves()
        && pending.kind.requires_presence()
    {
        return Err(ApprovalPresenceError::Rejected.into());
    }
    let now = profile.clock().now_ms();
    let lease = snapshot
        .head()
        .and_then(|head| head.lease)
        .filter(|lease| lease.epoch == epoch && now < lease.expires_at.physical_ms)
        .ok_or(ApprovalError::NoActiveEpoch)?;
    let managed =
        crate::managed_tools::approvals(profile, scope.id(), lease, now, pending, intent).await?;
    approval.require_current(scope.id())?;
    let signed = SignedApprovalResolution::issue_managed(
        intent.clone(),
        pending,
        scope.id(),
        epoch,
        now,
        &profile.sync_signer(),
        managed,
    )?;
    match (
        &pending.kind,
        intent.approves(),
        approval.collected.as_ref(),
    ) {
        (
            ApprovalKind::SecretRequest {
                mode: SecretRequestMode::CollectNew,
                label,
                ..
            },
            true,
            Some(value),
        ) => {
            let shared_vault = if lease.owner == profile.device_id() {
                None
            } else {
                Some(hub.ok_or(crate::Error::InvalidService(
                    "cross-device collection requires a shared Secrets coordinator",
                ))?)
            };
            crate::services::bearer_header(value)
                .map_err(|_| crate::Error::InvalidService("invalid bearer credential"))?;
            let collection =
                collection_id(scope.id(), intent.request_digest(), profile.device_id());
            if let Some(hub) = shared_vault {
                profile.sync_secrets(hub).await?;
                approval.require_current(scope.id())?;
            }
            profile
                .stage_collected_secret(label, collection, value.clone())
                .await?;
            if let Some(hub) = shared_vault {
                // Publish through the independently authorized Secrets scope before
                // exposing the signed thread proposal to the lease holder.
                profile.sync_secrets(hub).await?;
            }
        }
        (
            ApprovalKind::SecretRequest {
                mode: SecretRequestMode::CollectNew,
                ..
            },
            true,
            None,
        )
        | (_, _, Some(_)) => return Err(ApprovalError::InvalidToolCredentials.into()),
        _ => {}
    }
    approval.require_current(scope.id())?;
    Ok(InboxItem::ResolveApproval(signed))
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
        let item = sign_approval(
            profile,
            &scope,
            &snapshot,
            lease.epoch,
            approval,
            self.hub_client(),
        )
        .await?;
        approval.require_current(scope.id())?;
        Ok(propose_inbox(&scope, profile.timestamp(), &item)
            .await?
            .is_some())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use octoii_core::agent::{ApprovalDecision, ApprovalKind};

    use super::*;

    #[tokio::test]
    async fn collect_new_peer_requires_a_coordinated_secrets_commit() {
        use crate::hub::tests::{TestHub, serve_sync_tcp};
        use octoii_core::{
            agent::{AgentPhase, AgentState, Invocation, ToolApprovalRequirement, ToolEffectInput},
            declarations::ToolCaller,
            llm::ToolCall,
            permissions::{Effect, Mode, Writes},
            routing::DeviceSelector,
            schema::{Audience, STATE, encode},
        };
        use serde_json::json;
        use siphon_store::{Durability, Lease};
        use tokio::net::TcpListener;

        let directory = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(&directory.path().join("owner"))
            .await
            .unwrap();
        let thread = owner
            .create_thread(octoii_client::NewThread {
                title: "Peer collection".into(),
                model: "fixture/none".into(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let member_dir = directory.path().join("member");
        let device = LocalProfile::device_request(&member_dir, "member".into()).unwrap();
        let grant = owner.add_device(&device).await.unwrap();
        let member = LocalProfile::join(&member_dir, grant, owner.authority_id())
            .await
            .unwrap();

        let consumer = "fixture.publish @ https://example.test";
        let request = ApprovalRequest {
            id: "approval-peer".into(),
            kind: ApprovalKind::SecretRequest {
                call: Box::new(ToolEffectInput {
                    call: ToolCall {
                        id: "request-peer".into(),
                        name: "secret.request".into(),
                        arguments: json!({"label":"peer","purpose":"publish","consumer":consumer,"mode":"collect_new"}),
                    },
                    selector: DeviceSelector::Local,
                    caller: ToolCaller::OctoiiNative,
                    invocation: Invocation::Host,
                    writes: Writes::Workspace,
                    mode: Mode::Default,
                    approval_requirement: Some(
                        ToolApprovalRequirement::new(&Effect::RequestSecret, None).unwrap(),
                    ),
                    managed_approval: None,
                    approval: None,
                    idempotency: None,
                    audience: Audience::Root,
                    workspace_id: None,
                }),
                label: "peer".into(),
                purpose: "publish".into(),
                consumer: consumer.into(),
                mode: SecretRequestMode::CollectNew,
            },
            review_reason: None,
        };
        let intent = ApprovalIntent::respond(&request, ApprovalDecision::Approve, None).unwrap();
        let collection =
            collection_id(thread.scope_id, intent.request_digest(), member.device_id());
        let mut state = AgentState::default();
        state.phase = AgentPhase::WaitingApproval;
        state.pending_approval = Some(request);
        let owner_scope = owner.scope(thread.scope_id).unwrap();
        let mut tx = owner_scope.begin().await.unwrap();
        tx.put(STATE, encode(&state).unwrap()).unwrap();
        let at = owner.commit_time(tx.snapshot()).unwrap();
        let epoch = tx.snapshot().head().unwrap().epoch + 1;
        owner_scope
            .commit_lease(
                tx,
                at,
                Lease {
                    epoch,
                    owner: owner.device_id(),
                    expires_at: siphon_store::HlcTimestamp {
                        physical_ms: at.physical_ms + 10_000,
                        ..at
                    },
                },
                Durability::FullSync,
            )
            .await
            .unwrap();

        let hub = TestHub::provision(&owner).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = crate::HubClient::tcp(listener.local_addr().unwrap());
        let exercise = async {
            owner.sync(&client).await.unwrap();
            member.sync(&client).await.unwrap();
            let scope = member.scope(thread.scope_id).unwrap();
            let snapshot = scope.reader().snapshot().await.unwrap();
            let value = "peer-collect-sentinel";
            let (_connected, connection) = watch::channel(());
            let approval = ApprovalSubmission::for_embedded_collection(intent, connection)
                .collect(value.into())
                .unwrap();
            assert!(matches!(
                sign_approval(&member, &scope, &snapshot, epoch, &approval, None).await,
                Err(crate::Error::InvalidService(
                    "cross-device collection requires a shared Secrets coordinator"
                ))
            ));
            let accepted =
                sign_approval(&member, &scope, &snapshot, epoch, &approval, Some(&client))
                    .await
                    .unwrap();
            assert!(!serde_json::to_string(&accepted).unwrap().contains(value));
            assert!(owner.secret_names().await.unwrap().is_empty());
            owner
                .finalize_collected_secret("peer", collection, Some(&client))
                .await
                .unwrap();
            assert_eq!(
                owner.secret("peer").await.unwrap().unwrap().value,
                value.into()
            );
            member.sync_secrets(&client).await.unwrap();
            assert_eq!(member.secret_names().await.unwrap(), ["peer"]);
        };
        tokio::select! {
            _ = Box::pin(exercise) => {},
            failure = Box::pin(serve_sync_tcp(listener, &hub)) => panic!("hub stopped: {failure:?}"),
        }
    }

    #[test]
    fn collect_new_embedded_cancels_when_its_submission_is_dropped() {
        let request = ApprovalRequest {
            id: "approval-1".into(),
            kind: ApprovalKind::Question {
                call_id: "call".into(),
                tool_name: "thread.ask".into(),
                prompt: "Continue?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_custom: true,
            },
            review_reason: None,
        };
        let (connected, connection) = watch::channel(());
        let intent = ApprovalIntent::respond(&request, ApprovalDecision::Approve, None).unwrap();
        let approval = ApprovalSubmission::for_embedded_collection(intent, connection);
        let scope = ScopeId([1; 16]);
        approval.require_current(scope).unwrap();
        drop(connected);
        assert!(matches!(
            approval.require_current(scope),
            Err(crate::Error::ApprovalPresence(
                ApprovalPresenceError::Cancelled
            ))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn resident_approval_is_scoped_to_one_intent_live_connection_and_deadline() {
        let pending = ApprovalRequest {
            id: "approval-1".into(),
            kind: ApprovalKind::Question {
                call_id: "call".into(),
                tool_name: "thread.ask".into(),
                prompt: "Continue?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_custom: true,
            },
            review_reason: None,
        };
        let intent = |decision| ApprovalIntent::respond(&pending, decision, None).unwrap();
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
