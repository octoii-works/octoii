use ed25519_dalek::SigningKey;
use octoii_client::projection::{ApprovalSnapshot, read_approval_activity};
use octoii_core::{
    ApprovalChoice, ApprovalRequest, ApprovalTicket, DispatchId, HostId as DeviceHostId, SessionId,
};
use octoii_storage::{
    Cursor, HostId, InboxEntry, InboxStore, ReadView, StoreError, StoreKey, Volume,
};

/// A paired device's signing identity, supplied by the mobile host's secure UI.
pub struct DeviceApprover(SigningKey);

/// Canonical request and exact verified snapshot shown by the host for confirmation.
pub struct ApprovalReview {
    request: ApprovalRequest,
    cursor: Cursor,
}

impl ApprovalReview {
    pub fn request(&self) -> &ApprovalRequest {
        &self.request
    }
}

impl DeviceApprover {
    pub fn new(identity: SigningKey) -> Self {
        Self(identity)
    }

    /// Project this device's activity from an online or cached verified Session view.
    pub async fn activity(
        &self,
        view: &impl ReadView,
        session: SessionId,
        now_ms: u64,
    ) -> Result<ApprovalSnapshot, StoreError> {
        let device = DeviceHostId::from_verifying_key(&self.0.verifying_key());
        if view.cursor().volume() != Volume::Session(session.0).id(HostId(device.0)) {
            return Err(StoreError::Unauthorized);
        }
        let mut snapshot = read_approval_activity(view, session, now_ms).await?;
        snapshot
            .activity
            .retain(|approval| approval.key.sender == device);
        Ok(snapshot)
    }

    /// Prepare a still-valid request for the host's explicit device confirmation.
    pub async fn review(
        &self,
        view: &impl ReadView,
        id: DispatchId,
        now_ms: u64,
    ) -> Result<ApprovalReview, StoreError> {
        let request = self.request(view, id).await?;
        let cursor = view.cursor().clone();
        if now_ms >= request.ticket.expires_ms || cursor.epoch() != request.ticket.lease_epoch {
            return Err(StoreError::Expired);
        }
        let receipt = StoreKey::ApprovalReceipt {
            sender: request.ticket.approver.0,
            id: id.0,
        };
        if view.get(&receipt.encode()).await?.is_some()
            || self
                .pending_decision(view, &request.ticket)
                .await?
                .is_some()
        {
            return Err(StoreError::PreconditionFailed {
                key: receipt.encode(),
                kind: octoii_storage::PreconditionKind::AlreadyExists,
            });
        }
        Ok(ApprovalReview { request, cursor })
    }

    /// Find the device's immutable detached decision for a reviewed ticket.
    pub async fn pending_decision(
        &self,
        view: &impl ReadView,
        ticket: &ApprovalTicket,
    ) -> Result<Option<ApprovalChoice>, StoreError> {
        if !ticket
            .approver
            .matches_verifying_key(&self.0.verifying_key())
            || ticket.volume != view.cursor().volume().0
        {
            return Err(StoreError::Unauthorized);
        }
        let heads = view.read_inbox_pending(128).await?;
        let Some(entry) = heads
            .iter()
            .filter(|batch| batch.writer.0 == ticket.approver.0)
            .flat_map(|batch| &batch.entries)
            .find(|entry| entry.id == ticket.id.0)
        else {
            return Ok(None);
        };
        if entry.sender.0 != ticket.approver.0 || !entry.blobs.is_empty() {
            return Err(StoreError::Unauthorized);
        }
        ticket
            .verify_intent(&entry.payload)
            .map(Some)
            .map_err(|_| StoreError::Unauthorized)
    }

    /// Queue the reviewed request only after the trusted host confirms it with the user.
    pub async fn decide_review(
        &self,
        inbox: &impl InboxStore,
        review: ApprovalReview,
        choice: ApprovalChoice,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.decide(inbox, &review.request, &review.cursor, choice, now_ms)
            .await
    }

    /// Refresh the Session and publish the detached approvals after reconnecting.
    /// A publication fence returns the trusted cutoff for a later retry.
    pub async fn reconnect(
        &self,
        store: &octoii_storage::native::NativeVolumeStore,
        session: SessionId,
        cutoff_ms: u64,
    ) -> Result<(), StoreError> {
        let volume = Volume::Session(session.0).id(HostId(
            DeviceHostId::from_verifying_key(&self.0.verifying_key()).0,
        ));
        store.refresh_hub(volume).await?;
        store.rebase_inbox(volume, cutoff_ms).await
    }

    /// Load the canonical text from a verified view before asking for user confirmation.
    pub async fn request(
        &self,
        view: &impl ReadView,
        id: DispatchId,
    ) -> Result<ApprovalRequest, StoreError> {
        let wire = view
            .get(&StoreKey::ApprovalRequest(&id.0).encode())
            .await?
            .ok_or(StoreError::Unauthorized)?;
        let (request, trailing): (ApprovalRequest, _) =
            postcard::take_from_bytes(&wire).map_err(|_| StoreError::Unauthorized)?;
        if !trailing.is_empty() || request.ticket.id != id || !request.matches_ticket() {
            return Err(StoreError::Unauthorized);
        }
        self.check_request(&request, view.cursor())?;
        Ok(request)
    }

