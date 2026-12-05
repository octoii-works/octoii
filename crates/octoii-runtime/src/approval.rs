use ed25519_dalek::SigningKey;
use octoii_client::projection::{ApprovalSnapshot, read_approval_activity};
use octoii_core::{ApprovalRequest, DispatchId, HostId as DeviceHostId, SessionId};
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
        if view.get(&receipt.encode()).await?.is_some() {
            return Err(StoreError::Unauthorized);
        }
        Ok(ApprovalReview { request, cursor })
    }

    /// Queue the reviewed request only after the trusted host confirms it with the user.
    pub async fn approve_review(
        &self,
        inbox: &impl InboxStore,
        review: ApprovalReview,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.approve(inbox, &review.request, &review.cursor, now_ms)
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
    pub async fn approve(
        &self,
        inbox: &impl InboxStore,
        request: &ApprovalRequest,
        from: &Cursor,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        self.check_request(request, from)?;
        let ticket = &request.ticket;
        if from.epoch() != ticket.lease_epoch {
            return Err(StoreError::Expired);
        }
        let volume = from.volume();
        let payload = ticket.sign(&self.0, now_ms).map_err(|error| match error {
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
            || volume.0 != ticket.volume
            || from.volume() != volume
            || !request.matches_ticket()
        {
            return Err(StoreError::Unauthorized);
        }
        Ok(())
    }
}
