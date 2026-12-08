use {
    octoii_core::{CallerPrincipal, DispatchId, GateError, SessionId},
    octoii_protocol::approval::ApprovalChoice,
    octoii_protocol::syscall::SyscallReply,
};

use super::{ExecContext, Result};

impl ExecContext {
    pub(crate) async fn review_approval(
        &self,
        principal: &CallerPrincipal,
        locator: &str,
    ) -> Result<SyscallReply> {
        let (session, id) = ticket_locator(principal, locator)?;
        let request = self
            .store
            .review_device_approval(session, id, self.clock.clone())
            .await?;
        Ok(SyscallReply::ApprovalReview(request))
    }

    pub(crate) async fn decide_approval(
        &self,
        principal: &CallerPrincipal,
        locator: &str,
        approved: bool,
        review_digest: [u8; 32],
    ) -> Result<SyscallReply> {
        let (session, id) = ticket_locator(principal, locator)?;
        self.ensure_writer()?;
        let choice = if approved {
            ApprovalChoice::Approve
        } else {
            ApprovalChoice::Deny
        };
        self.store
            .submit_device_approval(session, id, review_digest, choice, self.clock.clone())
            .await?;
        Ok(SyscallReply::Ack)
    }
}

pub(crate) fn ticket_locator(
    principal: &CallerPrincipal,
    locator: &str,
) -> Result<(SessionId, DispatchId)> {
    if !principal.is_human() {
        return Err(GateError::Unauthorized.into());
    }
    let invalid = || {
        GateError::InvalidRequest(
            "approval ticket must be a Session ID and dispatch ID separated by '/'".into(),
        )
    };
    let (session, dispatch) = locator.split_once('/').ok_or_else(invalid)?;
    let session = session.parse().map_err(|_| invalid())?;
    let mut id = [0; 16];
    hex::decode_to_slice(dispatch, &mut id).map_err(|_| invalid())?;
    Ok((session, DispatchId(id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_human_callers_can_resolve_exact_ticket_locators() {
        let human = CallerPrincipal::human_root();
        let valid = format!("{}/{}", hex::encode([1; 16]), hex::encode([2; 16]));
        assert_eq!(
            ticket_locator(&human, &valid).unwrap(),
            (SessionId([1; 16]), DispatchId([2; 16]))
        );
        assert!(matches!(
            ticket_locator(&CallerPrincipal::host_schedule(), &valid),
            Err(crate::error::DaemonError::Gate(GateError::Unauthorized))
        ));
        for invalid in [hex::encode([2; 16]), format!("{valid}/0")] {
            assert!(ticket_locator(&human, &invalid).is_err());
        }
    }
}