    /// Record a signed intent against an already verified Session snapshot.
    /// The host calls this only after the user confirms the displayed request.
    pub async fn decide(
        &self,
        inbox: &impl InboxStore,
        request: &ApprovalRequest,
        from: &Cursor,
        choice: ApprovalChoice,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.check_request(request, from)?;
        let ticket = &request.ticket;
        if from.epoch() != ticket.lease_epoch {
            return Err(StoreError::Expired);
        }
        let volume = from.volume();
        let payload = ticket
            .sign(&self.0, choice, now_ms)
            .map_err(|error| match error {
                octoii_e2ee::E2eeError::ApprovalExpired => StoreError::Expired,
                _ => StoreError::Unauthorized,
            })?;
        inbox
            .enqueue(
                volume,
                InboxEntry {
                    id: ticket.id.0,
                    sender: HostId(ticket.approver.0),
                    hlc_ms: now_ms,
                    base_cursor: Some(from.clone()),
                    expires_ms: Some(ticket.expires_ms),
                    payload: payload.into(),
                    blobs: Vec::new(),
                },
                Vec::new(),
            )
            .await
    }

    fn check_request(&self, request: &ApprovalRequest, from: &Cursor) -> Result<(), StoreError> {
        let ticket = &request.ticket;
        let volume = Volume::Session(ticket.session.0).id(HostId(ticket.writer.0));
        if !ticket
            .approver
            .matches_verifying_key(&self.0.verifying_key())
            || ticket.approver == ticket.writer
            || volume.0 != ticket.volume
            || from.volume() != volume
            || !request.matches_ticket()
        {
            return Err(StoreError::Unauthorized);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use octoii_core::{ApprovalTicket, ProcId, ProcInstance};
    use octoii_storage::{
        HlcTimestamp, MemVolumeStore, PreconditionKind, VolumeAdmin, VolumeReader, VolumeWriter,
        WriteOp,
    };

    use super::*;

    #[tokio::test]
    async fn a_denial_blocks_replay_and_an_expired_review_cannot_be_signed() {
        let clock = || HlcTimestamp {
            physical_ms: 10,
            logical: 0,
            node_id: 0,
        };
        let writer = HostId([1; 32]);
        let device_key = SigningKey::from_bytes(&[2; 32]);
        let approver = DeviceHostId::from_verifying_key(&device_key.verifying_key());
        let device = DeviceApprover::new(device_key);
        let session = SessionId([3; 16]);
        let spec = Volume::Session(session.0).spec(writer);
        let volume = spec.id;
        let store = MemVolumeStore::new(writer, clock);
        store.open_volume(spec).await.unwrap();
        let lease = store.acquire_lease(volume, 60).await.unwrap();
        let request = ApprovalRequest {
            ticket: ApprovalTicket {
                id: DispatchId([4; 16]),
                session,
                volume: volume.0,
                target: ProcInstance {
                    proc_id: ProcId([5; 16]),
                    instance_gen: 1,
                },
                approver,
                writer: DeviceHostId(writer.0),
                lease_epoch: lease.epoch,
                checkout_generation: 1,
                expires_ms: 20,
                input_digest: ApprovalRequest::digest("exact input"),
            },
            text: "exact input".into(),
        };
        store
            .commit(
                &lease,
                None,
                vec![WriteOp::Put {
                    key: StoreKey::ApprovalRequest(&request.ticket.id.0).encode(),
                    value: postcard::to_stdvec(&request).unwrap().into(),
                    blobs: Vec::new(),
                }],
            )
            .await
            .unwrap();
        let replica = store.for_host(HostId(approver.0), clock);
        let view = replica.open_view(volume).await.unwrap();
        let review = device.review(&view, request.ticket.id, 19).await.unwrap();
        assert!(matches!(
            device
                .decide_review(&replica, review, ApprovalChoice::Approve, 20)
                .await,
            Err(StoreError::Expired)
        ));
        assert!(
            replica
                .open_view(volume)
                .await
                .unwrap()
                .read_inbox_pending(1)
                .await
                .unwrap()
                .is_empty()
        );
        let review = device.review(&view, request.ticket.id, 19).await.unwrap();
        device
            .decide_review(&replica, review, ApprovalChoice::Deny, 19)
            .await
            .unwrap();
        let current = replica.open_view(volume).await.unwrap();
        assert!(matches!(
            device.review(&current, request.ticket.id, 19).await,
            Err(StoreError::PreconditionFailed {
                kind: PreconditionKind::AlreadyExists,
                ..
            })
        ));
        assert!(
            device
                .decide(
                    &replica,
                    &request,
                    current.cursor(),
                    ApprovalChoice::Approve,
                    19
                )
                .await
                .is_err()
        );
        let heads = replica
            .open_view(volume)
            .await
            .unwrap()
            .read_inbox_pending(1)
            .await
            .unwrap();
        let [batch] = heads.as_slice() else {
            panic!("expected one detached head")
        };
        let [entry] = batch.entries.as_slice() else {
            panic!("expected one immutable decision")
        };
        assert_eq!(
            request.ticket.verify(&entry.payload, 19).unwrap(),
            ApprovalChoice::Deny
        );
    }
}
