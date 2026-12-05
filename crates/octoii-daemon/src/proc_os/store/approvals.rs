use std::collections::BTreeSet;

use bytes::Bytes;
use octoii_core::proc_kernel::{
    DispatchId, GateError, HostId, MobileApprovalReceipt, MobileApprovalRequest,
    MobileApprovalStatus, MobileApprovalTicket, NoticeKind, ProcRecord, SessionId,
    is_mobile_approval,
};
use octoii_storage::{
    BlobAttach, LeaseGuard, OutboxMessage, ReadView, SessionKey, Volume, WriteOp,
};

use super::{LEASE_MS, ProcStore, QueuedInput, Result, decode, host_error, invalid_store, put};

const HEADS: usize = 16;
const APPROVAL_TTL_MS: u64 = 5 * 60 * 1000;

impl ProcStore {
    pub(in crate::proc_os) async fn request_mobile_approval(
        &self,
        target: &ProcRecord,
        approver: HostId,
        checkout_generation: u64,
        text: String,
    ) -> Result<MobileApprovalTicket> {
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
        let ticket = MobileApprovalTicket {
            id: DispatchId(rand::random()),
            session: target.session_id,
            volume: self.volumes.volume_id(volume).0,
            target: target.instance(),
            approver,
            writer: HostId(lease.holder.0),
            lease_epoch: lease.epoch,
            checkout_generation,
            expires_ms: now.checked_add(APPROVAL_TTL_MS).ok_or(GateError::Expired)?,
            input_digest: *blake3::hash(text.as_bytes()).as_bytes(),
        };
        let key = request_key(ticket.id);
        let row = MobileApprovalRequest {
            ticket: ticket.clone(),
            text,
        };
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![WriteOp::ExpectAbsent { key: key.clone() }, put(key, &row)?],
            )
            .await?;
        Ok(ticket)
    }

    pub(in crate::proc_os) async fn consume_session_inbox(
        &self,
        session: SessionId,
        checkout_generation: impl Fn() -> Option<u64>,
        eligible: impl Fn(&MobileApprovalTicket) -> bool,
        exits: &mut Vec<super::RemoteExitProjection>,
    ) -> Result<()> {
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
            let mut committed_exits = Vec::new();
            let mut seen = BTreeSet::new();
            for entry in batch.entries {
                let id = DispatchId(entry.id);
                let sender = HostId(batch.writer.0);
                if !seen.insert(id) {
                    continue;
                }
                if !is_mobile_approval(&entry.payload) {
                    if crate::exec_protocol::ExecExit::is_payload(&entry.payload)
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
                    let key = SessionKey::InboxQuarantine {
                        sender: sender.0,
                        id: id.0,
                    }
                    .encode();
                    if view.get(&key).await?.is_none() {
                        let value = postcard::to_stdvec(&entry).map_err(host_error)?.into();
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
                let mut status = MobileApprovalStatus::Rejected;
                if let Some(wire) = request {
                    let request: MobileApprovalRequest = decode(&wire)?;
                    let ticket = &request.ticket;
                    if ticket.approver == sender
                        && entry.sender == batch.writer
                        && ticket.id == id
                        && ticket.session == session
                        && ticket.volume == lease.volume.0
                        && request.matches_ticket()
                    {
                        let valid_signature = ticket.verify_intent(&entry.payload).is_ok();
                        if valid_signature {
                            let ready_key = SessionKey::ReadyDelivery(id.0).encode();
                            if !lease_matches(ticket, &lease)
                                || now >= ticket.expires_ms
                                || checkout_generation() != Some(ticket.checkout_generation)
                            {
                                status = MobileApprovalStatus::Expired;
                            } else if eligible(ticket)
                                && view.get(&decision_key(id)).await?.is_none()
                                && view.get(&ready_key).await?.is_none()
                                && view
                                    .get(&SessionKey::Dispatch(id.0).encode())
                                    .await?
                                    .is_none()
                            {
                                status = MobileApprovalStatus::Accepted;
                                writes.push(put(decision_key(id), ticket)?);
                                let ready = OutboxMessage {
                                    dispatch_id: id.0,
                                    source: session.0,
                                    target: session.0,
                                    recipient: ticket.target.proc_id.0,
                                    payload: postcard::to_stdvec(&QueuedInput {
                                        target: ticket.target,
                                        text: Some(request.text),
                                    })
                                    .map_err(host_error)?
                                    .into(),
                                };
                                writes.push(WriteOp::ExpectAbsent {
                                    key: ready_key.clone(),
                                });
                                writes.push(put(ready_key, &ready)?);
                            }
                        }
                    }
                }
                let receipt = MobileApprovalReceipt {
                    sender,
                    id,
                    status,
                    signed: entry.payload.to_vec(),
                };
                writes.push(WriteOp::ExpectAbsent { key: key.clone() });
                writes.push(put(key, &receipt)?);
                writes.push(WriteOp::Put {
                    key: SessionKey::ApprovalReceiptIndex {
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
            self.volumes
                .commit(volume, &lease, Some(view.cursor()), writes)
                .await?;
            exits.extend(committed_exits);
        }
        Ok(())
    }

    pub(super) async fn verify_approved_dispatch(
        &self,
        delivery: &OutboxMessage,
        text: &str,
        proc: &ProcRecord,
        checkout_generation: u64,
        lease: &LeaseGuard,
        view: &impl ReadView,
    ) -> Result<Option<u64>> {
        let id = DispatchId(delivery.dispatch_id);
        let Some(wire) = view.get(&decision_key(id)).await? else {
            return Ok(None);
        };
        let ticket: MobileApprovalTicket = decode(&wire)?;
        if ticket.session != proc.session_id
            || ticket.target != proc.instance()
            || ticket.id != id
            || ticket.volume != lease.volume.0
            || ticket.input_digest != *blake3::hash(text.as_bytes()).as_bytes()
        {
            return Err(invalid_store("approved delivery differs from its request"));
        }
        let now = self.volumes.lease_time(lease).await?.physical_ms;
        let expired = !lease_matches(&ticket, lease)
            || now >= ticket.expires_ms
            || checkout_generation != ticket.checkout_generation;
        if !expired {
            let (receipt, _) = accepted_receipt(view, &ticket).await?;
            ticket.verify(&receipt.signed, now).map_err(host_error)?;
            return Ok(Some(ticket.expires_ms));
        }
        self.expire_ready(&ticket, delivery, lease, view).await?;
        Err(GateError::Expired.into())
    }

    pub(in crate::proc_os) async fn expire_ready_approval(
        &self,
        delivery: &OutboxMessage,
        generation: Option<u64>,
        now_hint: u64,
    ) -> Result<bool> {
        let volume = Volume::Session(delivery.target);
        let id = DispatchId(delivery.dispatch_id);
        let view = self.volumes.open_view(volume).await?;
        let Some(wire) = view.get(&decision_key(id)).await? else {
            return Ok(false);
        };
        let ticket: MobileApprovalTicket = decode(&wire)?;
        if ticket.id != id
            || ticket.session.0 != delivery.target
            || ticket.volume != self.volumes.volume_id(volume).0
        {
            return Err(invalid_store("approval and ready delivery do not match"));
        }
        if generation == Some(ticket.checkout_generation)
            && view.cursor().epoch() == ticket.lease_epoch
            && now_hint < ticket.expires_ms
        {
            return Ok(false);
        }
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let now = self.volumes.lease_time(&lease).await?.physical_ms;
        if lease_matches(&ticket, &lease)
            && generation == Some(ticket.checkout_generation)
            && now < ticket.expires_ms
        {
            return Ok(false);
        }
        let view = self.volumes.open_view(volume).await?;
        self.expire_ready(&ticket, delivery, &lease, &view).await?;
        Ok(true)
    }

    async fn expire_ready(
        &self,
        ticket: &MobileApprovalTicket,
        delivery: &OutboxMessage,
        lease: &LeaseGuard,
        view: &impl ReadView,
    ) -> Result<()> {
        let (receipt, receipt_wire) = accepted_receipt(view, ticket).await?;
        let mut writes = receipt_ops(receipt, &receipt_wire, MobileApprovalStatus::Expired)?;
        let key = SessionKey::ReadyDelivery(ticket.id.0).encode();
        let encoded = postcard::to_stdvec(delivery).map_err(host_error)?;
        writes.push(WriteOp::ExpectHash {
            key: key.clone(),
            blake3: *blake3::hash(&encoded).as_bytes(),
        });
        writes.push(WriteOp::Delete { key });
        self.volumes
            .commit(
                Volume::Session(ticket.session.0),
                lease,
                Some(view.cursor()),
                writes,
            )
            .await?;
        Ok(())
    }
}

pub(super) async fn settlement(
    view: &impl ReadView,
    id: DispatchId,
    proc: &ProcRecord,
    result: NoticeKind,
) -> Result<Vec<WriteOp>> {
    let Some(wire) = view.get(&decision_key(id)).await? else {
        return Ok(Vec::new());
    };
    let ticket: MobileApprovalTicket = decode(&wire)?;
    if ticket.id != id || ticket.target != proc.instance() || ticket.session != proc.session_id {
        return Err(invalid_store(
            "approval receipt is outside this Proc dispatch",
        ));
    }
    let (receipt, wire) = accepted_receipt(view, &ticket).await?;
    let status = match result {
        NoticeKind::Completed => MobileApprovalStatus::Executed,
        NoticeKind::Unknown => MobileApprovalStatus::Unknown,
        NoticeKind::Expired => MobileApprovalStatus::Expired,
        _ => MobileApprovalStatus::Failed,
    };
    receipt_ops(receipt, &wire, status)
}

fn lease_matches(ticket: &MobileApprovalTicket, lease: &LeaseGuard) -> bool {
    ticket.lease_epoch == lease.epoch && ticket.writer.0 == lease.holder.0
}

async fn accepted_receipt(
    view: &impl ReadView,
    ticket: &MobileApprovalTicket,
) -> Result<(MobileApprovalReceipt, Bytes)> {
    let key = receipt_key(ticket.approver, ticket.id);
    let wire = view
        .get(&key)
        .await?
        .ok_or_else(|| invalid_store("missing accepted approval receipt"))?;
    let receipt: MobileApprovalReceipt = decode(&wire)?;
    if receipt.id != ticket.id
        || receipt.sender != ticket.approver
        || receipt.status != MobileApprovalStatus::Accepted
    {
        return Err(invalid_store(
            "approval receipt cannot authorize the delivery",
        ));
    }
    Ok((receipt, wire))
}

fn receipt_ops(
    mut receipt: MobileApprovalReceipt,
    prior: &[u8],
    status: MobileApprovalStatus,
) -> Result<Vec<WriteOp>> {
    receipt.status = status;
    let key = receipt_key(receipt.sender, receipt.id);
    Ok(vec![
        WriteOp::ExpectHash {
            key: key.clone(),
            blake3: *blake3::hash(prior).as_bytes(),
        },
        put(key, &receipt)?,
    ])
}

fn request_key(id: DispatchId) -> Bytes {
    SessionKey::ApprovalRequest(&id.0).encode()
}

fn decision_key(id: DispatchId) -> Bytes {
    SessionKey::ApprovalDecision(&id.0).encode()
}

fn receipt_key(sender: HostId, id: DispatchId) -> Bytes {
    SessionKey::ApprovalReceipt {
        sender: sender.0,
        id: id.0,
    }
    .encode()
}
