use std::collections::BTreeSet;

use bytes::Bytes;
use octoii_runtime::{APPROVAL_REQUEST, DeviceApprover, HostClock};
use octoii_storage::{
    BlobAttach, LeaseGuard, ReadView, StoreError, Volume, VolumeReader, WriteOp,
    keys::StoreKey,
    native::{NativeReadSnapshot, NativeVolumeStore},
};
use {
    octoii_core::{
        DispatchId, EnvelopeKind, EnvelopeSender, GateError, HostId, MailboxEnvelope, NoticeKind,
        ProcRecord, SessionId, SystemEvent,
    },
    octoii_protocol::approval::{
        ApprovalChoice, ApprovalReceipt, ApprovalRequest, ApprovalStatus, ApprovalTicket,
        is_approval_intent,
    },
};

use super::{
    ADMISSION_KEY, LEASE_MS, Result, StateStore, StoredAdmission, decode,
    exec_authority::observe_replica_lease,
    host_error, invalid_store,
    mailbox::{MailboxInput, stage_mailbox},
    put_typed, records,
};

const HEADS: usize = 16;
const APPROVAL_TTL_MS: u64 = 5 * 60 * 1000;

struct DeviceApproval<'a> {
    request: ApprovalRequest,
    view: NativeReadSnapshot,
    store: &'a NativeVolumeStore,
    approver: &'a DeviceApprover,
    pending: Option<ApprovalChoice>,
}

impl StateStore {
    pub(crate) async fn review_device_approval(
        &self,
        session: SessionId,
        id: DispatchId,
        clock: HostClock,
    ) -> Result<ApprovalRequest> {
        let approval = self.device_approval(session, id, clock.clone()).await?;
        if approval.pending.is_some() {
            return Err(GateError::AlreadyExists.into());
        }
        Ok(approval.request)
    }

    pub(crate) async fn submit_device_approval(
        &self,
        session: SessionId,
        id: DispatchId,
        review_digest: [u8; 32],
        choice: ApprovalChoice,
        clock: HostClock,
    ) -> Result<()> {
        let approval = self.device_approval(session, id, clock.clone()).await?;
        if approval.request.ticket.review_digest() != review_digest {
            return Err(GateError::Unauthorized.into());
        }
        match approval.pending {
            Some(existing) if existing != choice => return Err(GateError::AlreadyExists.into()),
            Some(_) => {} // Retry publication of the same previously signed decision.
            None => {
                approval
                    .approver
                    .decide(
                        approval.store,
                        &approval.request,
                        approval.view.cursor(),
                        choice,
                        clock.now_ms(),
                    )
                    .await?
            }
        }
        let id = approval.view.cursor().volume();
        match approval.store.rebase_inbox(id, 0).await {
            Err(StoreError::GcPublicationFenced { cutoff_ms }) => {
                approval.store.rebase_inbox(id, cutoff_ms).await?;
            }
            result => result?,
        }
        Ok(())
    }

