//! Durable, one-use local approval records for exact operator changes.

use octoii_storage::{
    LeaseGuard, ReadView, Volume, WriteOp,
    codec::{RecordFamily, VersionedRecord, families},
    keys::StoreKey,
};
use serde::{Deserialize, Serialize};
use {
    octoii_core::{DispatchId, GateError, HostId, ProcClaims, SessionId},
    octoii_protocol::approval::{
        ApprovalChoice, ApprovalReceipt, ApprovalRequest, ApprovalStatus, ApprovalTicket,
    },
};

use crate::peer_mesh::peer_management::PreparedChange;

use super::{LEASE_MS, Result, StateStore, decode, host_error, put};

const REVIEW_TTL_MS: u64 = 5 * 60 * 1_000;

#[derive(Serialize, Deserialize)]
pub(crate) struct OperatorApproval {
    pub(crate) review: ApprovalRequest,
    pub(crate) action: PreparedChange,
    receipt: Option<ApprovalReceipt>,
}

impl VersionedRecord for OperatorApproval {
    const FAMILY: RecordFamily = families::OPERATOR_APPROVAL;
}

impl OperatorApproval {
    fn validate(&self, host: HostId, volume: [u8; 16], now_ms: u64) -> Result<()> {
        let ticket = &self.review.ticket;
        if ticket.approver != host
            || ticket.writer != host
            || ticket.volume != volume
            || !self.review.matches_ticket()
            || self.review.text != self.action.review_text()?
        {
            return Err(GateError::Unauthorized.into());
        }
        if self.receipt.is_some() {
            return Err(GateError::AlreadyExists.into());
        }
        if now_ms >= ticket.expires_ms {
            return Err(GateError::Expired.into());
        }
        Ok(())
    }
}

impl StateStore {
    pub(crate) async fn request_operator_approval(
        &self,
        host: HostId,
        claims: &ProcClaims,
        checkout_generation: u64,
        action: PreparedChange,
        now_ms: u64,
    ) -> Result<ApprovalTicket> {
        let volume = Volume::Session(claims.session.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let record = self.new_operator_approval(
            host,
            claims,
            checkout_generation,
            action,
            DispatchId(rand::random()),
            now_ms,
            &lease,
        )?;
        let ticket = record.review.ticket.clone();
        let key = StoreKey::OperatorApproval(ticket.id.0).encode();
        let view = self.volumes.open_view(volume).await?;
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![
                    WriteOp::ExpectAbsent { key: key.clone() },
                    put(key, &record)?,
                ],
            )
            .await?;
        Ok(ticket)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_operator_approval(
        &self,
        host: HostId,
        claims: &ProcClaims,
        checkout_generation: u64,
        action: PreparedChange,
        id: DispatchId,
        now_ms: u64,
        lease: &LeaseGuard,
    ) -> Result<OperatorApproval> {
        if lease.holder.0 != host.0 {
            return Err(GateError::Unauthorized.into());
        }
        let expires_ms = now_ms
            .checked_add(REVIEW_TTL_MS)
            .ok_or(GateError::Expired)?
            .min(claims.expires_ms);
        if expires_ms <= now_ms {
            return Err(GateError::Expired.into());
        }
        let text = action.review_text()?;
        Ok(OperatorApproval {
            review: ApprovalRequest {
                ticket: ApprovalTicket {
                    id,
                    session: claims.session,
                    volume: self.volumes.volume_id(Volume::Session(claims.session.0)).0,
                    target: claims.instance,
                    approver: host,
                    writer: host,
                    lease_epoch: lease.epoch,
                    checkout_generation,
                    expires_ms,
                    input_digest: ApprovalRequest::digest(&text),
                },
                text,
            },
            action,
            receipt: None,
        })
    }

    pub(super) async fn operator_approval_choice(
        &self,
        host: HostId,
        ticket: &ApprovalTicket,
        action: &PreparedChange,
        now_ms: u64,
    ) -> Result<Option<ApprovalChoice>> {
        self.operator_effect_lease(host, ticket).await?;
        let volume = Volume::Session(ticket.session.0);
        let view = self.volumes.open_view(volume).await?;
        let key = StoreKey::OperatorApproval(ticket.id.0).encode();
        let bytes = view.get(&key).await?.ok_or(GateError::Unauthorized)?;
        let row: OperatorApproval = decode(&bytes)?;
        if &row.review.ticket != ticket
            || row.review.text != action.review_text()?
            || row.review.text != row.action.review_text()?
            || !row.review.matches_ticket()
        {
            return Err(GateError::Unauthorized.into());
        }
        if now_ms >= ticket.expires_ms {
            return Err(GateError::Expired.into());
        }
        row.receipt
            .as_ref()
            .map(|receipt| ticket.verify(&receipt.signed, now_ms).map_err(host_error))
            .transpose()
    }

    pub(crate) async fn operator_approval(
        &self,
        host: HostId,
        session: SessionId,
        id: DispatchId,
        now_ms: u64,
    ) -> Result<Option<OperatorApproval>> {
        let volume = Volume::Session(session.0);
        let view = self.volumes.open_view(volume).await?;
        let key = StoreKey::OperatorApproval(id.0).encode();
        let Some(bytes) = view.get(&key).await? else {
            return Ok(None);
        };
        let record: OperatorApproval = decode(&bytes)?;
        record.validate(host, self.volumes.volume_id(volume).0, now_ms)?;
        if record.review.ticket.id != id || record.review.ticket.session != session {
            return Err(GateError::Unauthorized.into());
        }
        Ok(Some(record))
    }

    pub(crate) async fn decide_operator_effect(
        &self,
        host: HostId,
        ticket: &ApprovalTicket,
        signed: Vec<u8>,
        review_digest: [u8; 32],
        now_ms: u64,
    ) -> Result<Option<PreparedChange>> {
        let volume = Volume::Session(ticket.session.0);
        let lease = self.operator_effect_lease(host, ticket).await?;
        let view = self.volumes.open_view(volume).await?;
        let key = StoreKey::OperatorApproval(ticket.id.0).encode();
        let bytes = view.get(&key).await?.ok_or(GateError::Unauthorized)?;
        let mut row: OperatorApproval = decode(&bytes)?;
        row.validate(host, self.volumes.volume_id(volume).0, now_ms)?;
        if &row.review.ticket != ticket || ticket.review_digest() != review_digest {
            return Err(GateError::Unauthorized.into());
        }
        let choice = ticket.verify(&signed, now_ms).map_err(host_error)?;
        let approved = choice == ApprovalChoice::Approve;
        // Consume the exact signed approval before invoking the effect.
        row.receipt = Some(ApprovalReceipt {
            sender: host,
            id: ticket.id,
            status: if approved {
                ApprovalStatus::Accepted
            } else {
                ApprovalStatus::Rejected
            },
            signed,
        });
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![
                    WriteOp::ExpectHash {
                        key: key.clone(),
                        blake3: *blake3::hash(&bytes).as_bytes(),
                    },
                    put(key, &row)?,
                ],
            )
            .await?;
        Ok(approved.then_some(row.action))
    }

    async fn operator_effect_lease(
        &self,
        host: HostId,
        ticket: &ApprovalTicket,
    ) -> Result<LeaseGuard> {
        let volume = Volume::Session(ticket.session.0);
        if ticket.writer != host || ticket.volume != self.volumes.volume_id(volume).0 {
            return Err(GateError::Unauthorized.into());
        }
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        if lease.holder.0 != host.0 || lease.epoch != ticket.lease_epoch {
            return Err(GateError::Expired.into());
        }
        Ok(lease)
    }
}
