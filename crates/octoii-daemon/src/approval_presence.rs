//! Verifies protected decisions on the host that admits resident IPC requests.

use std::time::Duration;

use octoii_client::ipc::{ApprovalPresenceError, OperationError};
use octoii_core::agent::{ApprovalDecision, ApprovalError, ApprovalIntent, ApprovalKind};
use octoii_runtime::hosting::{Node, ResidentApproval};
use tokio::{
    sync::{Semaphore, watch},
    time::{Instant, timeout_at},
};

#[cfg(target_os = "macos")]
mod macos;

const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(any(test, feature = "test-support"))]
type TestVerifier =
    dyn Fn(
        String,
    ) -> futures_util::future::LocalBoxFuture<'static, Result<(), ApprovalPresenceError>>;

pub(crate) struct ApprovalPresence {
    active: Semaphore,
    #[cfg(any(test, feature = "test-support"))]
    verifier: Option<Box<TestVerifier>>,
}

impl Default for ApprovalPresence {
    fn default() -> Self {
        Self {
            active: Semaphore::new(1),
            #[cfg(any(test, feature = "test-support"))]
            verifier: None,
        }
    }
}

impl ApprovalPresence {
    pub(crate) async fn authorize(
        &self,
        node: &Node,
        thread: &str,
        intent: &ApprovalIntent,
        connection: watch::Receiver<()>,
    ) -> Result<Option<ResidentApproval>, OperationError> {
        let decision = match intent.decision() {
            ApprovalDecision::Approve => "Allow once",
            ApprovalDecision::ForThread => "Allow in this thread",
            ApprovalDecision::Always => "Always allow",
            ApprovalDecision::Deny => return Ok(None),
        };
        let (scope, request) = node.current_approval(thread, intent).await?;
        let ApprovalKind::ToolCalls(calls) = request.kind else {
            return Ok(None);
        };
        let _permit = self
            .active
            .try_acquire()
            .map_err(|_| ApprovalPresenceError::Busy)?;
        let count = calls.len();
        let noun = if count == 1 { "call" } else { "calls" };
        let reason = format!(
            "{decision} for Octoii tool request {} ({count} {noun})",
            request.id
        );
        let deadline = Instant::now() + CONFIRMATION_TIMEOUT;
        // The fresh OS evaluation belongs to this immutable intent and connection. No
        // success token is accepted from the caller or returned for use on another RPC.
        timeout_at(deadline, async {
            self.verify(reason).await?;
            let (current_scope, _) = node.current_approval(thread, intent).await?;
            if current_scope != scope {
                return Err(crate::Error::from(ApprovalError::RequestChanged).into());
            }
            Ok::<_, OperationError>(())
        })
        .await
        .map_err(|_| ApprovalPresenceError::Expired)??;
        if Instant::now() >= deadline {
            return Err(ApprovalPresenceError::Expired.into());
        }
        Ok(Some(ResidentApproval::new(
            intent.clone(),
            scope,
            deadline,
            connection,
        )))
    }

    async fn verify(&self, reason: String) -> Result<(), ApprovalPresenceError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(verifier) = &self.verifier {
            return verifier(reason).await;
        }
        #[cfg(target_os = "macos")]
        {
            macos::verify(&reason).await
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = reason;
            Err(ApprovalPresenceError::Unavailable)
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_verifier<F>(verify: impl Fn(String) -> F + 'static) -> Self
    where
        F: Future<Output = Result<(), ApprovalPresenceError>> + 'static,
    {
        Self {
            active: Semaphore::new(1),
            verifier: Some(Box::new(move |reason| Box::pin(verify(reason)))),
        }
    }
}
