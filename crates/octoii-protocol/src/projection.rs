//! Portable Session views and approval status.

use std::fmt;

use octoii_core::{DispatchId, HostId, ProcEntry, ProcInstance, SessionRecord};

use crate::{approval::ApprovalStatus, storage::ColdSegment};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingState {
    PendingHost,
    Expired,
    Accepted,
    Rejected,
    Executed,
    Failed,
    Unknown,
}

impl From<ApprovalStatus> for PendingState {
    fn from(status: ApprovalStatus) -> Self {
        match status {
            ApprovalStatus::Accepted => Self::Accepted,
            ApprovalStatus::Expired => Self::Expired,
            ApprovalStatus::Rejected => Self::Rejected,
            ApprovalStatus::Executed => Self::Executed,
            ApprovalStatus::Failed => Self::Failed,
            ApprovalStatus::Unknown => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ApprovalKey {
    pub sender: HostId,
    pub id: DispatchId,
}

impl fmt::Display for ApprovalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.sender, self.id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApprovalActivity {
    pub key: ApprovalKey,
    pub state: PendingState,
    /// True when the state comes from a committed resident receipt.
    pub settled_by_host: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalSnapshot {
    pub session: SessionRecord,
    pub activity: Vec<ApprovalActivity>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ProcEntries {
    pub instance: ProcInstance,
    pub entries: Vec<(u64, ProcEntry)>,
    pub provisional: Vec<ProcEntry>,
    pub cold_gap: Option<ColdSegment>,
    /// The tail stopped at the read limit before reaching the oldest record.
    pub has_older_items: bool,
}
