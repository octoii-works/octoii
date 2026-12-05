use ed25519_dalek::SigningKey;
use octoii_core::proc_kernel::{DispatchId, MobileApprovalRequest, SessionId};
use octoii_storage::{
    Cursor, HostId, InboxEntry, InboxStore, ReadView, SessionKey, StoreError, Volume,
};

/// A paired device's signing identity, supplied by the mobile host's secure UI.
pub struct MobileApprover(SigningKey);

impl MobileApprover {
    pub fn new(identity: SigningKey) -> Self {
        Self(identity)
    }

    /// Refresh the Session and publish the detached approvals after reconnecting.
    /// A publication fence returns the trusted cutoff for a later retry.
    pub async fn reconnect(
        &self,
        store: &octoii_storage::native::NativeVolumeStore,
        session: SessionId,
        cutoff_ms: u64,
    ) -> Result<(), StoreError> {
        let volume = Volume::Session(session.0).id(HostId(self.0.verifying_key().to_bytes()));
        store.refresh_hub(volume).await?;
        store.rebase_inbox(volume, cutoff_ms).await
    }

    /// Load the canonical text from a verified view before asking for user confirmation.
    pub async fn request(
        &self,
        view: &impl ReadView,
        id: DispatchId,
    ) -> Result<MobileApprovalRequest, StoreError> {
        let wire = view
            .get(&SessionKey::ApprovalRequest(&id.0).encode())
            .await?
            .ok_or(StoreError::Unauthorized)?;
        let (request, trailing): (MobileApprovalRequest, _) =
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
        request: &MobileApprovalRequest,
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

    fn check_request(
        &self,
        request: &MobileApprovalRequest,
        from: &Cursor,
    ) -> Result<(), StoreError> {
        let ticket = &request.ticket;
        let volume = Volume::Session(ticket.session.0).id(HostId(ticket.writer.0));
        if self.0.verifying_key().to_bytes() != ticket.approver.0
            || volume.0 != ticket.volume
            || from.volume() != volume
            || !request.matches_ticket()
        {
            return Err(StoreError::Unauthorized);
        }
        Ok(())
    }
}