    async fn device_approval(
        &self,
        session: SessionId,
        id: DispatchId,
        clock: HostClock,
    ) -> Result<DeviceApproval<'_>> {
        let replicas = self.exec_replicas.as_ref().ok_or(GateError::Unauthorized)?;
        let (volume, store, approver) = replicas.approval_scope(session)?;
        let view = store.open_view(volume).await?;
        let request = approver.request(&view, id).await?;
        let ticket = &request.ticket;
        if ticket.session != session {
            return Err(GateError::Unauthorized.into());
        }
        if view.get(&receipt_key(ticket.approver, id)).await?.is_some() {
            return Err(GateError::AlreadyExists.into());
        }
        if view.cursor().epoch() != ticket.lease_epoch || clock.now_ms() >= ticket.expires_ms {
            return Err(GateError::Expired.into());
        }
        let proc = view
            .get(&StoreKey::Proc(ticket.target.proc_id.0).encode())
            .await?
            .ok_or(GateError::StaleInstance)?;
        let proc = records::PROC.decode(&proc)?;
        let admission = view
            .get(
                &StoreKey::Driver {
                    proc: ticket.target.proc_id.0,
                    key: ADMISSION_KEY,
                }
                .encode(),
            )
            .await?
            .ok_or(GateError::StaleInstance)?;
        let admission: StoredAdmission = decode(&admission)?;
        if proc.host != ticket.writer
            || proc.session_id != session
            || proc.instance() != ticket.target
            || admission.policy.instance != ticket.target
            || !proc.state.accepts_input()
            || admission.stopping
        {
            return Err(GateError::StaleInstance.into());
        }
        if admission.policy.checkout_generation != ticket.checkout_generation {
            return Err(GateError::Expired.into());
        }
        let pending = approver.pending_decision(&view, ticket).await?;
        let lease_expires =
            observe_replica_lease(store, volume, ticket.writer, ticket.lease_epoch).await?;
        if clock.now_ms() >= lease_expires.min(ticket.expires_ms) {
            return Err(GateError::Expired.into());
        }
        Ok(DeviceApproval {
            request,
            view,
            store,
            approver,
            pending,
        })
    }

    pub(crate) async fn request_approval(
        &self,
        target: &ProcRecord,
        approver: HostId,
        checkout_generation: u64,
        text: String,
    ) -> Result<ApprovalTicket> {
        let volume = Volume::Session(target.session_id.0);
        if !self
            .hub_approvers
            .get(&target.session_id)
            .is_some_and(|signers| signers.contains(&approver.0))
        {
            return Err(GateError::Unauthorized.into());
        }
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        if lease.holder.0 == approver.0 {
            return Err(GateError::Unauthorized.into());
        }
        let now = self.volumes.lease_time(&lease).await?.physical_ms;
        let view = self.volumes.open_view(volume).await?;
        let ticket = ApprovalTicket {
            id: DispatchId(rand::random()),
            session: target.session_id,
            volume: self.volumes.volume_id(volume).0,
            target: target.instance(),
            approver,
            writer: HostId(lease.holder.0),
            lease_epoch: lease.epoch,
            checkout_generation,
            expires_ms: now.checked_add(APPROVAL_TTL_MS).ok_or(GateError::Expired)?,
            input_digest: ApprovalRequest::digest(&text),
        };
        let key = request_key(ticket.id);
        let row = ApprovalRequest {
            ticket: ticket.clone(),
            text,
        };
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![
                    WriteOp::ExpectAbsent { key: key.clone() },
                    put_typed(key, APPROVAL_REQUEST, &row)?,
                ],
            )
            .await?;
        Ok(ticket)
    }
}

