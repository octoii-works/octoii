//! Octoii pure microkernel domain primitives (RFC-0002).

#![forbid(unsafe_code)]

pub mod access;
pub mod artifact;
pub mod ask;
pub mod error;
pub mod event;
pub mod fs_scope;
pub mod grant;
pub mod ids;
pub mod invite;
pub mod proc;
pub mod queue;
pub mod secrets;
pub mod session;
pub mod terminal;

pub use access::AccessMode;
pub use artifact::{
    ArtifactBlob, ArtifactMeta, MAX_ARTIFACT_BYTES, MAX_SESSION_ARTIFACT_BYTES,
    validate_artifact_hash,
};
pub use ask::{AskKind, AskRecord, AskRequest, AskResolution, AskStatus};
pub use error::{KernelError, KernelErrorCode};
pub use event::{EventSubId, KernelEvent, KernelEventKind};
pub use fs_scope::{FsScope, MountMode, VerifiedMount, normalize_absolute};
pub use grant::{
    ActorId, Caps, GrantBudget, GrantClaims, GrantId, GrantScope, NetScope, RevocationTable,
    SignedGrant, verify_grant_chain,
};
pub use ids::{AskId, NodeId, ProcId, ProcInstance, QueueItemId, SessionId};
pub use invite::{
    INVITE_SCHEMA_VERSION, InviteSummary, JOIN_URI_PREFIX, JoinInvite, MAX_INVITE_URI_BYTES,
    PAIR_URI_PREFIX, PairInvite, format_node_fingerprint,
};
pub use proc::{
    BlockedKind, ExitReason, GrepMatch, GrepQuery, GrepSpan, ParentExitPolicy, PressureAction,
    PressureLevel, PressureResource, ProcActivity, ProcIo, ProcReadSnapshot, ProcResourceUsage,
    SizeClaimMode, SizeOwnerQueue, SizeOwnerSnapshot, StopSignal, WaitGraph,
    decide_pressure_action,
};
pub use queue::{
    DeliveryMode, MAX_QUEUE_TEXT_BYTES, MAX_SESSION_QUEUE_ITEMS, QueueItem, QueueItemStatus,
    format_attributed_text, format_pty_injection, sanitize_untrusted_text,
};
pub use session::{Session, SessionStatus};
pub use terminal::{PtySize, TerminalAttachmentId, TerminalKey, TerminalRole};
