//! Schemas for durable records whose data types are defined outside this crate.

pub(super) use octoii_client::records::{
    APPROVAL_RECEIPT, APPROVAL_REQUEST, CATALOG_SESSION_INDEX, PROC, PROC_ENTRY, PTY_SNAPSHOT,
    SESSION,
};
use octoii_storage::{
    InboxEntry,
    codec::{RecordSchema, tags},
};
use {
    octoii_core::{BrowserEvidence, DispatchId, Preferences},
    octoii_protocol::approval::ApprovalTicket,
};

pub(super) const BROWSER_EVIDENCE: RecordSchema<BrowserEvidence> =
    RecordSchema::new(tags::BROWSER_EVIDENCE);
pub(crate) const QUARANTINED_INBOX: RecordSchema<InboxEntry> = RecordSchema::new(0x1013);
pub(super) const APPROVAL_TICKET: RecordSchema<ApprovalTicket> = RecordSchema::new(0x0105);
pub(super) const PENDING_DISPATCH: RecordSchema<DispatchId> = RecordSchema::new(0x1010);
pub(super) const PTY_SNAPSHOT_SEQUENCE: RecordSchema<u64> = RecordSchema::new(0x1011);
pub(super) const PREFERENCES: RecordSchema<Preferences> = RecordSchema::new(0x1012);