impl super::SessionStore {
    pub(crate) async fn consume_session_inbox(
        &self,
        checkout_generation: Option<u64>,
        eligible: &BTreeSet<octoii_core::ProcInstance>,
        current: impl AsyncFn() -> bool,
        exits: &mut Vec<super::RemoteExitProjection>,
    ) -> Result<()> {
        let session = self.session;
        let volume = Volume::Session(session.0);
        let cache = self.volumes.open_view(volume).await?;
        if cache.read_inbox_pending(HEADS).await?.is_empty() {
            return Ok(());
        }
        drop(cache);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let batches = self.volumes.peek_heads(&lease, HEADS).await?;
        for batch in batches {
            let now = self.volumes.lease_time(&lease).await?.physical_ms;
            let view = self.volumes.open_view(volume).await?;
            let mut writes = Vec::new();
            let mut mailbox = self
                .volumes
                .orchestration_batch::<MailboxEnvelope>(session.0, &view)?;
            let mut committed_exits = Vec::new();
            let mut seen = BTreeSet::new();
            for entry in batch.entries {
                let id = DispatchId(entry.id);
                let sender = HostId(batch.writer.0);
                if !seen.insert(id) {
                    continue;
                }
                if !is_approval_intent(&entry.payload) {
                    if crate::peer_mesh::protocol::ExecExit::is_payload(&entry.payload)
                        && super::exec_receipts::consume_exit(
                            &view,
                            &lease,
                            sender,
                            &entry,
                            now,
                            &mut writes,
                            &mut committed_exits,
                        )
                        .await?
                    {
                        continue;
                    }
                    let key = StoreKey::InboxQuarantine {
                        sender: sender.0,
                        id: id.0,
                    }
                    .encode();
                    if view.get(&key).await?.is_none() {
                        let value = records::QUARANTINED_INBOX.encode(&entry)?.into();
                        writes.push(WriteOp::ExpectAbsent { key: key.clone() });
                        writes.push(WriteOp::Put {
                            key,
                            value,
                            blobs: entry.blobs.into_iter().map(BlobAttach::Existing).collect(),
                        });
                    }
                    continue;
                }
                let key = receipt_key(sender, id);
                if view.get(&key).await?.is_some() {
                    continue;
                }
                let request = view.get(&request_key(id)).await?;
                let mut status = ApprovalStatus::Rejected;
                if let Some(wire) = request {
                    let request = APPROVAL_REQUEST.decode(&wire)?;
                    let ticket = &request.ticket;
                    if ticket.approver == sender
                        && entry.sender == batch.writer
                        && ticket.id == id
                        && ticket.session == session
                        && ticket.volume == lease.volume.0
                        && request.matches_ticket()
                        && entry.blobs.is_empty()
                        && let Ok(choice) = ticket.verify_intent(&entry.payload)
                    {
                        if !lease_matches(ticket, &lease)
                            || now >= ticket.expires_ms
                            || checkout_generation != Some(ticket.checkout_generation)
                        {
                            status = ApprovalStatus::Expired;
                        } else if choice == ApprovalChoice::Approve
                            && eligible.contains(&ticket.target)
                            && view.get(&decision_key(id)).await?.is_none()
                            && view
                                .get(&StoreKey::Dispatch(id.0).encode())
                                .await?
                                .is_none()
                        {
                            status = ApprovalStatus::Accepted;
                            writes.push(put_typed(
                                decision_key(id),
                                records::APPROVAL_TICKET,
                                ticket,
                            )?);
                            stage_mailbox(
                                &mut mailbox,
                                ticket.target,
                                MailboxInput {
                                    from: EnvelopeSender::System,
                                    kind: EnvelopeKind::System {
                                        event: SystemEvent::Wakeup {
                                            source: "approval".into(),
                                        },
                                    },
                                    body: String::new(),
                                    artifacts: Vec::new(),
                                    correlation: Some(hex::encode(id.0)),
                                    created_ms: now,
                                    effect: None,
                                },
                            )
                            .await?;
                        }
                    }
                }
                let receipt = ApprovalReceipt {
                    sender,
                    id,
                    status,
                    signed: entry.payload.to_vec(),
                };
                writes.push(WriteOp::ExpectAbsent { key: key.clone() });
                writes.push(put_typed(key, records::APPROVAL_RECEIPT, &receipt)?);
                writes.push(WriteOp::Put {
                    key: StoreKey::ApprovalReceiptIndex {
                        time_ms: now,
                        sender: sender.0,
                        id: id.0,
                    }
                    .encode(),
                    value: Bytes::new(),
                    blobs: Vec::new(),
                });
            }
            writes.push(WriteOp::AckInboxHead {
                writer: batch.writer,
                head_hash: batch.head_hash,
                batch_digest: batch.batch_digest,
            });
            if !current().await {
                return Err(GateError::StaleWorkspace.into());
            }
            self.volumes
                .commit_orchestration(&lease, mailbox, writes)
                .await?;
            exits.extend(committed_exits);
        }
        Ok(())
    }
}

impl StateStore {
    pub(crate) async fn verify_approved_dispatch(
        &self,
        id: DispatchId,
        text: &str,
        proc: &ProcRecord,
        checkout_generation: u64,
        lease: &LeaseGuard,
        view: &impl ReadView,
    ) -> Result<Option<u64>> {
        let Some(wire) = view.get(&decision_key(id)).await? else {
            return Ok(None);
        };
        let ticket = records::APPROVAL_TICKET.decode(&wire)?;
        if ticket.session != proc.session_id
            || ticket.target != proc.instance()
            || ticket.id != id
            || ticket.volume != lease.volume.0
            || ticket.input_digest != ApprovalRequest::digest(text)
        {
            return Err(invalid_store("approved delivery differs from its request"));
        }
        let now = self.volumes.lease_time(lease).await?.physical_ms;
        let expired = !lease_matches(&ticket, lease)
            || now >= ticket.expires_ms
            || checkout_generation != ticket.checkout_generation;
        if !expired {
            let (receipt, _) = accepted_receipt(view, &ticket).await?;
            if ticket.verify(&receipt.signed, now).map_err(host_error)? != ApprovalChoice::Approve {
                return Err(invalid_store("a signed denial cannot authorize delivery"));
            }
            return Ok(Some(ticket.expires_ms));
        }
        Err(GateError::Expired.into())
    }

