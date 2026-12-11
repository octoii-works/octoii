//! Octoii Ring 0 pure microkernel domain primitives (RFC-0002).

#![forbid(unsafe_code)]

pub mod access;
pub mod ids;
pub mod ring0;
pub mod secrets;
pub mod terminal;

pub use access::AccessMode;
pub use ids::{HostId, ProcId, ProcInstance, SessionId};
pub use ring0::{
    ActorId, BlockedKind, Caps, ExitReason, FsScope, GrantBudget, GrantClaims, GrantId, GrantScope,
    HostPressureLevel, KernelError, KernelErrorCode, MountMode, NetScope, ParentExitPolicy,
    PressureAction, PressureResource, ProcActivity, ProcIo, ProcResourceUsage, RevocationTable,
    Ring0Session, SessionStatus, SignedGrant, SizeClaimMode, SizeOwnerQueue, SizeOwnerSnapshot,
    VerifiedMount, WaitGraph, decide_pressure_action, verify_grant_chain,
};
pub use terminal::{PtySize, TerminalAttachmentId, TerminalKey, TerminalRole};
