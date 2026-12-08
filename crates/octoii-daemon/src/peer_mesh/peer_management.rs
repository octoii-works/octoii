//! Peer effects are owned by the resident and use the local syscall authority.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::Arc,
};

use crate::peer_mesh::transport::grants::{ExecPeerAdministrator, ExecPeerGrant};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedMutexGuard};
use {
    octoii_core::{
        CallerPrincipal, GateError, HostContact, HostId, HostProfile, Operation, ProcHost,
    },
    octoii_protocol::approval::ApprovalChoice,
    octoii_protocol::peer::{PeerChange, PeerReply, PeerRequest, PeerScope, PeerStep},
    octoii_protocol::settings::{OperatorReview, SettingsReply, review_digest},
    octoii_protocol::syscall::SyscallReply,
};

use crate::{
    LocalProfile,
    bootstrap::BootstrapPlan,
    peer_mesh::pairing::{Pairing, describe_token, invite_deadline, is_invite},
};

use crate::{
    exec::{
        ExecContext, ProcManager, Result, approval_commands::ticket_locator,
        drivers::remote_receiver::ReceiverOperation,
    },
    store::host_error,
};

pub(crate) struct PeerManager {
    pairing: Arc<Mutex<Pairing>>,
    admin: Arc<ExecPeerAdministrator>,
    settings_reviews: Mutex<BTreeMap<[u8; 32], PendingSettingsReview>>,
}

struct PendingSettingsReview {
    prepared: PreparedChange,
    expires_at_ms: u64,
    digest: [u8; 32],
}