    async fn approved_prompt(&self, session: SessionId, id: DispatchId) -> Result<String> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let wire = view
            .get(&request_key(id))
            .await?
            .ok_or(GateError::Unauthorized)?;
        let request = APPROVAL_REQUEST.decode(&wire)?;
        if request.ticket.session != session || request.ticket.id != id || !request.matches_ticket()
        {
            return Err(GateError::Unauthorized.into());
        }
        Ok(request.text)
    }
}

impl super::StoreActor {
    pub(crate) async fn approved_prompt(
        &self,
        session: SessionId,
        id: DispatchId,
    ) -> Result<String> {
        self.call(move |store| Box::pin(async move { store.approved_prompt(session, id).await }))
            .await
    }
}

pub(crate) async fn settlement(
    view: &impl ReadView,
    id: DispatchId,
    proc: &ProcRecord,
    result: NoticeKind,
) -> Result<Vec<WriteOp>> {
    let Some(wire) = view.get(&decision_key(id)).await? else {
        return Ok(Vec::new());
    };
    let ticket = records::APPROVAL_TICKET.decode(&wire)?;
    if ticket.id != id || ticket.target != proc.instance() || ticket.session != proc.session_id {
        return Err(invalid_store(
            "approval receipt is outside this Proc dispatch",
        ));
    }
    let (receipt, wire) = accepted_receipt(view, &ticket).await?;
    let status = match result {
        NoticeKind::Completed => ApprovalStatus::Executed,
        NoticeKind::Unknown => ApprovalStatus::Unknown,
        NoticeKind::Expired => ApprovalStatus::Expired,
        _ => ApprovalStatus::Failed,
    };
    receipt_ops(receipt, &wire, status)
}

fn lease_matches(ticket: &ApprovalTicket, lease: &LeaseGuard) -> bool {
    ticket.lease_epoch == lease.epoch && ticket.writer.0 == lease.holder.0
}

async fn accepted_receipt(
    view: &impl ReadView,
    ticket: &ApprovalTicket,
) -> Result<(ApprovalReceipt, Bytes)> {
    let key = receipt_key(ticket.approver, ticket.id);
    let wire = view
        .get(&key)
        .await?
        .ok_or_else(|| invalid_store("missing accepted approval receipt"))?;
    let receipt = records::APPROVAL_RECEIPT.decode(&wire)?;
    if receipt.id != ticket.id
        || receipt.sender != ticket.approver
        || receipt.status != ApprovalStatus::Accepted
    {
        return Err(invalid_store(
            "approval receipt cannot authorize the delivery",
        ));
    }
    Ok((receipt, wire))
}

fn receipt_ops(
    mut receipt: ApprovalReceipt,
    prior: &[u8],
    status: ApprovalStatus,
) -> Result<Vec<WriteOp>> {
    receipt.status = status;
    let key = receipt_key(receipt.sender, receipt.id);
    Ok(vec![
        WriteOp::ExpectHash {
            key: key.clone(),
            blake3: *blake3::hash(prior).as_bytes(),
        },
        put_typed(key, records::APPROVAL_RECEIPT, &receipt)?,
    ])
}

fn request_key(id: DispatchId) -> Bytes {
    StoreKey::ApprovalRequest(&id.0).encode()
}

fn decision_key(id: DispatchId) -> Bytes {
    StoreKey::ApprovalDecision(&id.0).encode()
}

fn receipt_key(sender: HostId, id: DispatchId) -> Bytes {
    StoreKey::ApprovalReceipt {
        sender: sender.0,
        id: id.0,
    }
    .encode()
}
