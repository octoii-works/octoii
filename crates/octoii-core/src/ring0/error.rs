//! RFC-0002 §3: Canonical 9-code microkernel error taxonomy.

use serde::{Deserialize, Serialize};

use crate::GateError;

/// The 9 canonical Ring 0 error codes defined in RFC-0002 §3.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum KernelErrorCode {
    /// Permission denied, capability missing, scope escalation, or revoked grant.
    Eperm,
    /// Target Node, Session, Proc, Artifact, or Grant does not exist.
    Enoent,
    /// Resource or idempotency key already exists with conflicting state.
    Eexist,
    /// Resource is busy, leased, stopping, or already in a conflicting active state.
    Ebusy,
    /// Wait cycle detected in `proc.send --wait` (O(depth) cycle prevention).
    Edeadlk,
    /// Quota, budget, or disk/scrollback space limit exceeded.
    Enospc,
    /// Operation timed out waiting for readiness or settlement.
    Etimedout,
    /// Optimistic CAS revision conflict (`expected_rev` mismatch or branch drift).
    ErevConflict,
    /// Internal kernel, storage, or driver failure.
    Einternal,
}

impl KernelErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eperm => "EPERM",
            Self::Enoent => "ENOENT",
            Self::Eexist => "EEXIST",
            Self::Ebusy => "EBUSY",
            Self::Edeadlk => "EDEADLK",
            Self::Enospc => "ENOSPC",
            Self::Etimedout => "ETIMEDOUT",
            Self::ErevConflict => "EREV_CONFLICT",
            Self::Einternal => "EINTERNAL",
        }
    }
}

impl std::fmt::Display for KernelErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured Ring 0 kernel error carrying a canonical [`KernelErrorCode`] and message.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct KernelError {
    pub code: KernelErrorCode,
    pub message: String,
}

impl KernelError {
    pub fn new(code: KernelErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn eperm(message: impl Into<String>) -> Self {
        Self::new(KernelErrorCode::Eperm, message)
    }

    pub fn enoent(message: impl Into<String>) -> Self {
        Self::new(KernelErrorCode::Enoent, message)
    }

    pub fn eexist(message: impl Into<String>) -> Self {
        Self::new(KernelErrorCode::Eexist, message)
    }

    pub fn ebusy(message: impl Into<String>) -> Self {
        Self::new(KernelErrorCode::Ebusy, message)
    }

    pub fn edeadlk(message: impl Into<String>) -> Self {
        Self::new(KernelErrorCode::Edeadlk, message)
    }

    pub fn enospc(message: impl Into<String>) -> Self {
        Self::new(KernelErrorCode::Enospc, message)
    }

    pub fn etimedout(message: impl Into<String>) -> Self {
        Self::new(KernelErrorCode::Etimedout, message)
    }

    pub fn erev_conflict(message: impl Into<String>) -> Self {
        Self::new(KernelErrorCode::ErevConflict, message)
    }

    pub fn einternal(message: impl Into<String>) -> Self {
        Self::new(KernelErrorCode::Einternal, message)
    }
}

impl From<&GateError> for KernelErrorCode {
    fn from(error: &GateError) -> Self {
        match error {
            GateError::Unauthorized
            | GateError::Expired
            | GateError::DelegationDepth
            | GateError::AccessEscalation
            | GateError::AccountUnauthorized
            | GateError::PolicyApprovalRequired { .. } => Self::Eperm,

            GateError::UnknownHost
            | GateError::UnknownProc
            | GateError::UnknownSession
            | GateError::UnknownWorkspace
            | GateError::InvalidProcRef => Self::Enoent,

            GateError::AlreadyExists => Self::Eexist,

            GateError::ProcBlocked { .. }
            | GateError::Stopping
            | GateError::AmbiguousProc
            | GateError::InvalidTransition => Self::Ebusy,

            GateError::ChildQuotaExceeded { .. }
            | GateError::TurnBudgetExceeded { .. }
            | GateError::CostBudgetExceeded { .. } => Self::Enospc,

            GateError::WaitTimedOut => Self::Etimedout,

            GateError::StaleInstance | GateError::StaleWorkspace => Self::ErevConflict,

            GateError::NativeSubagentsUnverified
            | GateError::IsolationUnavailable
            | GateError::InvalidRequest(_)
            | GateError::Unsupported(_)
            | GateError::Driver(_)
            | GateError::Persistence(_)
            | GateError::InvalidSnapshot(_)
            | GateError::CostAccountingUnavailable => Self::Einternal,
        }
    }
}

impl From<GateError> for KernelError {
    fn from(error: GateError) -> Self {
        let code = KernelErrorCode::from(&error);
        Self::new(code, error.to_string())
    }
}