impl PeerManager {
    pub(crate) fn new(profile: &LocalProfile) -> Self {
        Self {
            pairing: Arc::new(Mutex::new(Pairing::new(
                profile.device_signer(),
                profile.agreement_key(),
            ))),
            admin: Arc::new(ExecPeerAdministrator::new(profile)),
            settings_reviews: Mutex::new(BTreeMap::new()),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) enum PreparedChange {
    Upgrade {
        releases: Vec<super::upgrade::PeerUpgrade>,
    },
    Invite {
        grants: Vec<ExecPeerGrant>,
        contact: Vec<u8>,
    },
    Join {
        token: String,
        sas: Option<String>,
        grants: Vec<ExecPeerGrant>,
        contact: Option<Vec<u8>>,
    },
    Grant {
        host: HostId,
        grant: ExecPeerGrant,
        revision: [u8; 16],
    },
    Route {
        host: HostId,
        contact: Vec<u8>,
        revision: [u8; 16],
    },
    Revoke {
        host: HostId,
        revision: Option<[u8; 16]>,
    },
    Bootstrap(BootstrapPlan),
    ToolCall(crate::store::codemode::ToolApproval),
}

impl PreparedChange {
    pub(crate) fn review_text(&self) -> Result<String> {
        let wire = postcard::to_stdvec(self).map_err(host_error)?;
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/peer-change-review");
        hash.update(&wire);
        let describe = |grants: &[ExecPeerGrant]| {
            let mut lines = String::new();
            for grant in grants {
                use std::fmt::Write as _;
                let _ = write!(
                    lines,
                    "\nWorkspace {} generation {} ceiling {:?}",
                    grant.workspace, grant.generation, grant.ceiling,
                );
            }
            lines
        };
        let summary = match self {
            Self::Upgrade { releases } => {
                use std::fmt::Write as _;
                let mut review =
                    String::from("Install verified releases and restart these daemons");
                for release in releases {
                    let [major, minor, patch] = release.manifest.version;
                    let _ = write!(
                        review,
                        "\nHost {} · {} · {major}.{minor}.{patch} · SHA-256 {}",
                        release.host,
                        release.manifest.target,
                        hex::encode(release.manifest.sha256),
                    );
                }
                review
            }

            Self::Invite { grants, contact } => format!(
                "Create a one-use peer invitation{}{}",
                describe(grants),
                describe_contact(&HostContact::decode(contact).map_err(host_error)?),
            ),
            Self::Join {
                token,
                sas,
                grants,
                contact,
            } => {
                let (target, stage) = describe_token(token).map_err(host_error)?;
                let mut review = format!("{stage} {target}{}", describe(grants));
                if let Some(sas) = sas {
                    review.push_str(&format!("\nCompared authentication code {sas}"));
                }
                if let Some(contact) = contact {
                    review.push_str(&describe_contact(
                        &HostContact::decode(contact).map_err(host_error)?,
                    ));
                }
                review
            }
            Self::Grant { host, grant, .. } => format!(
                "Update execution grants for {host}{}",
                describe(std::slice::from_ref(grant))
            ),
            Self::Route { host, contact, .. } => {
                let contact = checked_contact(*host, contact)?;
                format!(
                    "Replace the signed connection contact for {host}{}",
                    describe_contact(&contact),
                )
            }
            Self::Revoke { host, .. } => {
                format!("Revoke all execution grants for {host} and disconnect it")
            }
            Self::Bootstrap(plan) => plan.review_summary(),
            Self::ToolCall(tool) => format!(
                "Run tool {}\nArguments {}",
                tool.call.function, tool.call.arguments,
            ),
        };
        Ok(format!(
            "{summary}\nOperation fingerprint {}",
            hash.finalize().to_hex()
        ))
    }
}

impl ProcManager {
    pub(crate) async fn review_settings_peer(
        &self,
        principal: &CallerPrincipal,
        change: PeerChange,
    ) -> Result<SettingsReply> {
        let host = {
            let state = self.state.clone();
            state
                .kernel
                .authorize(principal, Operation::RequestPeerChange, self.now())?;
            state.kernel.host()
        };
        let prepared = self.prepare_peer_change(change).await?;
        let text = prepared.review_text()?;
        let id = rand::random();
        let digest = review_digest(host, &id, &text);
        let mut reviews = self.peers.settings_reviews.lock().await;
        let now = self.now();
        reviews.retain(|_, review| review.expires_at_ms > now);
        if reviews.len() >= 32 {
            return Err(
                GateError::InvalidRequest("too many pending Settings reviews".into()).into(),
            );
        }
        reviews.insert(
            id,
            PendingSettingsReview {
                prepared,
                expires_at_ms: now.saturating_add(120_000),
                digest,
            },
        );
        Ok(SettingsReply::Review(OperatorReview { id, digest, text }))
    }

    pub(crate) async fn decide_settings_peer(
        &self,
        id: [u8; 32],
        digest: [u8; 32],
        approved: bool,
    ) -> Result<SettingsReply> {
        let review = {
            use subtle::ConstantTimeEq;

            let mut reviews = self.peers.settings_reviews.lock().await;
            let now = self.now();
            reviews.retain(|_, review| review.expires_at_ms > now);
            let review = reviews.get(&id).ok_or(GateError::Expired)?;
            if !bool::from(review.digest.ct_eq(&digest)) {
                return Err(GateError::Unauthorized.into());
            }
            reviews.remove(&id).ok_or(GateError::Expired)?
        };
        if !approved {
            return Ok(SettingsReply::Ack);
        }
        let (reply, expires_at_ms) = self
            .apply_peer_change_with_deadline(review.prepared)
            .await?;
        let SyscallReply::Peer(reply) = reply else {
            return Err(GateError::InvalidTransition.into());
        };
        Ok(SettingsReply::Peer {
            reply,
            expires_at_ms,
        })
    }

    pub(crate) async fn peer(
        &self,
        principal: &CallerPrincipal,
        request: PeerRequest,
    ) -> Result<SyscallReply> {
        let operation = if matches!(request, PeerRequest::Change(_)) {
            Operation::RequestPeerChange
        } else {
            Operation::ReadPeers
        };
        {
            let state = self.state.clone();
            state.kernel.authorize(principal, operation, self.now())?;
        }
        match request {
            PeerRequest::List => Ok(SyscallReply::Peer(PeerReply::Hosts(
                self.host_profiles().await?,
            ))),
            PeerRequest::Status { host } => {
                let profiles = self.host_profiles().await?;
                let host = match host {
                    Some(host) => resolve(host, &profiles)?,
                    None => self.state.clone().kernel.host(),
                };
                let profile = profiles
                    .into_iter()
                    .find(|profile| profile.host_id == host)
                    .ok_or(GateError::UnknownHost)?;
                Ok(SyscallReply::Peer(PeerReply::Hosts(vec![profile])))
            }
            PeerRequest::Change(change) => {
                if !principal.is_human() {
                    let claims = principal.proc_claims().ok_or(GateError::Unauthorized)?;
                    self.state.clone().ensure_session_writer(claims.session)?;
                }
                let prepared = self.prepare_peer_change(change).await?;
                if principal.is_human() {
                    self.apply_peer_change(prepared).await
                } else {
                    let now = self.now();
                    self.state
                        .clone()
                        .request_peer_approval(principal, prepared, now)
                        .await
                }
            }
        }
    }

    async fn prepare_peer_change(&self, change: PeerChange) -> Result<PreparedChange> {
        self.state.clone().ensure_writer()?;
        Ok(match change {
            PeerChange::Bootstrap {
                target,
                manual_unlock,
                name,
                ceiling,
            } => {
                let releases = self.state.clone().profile_root.join("releases");
                let plan = tokio::task::spawn_blocking(move || {
                    BootstrapPlan::prepare(&target, &releases, manual_unlock, name, ceiling)
                })
                .await
                .map_err(host_error)?
                .map_err(host_error)?;
                PreparedChange::Bootstrap(plan)
            }
            PeerChange::Upgrade { host } => PreparedChange::Upgrade {
                releases: self.prepare_upgrades(host).await?,
            },
            PeerChange::Invite { scope } => {
                let state = self.state.clone();
                PreparedChange::Invite {
                    grants: state.prepare_grants(scope)?,
                    contact: state.local_host_contact()?.encode().map_err(host_error)?,
                }
            }
            PeerChange::Join { token, sas, scope } => {
                let initial = is_invite(&token).map_err(host_error)?;
                if (!initial && !scope.workspaces.is_empty())
                    || (initial && sas.is_some())
                    || sas.as_ref().is_some_and(|value| {
                        value.len() != 6 || !value.bytes().all(|byte| byte.is_ascii_digit())
                    })
                {
                    return Err(GateError::InvalidRequest(
                        "invalid peer join options for this token".into(),
                    )
                    .into());
                }
                let state = self.state.clone();
                PreparedChange::Join {
                    token,
                    sas,
                    grants: state.prepare_grants(scope)?,
                    contact: initial
                        .then(|| state.local_host_contact()?.encode().map_err(host_error))
                        .transpose()?,
                }
            }
            PeerChange::Grant {
                host,
                workspace,
                ceiling,
            } => {
                let (host, revision) = self.peer_revision(host).await?;
                let mut grants = self.state.clone().prepare_grants(PeerScope {
                    workspaces: vec![workspace],
                    ceiling,
                })?;
                PreparedChange::Grant {
                    host,
                    grant: grants.pop().expect("one workspace grant"),
                    revision: revision.ok_or(GateError::UnknownHost)?,
                }
            }
            PeerChange::Route { host, contact } => {
                let (host, revision) = self.peer_revision(host).await?;
                checked_contact(host, &contact)?;
                PreparedChange::Route {
                    host,
                    contact,
                    revision: revision.ok_or(GateError::UnknownHost)?,
                }
            }
            PeerChange::Revoke { host } => {
                let (host, revision) = self.peer_revision(host).await?;
                PreparedChange::Revoke { host, revision }
            }
        })
    }

    async fn peer_revision(&self, target: ProcHost) -> Result<(HostId, Option<[u8; 16]>)> {
        let (local, grants, contacts) = {
            let state = self.state.clone();
            let contacts = if matches!(&target, ProcHost::Name(_)) {
                state.store.host_contacts().await?
            } else {
                Vec::new()
            };
            (state.kernel.host(), state.peer_grants.clone(), contacts)
        };
        tokio::task::spawn_blocking(move || {
            let host = match target {
                ProcHost::Id(host) => host,
                target @ ProcHost::Name(_) => {
                    let mut profiles = Vec::new();
                    for contact in contacts {
                        if contact.host_id != local
                            && grants.load(contact.host_id).map_err(host_error)?.is_some()
                        {
                            profiles.push(contact.profile);
                        }
                    }
                    resolve(target, &profiles)?
                }
            };
            if host == local {
                return Err(GateError::InvalidRequest(
                    "peer change requires a different Host".into(),
                )
                .into());
            }
            let revision = grants
                .load(host)
                .map_err(host_error)?
                .map(|peer| peer.revision());
            Ok((host, revision))
        })
        .await
        .map_err(host_error)?
    }
}

impl ExecContext {
    async fn request_peer_approval(
        &self,
        principal: &CallerPrincipal,
        prepared: PreparedChange,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        let claims = principal.proc_claims().ok_or(GateError::Unauthorized)?;
        self.kernel
            .authorize(principal, Operation::RequestPeerChange, now_ms)?;
        self.ensure_session_writer(claims.session)?;
        let grants = match &prepared {
            PreparedChange::Grant { grant, .. } => std::slice::from_ref(grant),
            PreparedChange::Invite { grants, .. } | PreparedChange::Join { grants, .. } => grants,
            _ => &[],
        };
        check_grants(self, grants)?;
        let generation = self.checkout_generation(claims.session)?;
        let ticket = self
            .store
            .request_operator_approval(self.kernel.host(), claims, generation, prepared, now_ms)
            .await?;
        Err(GateError::ProcBlocked {
            ticket_id: Some(format!("{}/{}", ticket.session, hex::encode(ticket.id.0))),
        }
        .into())
    }

    fn prepare_grants(&self, scope: PeerScope) -> Result<Vec<ExecPeerGrant>> {
        let ids: BTreeSet<_> = scope.workspaces.iter().copied().collect();
        if ids.len() != scope.workspaces.len() || ids.len() > 64 {
            return Err(
                GateError::InvalidRequest("duplicate or too many workspace grants".into()).into(),
            );
        }
        ids.into_iter()
            .map(|id| {
                let record = self
                    .kernel
                    .workspace(id)
                    .ok_or(GateError::UnknownWorkspace)?;
                let grant = ExecPeerGrant {
                    workspace: id,
                    generation: record.generation,
                    ceiling: scope.ceiling,
                };
                check_grant(self, &grant)?;
                Ok(grant)
            })
            .collect()
    }
}

impl ProcManager {
    async fn apply_peer_change(&self, change: PreparedChange) -> Result<SyscallReply> {
        self.apply_peer_change_with_deadline(change)
            .await
            .map(|(reply, _)| reply)
    }

    async fn apply_peer_change_with_deadline(
        &self,
        change: PreparedChange,
    ) -> Result<(SyscallReply, Option<u64>)> {
        // Serialize transcript transitions and peer membership updates.
        let mut pairing = self.peers.pairing.clone().lock_owned().await;
        let mut expires_at_ms = None;
        let reply = match change {
            PreparedChange::ToolCall(_) => return Err(GateError::Unauthorized.into()),
            PreparedChange::Bootstrap(plan) => {
                drop(pairing);
                let releases = {
                    let state = self.state.clone();
                    state.ensure_writer()?;
                    state.profile_root.join("releases")
                };
                let reply = tokio::task::spawn_blocking(move || plan.install(&releases))
                    .await
                    .map_err(host_error)?
                    .map_err(host_error)?;
                if let PeerReply::Exchange {
                    step: PeerStep::ShareInvite,
                    token: Some(token),
                    ..
                } = &reply
                {
                    expires_at_ms = Some(invite_deadline(token).map_err(host_error)?);
                }
                reply
            }
            PreparedChange::Upgrade { releases } => {
                drop(pairing);
                PeerReply::Upgraded(self.upgrade_peers(releases).await)
            }

            PreparedChange::Invite { grants, contact } => {
                let state = self.state.clone();
                check_grants(&state, &grants)?;
                let contact = check_local_contact(&state, &contact)?;
                let now = self.now();
                expires_at_ms = now.checked_add(crate::peer_mesh::pairing::TTL_MS);
                pairing.invite(contact, grants, now).map_err(host_error)?
            }
            PreparedChange::Join {
                token,
                sas,
                grants,
                contact,
            } => {
                let result = {
                    let state = self.state.clone();
                    check_grants(&state, &grants)?;
                    let contact = contact
                        .as_deref()
                        .map(|contact| check_local_contact(&state, contact))
                        .transpose()?;
                    pairing
                        .join(&token, sas.as_deref(), contact, grants, self.now())
                        .map_err(host_error)?
                };
                expires_at_ms = Some(result.expires_at_ms);
                if let Some(enrollment) = result.enrollment {
                    let peer = enrollment.peer;
                    let grants = self.peers.admin.grants().clone();
                    let exists = tokio::task::spawn_blocking(move || {
                        grants.load(peer).map(|grant| grant.is_some())
                    })
                    .await
                    .map_err(host_error)?
                    .map_err(host_error)?;
                    if exists {
                        return Err(GateError::AlreadyExists.into());
                    }
                    check_grants(&self.state, &enrollment.grants)?;
                    self.accept_host_contact(peer, enrollment.contact).await?;
                    let operations = match self.reserve_peer_workspaces(&enrollment.grants).await {
                        Ok(operations) => operations,
                        Err(error) => {
                            let _ = self.remove_host_contact(peer).await;
                            return Err(error);
                        }
                    };
                    let (_pairing, enrolled) = self
                        .persist_peer_grant(pairing, operations, move |admin, _| {
                            admin.enroll(peer, enrollment.key, enrollment.grants)
                        })
                        .await?;
                    if let Err(error) = enrolled {
                        let _ = self.remove_host_contact(peer).await;
                        return Err(host_error(error));
                    }
                }
                result.reply
            }
            PreparedChange::Grant {
                host,
                grant,
                revision,
            } => {
                let operations = self
                    .reserve_peer_workspaces(std::slice::from_ref(&grant))
                    .await?;
                let endpoint = self.exec_endpoint().cloned();
                let (_pairing, written) = self
                    .persist_peer_grant(pairing, operations, move |admin, _| {
                        admin.grant(host, grant, revision)?;
                        if let Some(endpoint) = endpoint {
                            endpoint.disconnect_peer(host);
                        }
                        Ok(())
                    })
                    .await?;
                written.map_err(host_error)?;
                PeerReply::Ack
            }
            PreparedChange::Route {
                host,
                contact,
                revision,
            } => {
                if self.peer_revision(ProcHost::Id(host)).await?.1 != Some(revision) {
                    return Err(GateError::Unauthorized.into());
                }
                self.accept_host_contact(host, checked_contact(host, &contact)?)
                    .await?;
                PeerReply::Ack
            }
            PreparedChange::Revoke { host, revision } => {
                self.state.clone().ensure_writer()?;
                let endpoint = self.exec_endpoint().cloned();
                let (_pairing, written) = self
                    .persist_peer_grant(pairing, Vec::new(), move |admin, pairing| {
                        admin.revoke(host, revision)?;
                        pairing.invalidate(host);
                        if let Some(endpoint) = endpoint {
                            endpoint.disconnect_peer(host);
                        }
                        Ok(())
                    })
                    .await?;
                written.map_err(host_error)?;
                let rosters = self.store.revoke_host_rosters(host).await;
                let deferred_contact = self.store.pending_catalog_revoke(host).await;
                let contact = if matches!(&deferred_contact, Ok(true)) {
                    Ok(())
                } else {
                    self.remove_host_contact(host).await
                };
                let report = rosters?;
                contact?;
                deferred_contact?;
                PeerReply::Revoked(report)
            }
        };
        Ok((SyscallReply::Peer(reply), expires_at_ms))
    }

    async fn reserve_peer_workspaces(
        &self,
        grants: &[ExecPeerGrant],
    ) -> Result<Vec<ReceiverOperation>> {
        let state = self.state.clone();
        check_grants(&state, grants)?;
        Ok(grants
            .iter()
            .map(|grant| state.receiver_workspaces.begin(grant.workspace))
            .collect())
    }

    async fn persist_peer_grant(
        &self,
        mut pairing: OwnedMutexGuard<Pairing>,
        operations: Vec<ReceiverOperation>,
        write: impl FnOnce(&ExecPeerAdministrator, &mut Pairing) -> io::Result<()> + Send + 'static,
    ) -> Result<(OwnedMutexGuard<Pairing>, io::Result<()>)> {
        let admin = self.peers.admin.clone();
        tokio::task::spawn_blocking(move || {
            // Keep transcript order and the exact Workspace generation reserved
            // until the signed revision CAS finishes, even if the caller drops.
            let _operations = operations;
            let written = write(&admin, &mut pairing);
            (pairing, written)
        })
        .await
        .map_err(host_error)
    }

    pub(crate) async fn review_operator_approval(
        &self,
        principal: &CallerPrincipal,
        locator: &str,
    ) -> Result<SyscallReply> {
        let (session, id) = ticket_locator(principal, locator)?;
        let state = self.state.clone();
        if state.kernel.session(session).is_some()
            && let Some(pending) = state
                .store
                .operator_approval(state.kernel.host(), session, id, self.now())
                .await?
        {
            if let PreparedChange::ToolCall(tool) = &pending.action {
                self.check_code_mode_ticket(&pending.review.ticket, tool)
                    .await?;
            }
            return Ok(SyscallReply::ApprovalReview(pending.review));
        }
        state.review_approval(principal, locator).await
    }

    pub(crate) async fn decide_operator_approval(
        &self,
        principal: &CallerPrincipal,
        locator: &str,
        approved: bool,
        review_digest: [u8; 32],
    ) -> Result<SyscallReply> {
        let (session, id) = ticket_locator(principal, locator)?;
        let (action, code_mode_target) = {
            let state = ExecContext::clone(&self.state);
            let host = state.kernel.host();
            let store = state.store.clone();
            let pending = if state.kernel.session(session).is_some() {
                store
                    .operator_approval(host, session, id, self.now())
                    .await?
            } else {
                None
            };
            let Some(pending) = pending else {
                return state
                    .decide_approval(principal, locator, approved, review_digest)
                    .await;
            };
            state.ensure_session_writer(session)?;
            let now = self.now();
            let ticket = &pending.review.ticket;
            let code_mode_target =
                matches!(pending.action, PreparedChange::ToolCall(_)).then_some(ticket.target);
            if let PreparedChange::ToolCall(tool) = &pending.action {
                self.check_code_mode_ticket(ticket, tool).await?;
            }
            if ticket.review_digest() != review_digest {
                return Err(GateError::Unauthorized.into());
            }
            if approved {
                let actor = state.kernel.proc(ticket.target)?;
                if actor.session_id != session
                    || state.checkout_generation(session)? != ticket.checkout_generation
                {
                    return Err(GateError::StaleWorkspace.into());
                }
                let requester = CallerPrincipal::from_proc_claims(
                    state.kernel.proc_claims(ticket.target, ticket.expires_ms)?,
                );
                let operation = if code_mode_target.is_some() {
                    Operation::ReadProc(ticket.target)
                } else {
                    Operation::RequestPeerChange
                };
                state.kernel.authorize(&requester, operation, now)?;
            }
            let choice = if approved {
                ApprovalChoice::Approve
            } else {
                ApprovalChoice::Deny
            };
            let signed = ticket
                .sign(&self.operator_signer, choice, now)
                .map_err(host_error)?;
            let action = store
                .decide_operator_effect(host, ticket, signed, review_digest, now)
                .await?;
            (action, code_mode_target)
        };
        if let Some(target) = code_mode_target {
            Box::pin(self.code_mode_decided(session, target)).await?;
            return Ok(SyscallReply::Ack);
        }
        match action {
            Some(action) => self.apply_peer_change(action).await,
            None => Ok(SyscallReply::Ack),
        }
    }
}

fn resolve(host: ProcHost, profiles: &[HostProfile]) -> Result<HostId> {
    match host {
        ProcHost::Id(host) => Ok(host),
        ProcHost::Name(name) => {
            let mut matches = profiles
                .iter()
                .filter(|profile| profile.name.eq_ignore_ascii_case(&name));
            let first = matches.next().ok_or(GateError::UnknownHost)?;
            if matches.next().is_some() {
                return Err(GateError::AlreadyExists.into());
            }
            Ok(first.host_id)
        }
    }
}

fn check_grant(state: &ExecContext, grant: &ExecPeerGrant) -> Result<()> {
    let record = state
        .kernel
        .workspace(grant.workspace)
        .ok_or(GateError::UnknownWorkspace)?;
    if record.generation != grant.generation
        || crate::platform::workspace::workspace_identity(&record.root).map_err(host_error)?
            != record.identity
    {
        return Err(GateError::StaleWorkspace.into());
    }
    if state
        .mesh_endpoint
        .get()
        .and_then(|endpoint| endpoint.grant_ceiling())
        .is_some_and(|ceiling| grant.ceiling > ceiling)
    {
        return Err(GateError::InvalidRequest(
            "workspace grant exceeds the local Host's ceiling".into(),
        )
        .into());
    }
    Ok(())
}

fn check_grants(state: &ExecContext, grants: &[ExecPeerGrant]) -> Result<()> {
    state.ensure_writer()?;
    grants
        .iter()
        .try_for_each(|grant| check_grant(state, grant))
}

fn checked_contact(host: HostId, bytes: &[u8]) -> Result<HostContact> {
    let contact = HostContact::decode(bytes).map_err(host_error)?;
    if contact.host_id != host {
        return Err(GateError::Unauthorized.into());
    }
    Ok(contact)
}

fn check_local_contact(state: &ExecContext, bytes: &[u8]) -> Result<HostContact> {
    let contact = checked_contact(state.kernel.host(), bytes)?;
    if state.local_host_contact()? != contact {
        return Err(
            GateError::InvalidRequest("local Host contact changed after review".into()).into(),
        );
    }
    Ok(contact)
}

fn describe_contact(contact: &HostContact) -> String {
    format!(
        "\nRoutes {:?}\nPinned endpoint {:?}\nRelay allowed {}",
        contact.endpoints, contact.pinned_endpoint, contact.allow_relay,
    )
}

#[cfg(test)]
mod tests {
    use crate::error::DaemonError;
    use std::time::Duration;

    use octoii_protocol::rpc::RpcCredential;
    use {
        octoii_core::{
            AccessMode, Capability, DriverAdmission, DriverKind, ExecutorEntrance, ProcId,
            ProcKind, ProcState, ProcToken, SessionId, SpawnRequest, WorkspaceId,
        },
        octoii_protocol::syscall::Syscall,
    };

    use crate::peer_mesh::transport::ExecEndpoint;

    use super::*;

    #[tokio::test]
    async fn configured_host_caps_explicit_workspace_grants() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let scratch = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(scratch.path()).await.unwrap();
        let publication = profile.directory().join("host-publication.json");
        fs::write(&publication, br#"{"name":"vps-tokyo","ceiling":"Auto"}"#).unwrap();
        fs::set_permissions(&publication, fs::Permissions::from_mode(0o600)).unwrap();
        let mut runtime = ProcManager::open(&profile, scratch.path().join("sock"), None)
            .await
            .unwrap();
        let endpoint = ExecEndpoint::bind(&profile, Vec::new()).await.unwrap();
        let mut cached = endpoint.default_profile();
        cached.tags.push("fixture-capability".into());
        let cached = HostContact::sign(
            cached,
            Vec::new(),
            None,
            false,
            runtime.now(),
            &profile.device_signer(),
        )
        .unwrap();
        runtime.store.put_host_contact(&cached).await.unwrap();
        runtime
            .install_exec_endpoint(endpoint.clone())
            .await
            .unwrap();
        let SyscallReply::Workspace(workspace) = runtime
            .call(
                &CallerPrincipal::human_root(),
                Syscall::WorkspaceRegister {
                    path: checkout.path().into(),
                    id: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!("missing workspace")
        };
        {
            let state = runtime.state.clone();
            let scope = |ceiling| PeerScope {
                workspaces: vec![workspace.id],
                ceiling,
            };
            let contact = state.local_host_contact().unwrap();
            assert!(contact.profile.tags.is_empty());
            assert_eq!(contact.profile.ceiling, AccessMode::Auto);
            assert!(
                state
                    .prepare_grants(PeerScope {
                        workspaces: Vec::new(),
                        ceiling: AccessMode::Auto
                    })
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                state.prepare_grants(scope(AccessMode::Auto)).unwrap()[0].ceiling,
                AccessMode::Auto
            );
            assert!(matches!(
                state.prepare_grants(scope(AccessMode::Full)),
                Err(DaemonError::Gate(GateError::InvalidRequest(_)))
            ));
        }
        endpoint.close().await;
    }

    async fn operator_peer(
        runtime: &ProcManager,
        profile: &LocalProfile,
        request: PeerRequest,
    ) -> PeerReply {
        let credential = crate::test_profile::load_host(profile).unwrap();
        let operator = runtime
            .principal(RpcCredential::Host(credential))
            .await
            .unwrap();
        let SyscallReply::Peer(reply) = runtime
            .call(&operator, Syscall::Peer { request })
            .await
            .unwrap()
        else {
            panic!("missing peer reply");
        };
        reply
    }

    fn next_token(reply: PeerReply) -> (String, Option<String>) {
        let PeerReply::Exchange {
            token: Some(token),
            sas,
            ..
        } = reply
        else {
            panic!("missing signed exchange token");
        };
        (token, sas)
    }

    #[tokio::test]
    async fn peer_operator_enrollment_enables_authentication_and_revoke_ends_it() {
        let left_dir = tempfile::tempdir().unwrap();
        let right_dir = tempfile::tempdir().unwrap();
        let left_profile = crate::test_profile::init(left_dir.path()).await.unwrap();
        let right_profile = crate::test_profile::init(right_dir.path()).await.unwrap();
        let mut left = ProcManager::open(&left_profile, left_dir.path().join("sock"), None)
            .await
            .unwrap();
        let mut right = ProcManager::open(&right_profile, right_dir.path().join("sock"), None)
            .await
            .unwrap();
        let left_endpoint = ExecEndpoint::bind(&left_profile, Vec::new()).await.unwrap();
        let right_endpoint = ExecEndpoint::bind(&right_profile, Vec::new())
            .await
            .unwrap();
        left.install_exec_endpoint(left_endpoint.clone())
            .await
            .unwrap();
        right
            .install_exec_endpoint(right_endpoint.clone())
            .await
            .unwrap();

        let scope = || PeerScope {
            workspaces: Vec::new(),
            ceiling: AccessMode::Ask,
        };
        let join = |token, sas| {
            PeerRequest::Change(PeerChange::Join {
                token,
                sas,
                scope: scope(),
            })
        };
        let (invite, _) = next_token(
            operator_peer(
                &left,
                &left_profile,
                PeerRequest::Change(PeerChange::Invite { scope: scope() }),
            )
            .await,
        );
        let (response, _) =
            next_token(operator_peer(&right, &right_profile, join(invite, None)).await);
        let (challenge, sas) =
            next_token(operator_peer(&left, &left_profile, join(response, None)).await);
        let PeerReply::Exchange { sas: right_sas, .. } =
            operator_peer(&right, &right_profile, join(challenge.clone(), None)).await
        else {
            panic!("missing confirmation code")
        };
        assert_eq!(sas, right_sas);
        let (confirmation, _) =
            next_token(operator_peer(&right, &right_profile, join(challenge, right_sas)).await);
        assert!(!left_endpoint.enrolled(right_profile.host_id()));
        let (receipt, _) =
            next_token(operator_peer(&left, &left_profile, join(confirmation, sas)).await);
        assert!(!right_endpoint.enrolled(left_profile.host_id()));
        assert!(matches!(
            operator_peer(&right, &right_profile, join(receipt, None)).await,
            PeerReply::Exchange {
                step: octoii_protocol::peer::PeerStep::Enrolled,
                ..
            }
        ));

        let peer = right_profile.host_id();
        let mut outgoing = left_endpoint.dial(peer).await.unwrap();
        let incoming = right_endpoint.accept().await.unwrap();
        assert_eq!(incoming.peer(), left_profile.host_id());
        assert!(left_endpoint.connected(peer));
        assert_eq!(
            operator_peer(
                &left,
                &left_profile,
                PeerRequest::Change(PeerChange::Revoke {
                    host: ProcHost::Id(peer)
                })
            )
            .await,
            PeerReply::Revoked(octoii_protocol::peer::RosterRevocationReport::default())
        );
        assert!(!left_endpoint.enrolled(peer));
        assert!(!left_endpoint.connected(peer));
        assert!(left_endpoint.dial(peer).await.is_err());
        assert!(!matches!(
            tokio::time::timeout(Duration::from_secs(2), outgoing.recv())
                .await
                .unwrap(),
            Ok(Some(_))
        ));
        left_endpoint.close().await;
        right_endpoint.close().await;
    }

    async fn actor(
        runtime: &ProcManager,
        session: SessionId,
        access: AccessMode,
        eligible: bool,
    ) -> CallerPrincipal {
        let mut state = ExecContext::clone(&runtime.state);
        let now = runtime.now();
        let (instance, delta) = state
            .kernel
            .stage(|next| {
                let admission = DriverAdmission::native_pty();
                let spec = SpawnRequest {
                    kind: ProcKind::Agent,
                    driver: DriverKind::Builtin,
                    access_mode: access,
                    granted_caps: eligible
                        .then_some(Capability::RequestPeerChange)
                        .into_iter()
                        .collect(),
                    ..Default::default()
                };
                let instance = next
                    .begin_execution(
                        &CallerPrincipal::human_root(),
                        ExecutorEntrance::Spawn(session),
                        spec,
                        admission,
                        ProcId(rand::random()),
                        now,
                    )
                    .unwrap()
                    .instance;
                next.complete_start(instance, admission, now).unwrap();
                next.transition(instance, ProcState::Idle, now).unwrap();
                Ok(instance)
            })
            .unwrap();
        state.publish(delta).await.unwrap();
        let token = ProcToken::from_bytes(rand::random());
        let claims = state.kernel.proc_claims(instance, now + 60_000).unwrap();
        state.bearers.insert(crate::exec::digest(&token), claims);
        drop(state);
        runtime.principal(RpcCredential::Proc(token)).await.unwrap()
    }

    #[tokio::test]
    async fn auto_and_full_peer_changes_wait_for_the_exact_human_approval() {
        tokio::task::LocalSet::new().run_until(async {
        let dir = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(dir.path()).await.unwrap();
        let mut runtime = ProcManager::open(&profile, dir.path().join("sock"), None)
            .await
            .unwrap();
        let endpoint = ExecEndpoint::bind(&profile, Vec::new()).await.unwrap();
        runtime
            .install_exec_endpoint(endpoint.clone())
            .await
            .unwrap();
        let host = crate::test_profile::load_host(&profile).unwrap();
        let human = runtime.principal(RpcCredential::Host(host)).await.unwrap();
        let SyscallReply::Workspace(workspace) = runtime
            .call(
                &human,
                Syscall::WorkspaceRegister {
                    path: checkout.path().into(),
                    id: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!("missing workspace");
        };
        let SyscallReply::Session(session) = runtime
            .call(
                &human,
                Syscall::SessionCreate {
                    workspace: workspace.id,
                    title: "Review".into(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("missing Session");
        };
        let invite = || Syscall::Peer {
            request: PeerRequest::Change(PeerChange::Invite {
                scope: PeerScope {
                    workspaces: vec![workspace.id],
                    ceiling: AccessMode::Full,
                },
            }),
        };
        for access in [AccessMode::Auto, AccessMode::Full] {
            let agent = actor(&runtime, session.id, access, true).await;
            assert!(matches!(
                runtime.call(&agent, Syscall::Peer { request: PeerRequest::List }).await,
                Ok(SyscallReply::Peer(PeerReply::Hosts(profiles))) if profiles.len() == 1
            ));
            let error = runtime.call(&agent, invite()).await.unwrap_err();
            let DaemonError::Gate(GateError::ProcBlocked {
                ticket_id: Some(ticket),
            }) = error
            else {
                panic!("peer request executed without approval");
            };
            let review = || Syscall::ReviewApproval {
                ticket: ticket.clone(),
            };
            let decide = |digest| Syscall::DecideApproval {
                ticket: ticket.clone(),
                approved: true,
                review_digest: digest,
            };
            assert!(matches!(
                runtime.call(&agent, review()).await,
                Err(DaemonError::Gate(GateError::Unauthorized))
            ));
            let SyscallReply::ApprovalReview(approval) =
                runtime.call(&human, review()).await.unwrap()
            else {
                panic!("missing durable peer review");
            };
            assert!(approval.text.contains(&workspace.id.to_string()));
            assert!(approval.text.contains("ceiling Full"));
            let digest = approval.ticket.review_digest();
            assert!(matches!(
                runtime.call(&agent, decide(digest)).await,
                Err(DaemonError::Gate(GateError::Unauthorized))
            ));
            let mut wrong = digest;
            wrong[0] ^= 1;
            assert!(matches!(
                runtime.call(&human, decide(wrong)).await,
                Err(DaemonError::Gate(GateError::Unauthorized))
            ));
            assert!(matches!(
                runtime.call(&human, decide(digest)).await,
                Ok(SyscallReply::Peer(PeerReply::Exchange {
                    step: octoii_protocol::peer::PeerStep::ShareInvite,
                    token: Some(_),
                    ..
                }))
            ));
            assert!(matches!(
                runtime.call(&human, decide(digest)).await,
                Err(DaemonError::Gate(GateError::AlreadyExists))
            ));
        }
        for (access, eligible) in [(AccessMode::ReadOnly, true), (AccessMode::Full, false)] {
            let agent = actor(&runtime, session.id, access, eligible).await;
            assert!(matches!(
                runtime
                    .call(
                        &agent,
                        Syscall::Peer {
                            request: PeerRequest::List
                        }
                    )
                    .await,
                Ok(SyscallReply::Peer(PeerReply::Hosts(_)))
            ));
            assert!(matches!(
                runtime.call(&agent, invite()).await,
                Err(DaemonError::Gate(GateError::Unauthorized))
            ));
        }
        assert!(matches!(
            runtime.call(&human, invite()).await,
            Ok(SyscallReply::Peer(PeerReply::Exchange {
                step: octoii_protocol::peer::PeerStep::ShareInvite,
                ..
            }))
        ));

        let agent = actor(&runtime, session.id, AccessMode::Full, true).await;
        let Err(DaemonError::Gate(GateError::ProcBlocked {
            ticket_id: Some(ticket),
        })) = runtime.call(&agent, invite()).await
        else {
            panic!("missing approval for invitation");
        };
        let SyscallReply::ApprovalReview(review) = runtime
            .call(
                &human,
                Syscall::ReviewApproval {
                    ticket: ticket.clone(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("missing invitation review");
        };
        assert!(review.text.contains("Pinned endpoint None"));
        assert!(review.text.contains("Relay allowed false"));
        runtime
            .install_exec_endpoint(endpoint.clone().with_publish_pin("127.0.0.1:4300".into()))
            .await
            .unwrap();
        assert!(matches!(
            runtime.call(&human, Syscall::DecideApproval {
                ticket,
                approved: true,
                review_digest: review.ticket.review_digest(),
            }).await,
            Err(DaemonError::Gate(GateError::InvalidRequest(reason))) if reason.contains("contact changed")
        ));
        endpoint.close().await;
        }).await;
    }

    #[test]
    fn review_binds_mutation_kind_target_ceiling_and_enrollment_revision() {
        let host = HostId([3; 32]);
        let grant = ExecPeerGrant {
            workspace: WorkspaceId([4; 16]),
            generation: 7,
            ceiling: AccessMode::Auto,
        };
        let original = PreparedChange::Grant {
            host,
            grant,
            revision: [8; 16],
        }
        .review_text()
        .unwrap();
        for changed in [
            PreparedChange::Revoke {
                host,
                revision: Some([8; 16]),
            },
            PreparedChange::Grant {
                host: HostId([5; 32]),
                grant,
                revision: [8; 16],
            },
            PreparedChange::Grant {
                host,
                grant: ExecPeerGrant {
                    ceiling: AccessMode::Full,
                    ..grant
                },
                revision: [8; 16],
            },
            PreparedChange::Grant {
                host,
                grant: ExecPeerGrant {
                    generation: 9,
                    ..grant
                },
                revision: [8; 16],
            },
            PreparedChange::Grant {
                host,
                grant,
                revision: [9; 16],
            },
        ] {
            assert_ne!(original, changed.review_text().unwrap());
        }
    }
}
