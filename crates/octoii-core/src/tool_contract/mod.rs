//! Domain contracts for standalone tool extensions.
mod approval;
mod interceptor;
mod script;
mod state;
mod tool_receipt;
mod watch;

pub use approval::{
    ApprovalError, ApprovalIntent, SignedApprovalResolution, ToolApproval, ToolApprovalRequirement,
    VerifiedApprovalResolution,
};
pub use interceptor::{ActDecision, TurnInterceptor, admission};
pub use script::{script_call_id, script_key};
pub use state::*;
pub(crate) use tool_receipt::KEY_FIELD as TOOL_IDEMPOTENCY_KEY;
pub use tool_receipt::ToolIdempotency;
pub use watch::*;

#[derive(Debug, thiserror::Error)]
pub enum ToolContractError {
    #[error(transparent)]
    Codec(#[from] serde_json::Error),
    #[error("invalid tool data: {0}")]
    Invalid(&'static str),
    #[error("invalid settlement reply: {0}")]
    SettlementReply(#[source] serde_json::Error),
}
