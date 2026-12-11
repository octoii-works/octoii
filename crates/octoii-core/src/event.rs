//! RFC-0002 §2.2: Ordered monotonic-`seq` kernel event stream vocabulary (`events.watch`).

use serde::{Deserialize, Serialize};

use crate::{
    ActorId, AskId, AskRequest, AskStatus, ExitReason, PressureLevel, ProcActivity, ProcInstance,
    SessionId, SessionStatus,
};

/// Connection-scoped subscription handle for `events.watch`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct EventSubId(pub u64);

/// Single ordered event published on the microkernel event bus.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KernelEvent {
    /// Strictly monotonic 1-based sequence number assigned by the daemon.
    pub seq: u64,
    pub timestamp_ms: u64,
    pub actor: ActorId,
    /// Optional owning session used for scope filtering and grant enforcement.
    pub session_id: Option<SessionId>,
    pub kind: KernelEventKind,
}

/// Typed microkernel state transitions (RFC-0002 §2.2).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KernelEventKind {
    SessionUpdated {
        session_id: SessionId,
        rev: u64,
        status: SessionStatus,
    },
    ProcStarted {
        instance: ProcInstance,
        session_id: SessionId,
        program: String,
    },
    ProcActivity {
        instance: ProcInstance,
        session_id: SessionId,
        activity: ProcActivity,
    },
    ProcResumeUpdated {
        instance: ProcInstance,
        session_id: SessionId,
        tool: String,
        resume_id: String,
    },
    ProcExited {
        instance: ProcInstance,
        session_id: SessionId,
        code: Option<i32>,
        reason: ExitReason,
    },
    QueueEnqueued {
        session_id: SessionId,
        target: Option<ProcInstance>,
        item_id: [u8; 16],
    },
    QueueDelivered {
        session_id: SessionId,
        target: ProcInstance,
        item_id: [u8; 16],
    },
    AskOpened {
        ask: AskRequest,
    },
    AskReplied {
        id: AskId,
        session_id: SessionId,
        status: AskStatus,
        approver: ActorId,
    },
    ArtifactStored {
        session_id: SessionId,
        hash_hex: String,
        size_bytes: u64,
        mime: String,
    },
    NodePressure {
        disk: PressureLevel,
        memory: PressureLevel,
        cpu_io: PressureLevel,
    },
    /// Verified & deduplicated Tier-0 `OSC 7901` outbound message (RFC-0001 §3).
    Osc7901Message {
        instance: ProcInstance,
        session_id: SessionId,
        message_id: String,
        op: String,
        to: Option<String>,
        body: Option<String>,
        body_ref: Option<String>,
    },
}
