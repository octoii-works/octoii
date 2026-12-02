//! Verifies protected decisions on the host that admits resident IPC requests.

use std::time::Duration;

use octoii_client::ipc::{ApprovalPresenceError, OperationError};
use octoii_core::agent::{
    ApprovalDecision, ApprovalError, ApprovalIntent, ApprovalKind, SecretRequestMode,
};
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
        let (scope, request) = node.current_approval(thread, intent).await?;
        if !intent.approves() || !request.kind.requires_presence() {
            return Ok(None);
        }
        let _permit = self
            .active
            .try_acquire()
            .map_err(|_| ApprovalPresenceError::Busy)?;
        let choices: Vec<_> = [
            ("Allow once", ApprovalDecision::Approve),
            ("Allow in this thread", ApprovalDecision::ForThread),
            ("Always allow", ApprovalDecision::Always),
        ]
        .into_iter()
        .filter_map(|(label, decision)| {
            let count = intent.decision_count(decision);
            let noun = if count == 1 { "call" } else { "calls" };
            (count != 0).then(|| format!("{label} {count} {noun}"))
        })
        .collect();
        let reason = match &request.kind {
            ApprovalKind::SecretRequest {
                label,
                purpose,
                consumer,
                mode,
                ..
            } => {
                let action = match mode {
                    SecretRequestMode::AuthorizeExisting => "Authorize",
                    SecretRequestMode::CollectNew => "Save and authorize",
                };
                format!("{action} secret '{label}' for {consumer}: {purpose}")
            }
            _ => format!(
                "{} for Octoii tool request {}",
                choices.join(", "),
                request.id
            ),
        };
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
