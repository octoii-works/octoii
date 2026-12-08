//! Type bindings for the storage registry's record families.

use octoii_core::{
    DispatchId, Preferences, ProcEntry, ProcRecord, PtySnapshot, SessionId, SessionRecord,
};
use octoii_protocol::approval::{ApprovalReceipt, ApprovalTicket};
use octoii_storage::{
    InboxEntry,
    codec::{RecordSchema, families},
};

pub(crate) const SESSION: RecordSchema<SessionRecord> = RecordSchema::for_family(families::SESSION);
pub(super) const CATALOG_SESSION_INDEX: RecordSchema<Vec<SessionId>> =
    RecordSchema::for_family(families::CATALOG_SESSION_INDEX);
pub(crate) const PROC: RecordSchema<ProcRecord> = RecordSchema::for_family(families::PROC);
pub(super) const PROC_ENTRY: RecordSchema<ProcEntry> =
    RecordSchema::for_family(families::PROC_ENTRY);
pub(super) const PTY_SNAPSHOT: RecordSchema<PtySnapshot> =
    RecordSchema::for_family(families::PTY_SNAPSHOT);
pub(crate) const APPROVAL_RECEIPT: RecordSchema<ApprovalReceipt> =
    RecordSchema::for_family(families::APPROVAL_RECEIPT);
pub(crate) const QUARANTINED_INBOX: RecordSchema<InboxEntry> =
    RecordSchema::for_family(families::QUARANTINED_INBOX);
pub(super) const APPROVAL_TICKET: RecordSchema<ApprovalTicket> =
    RecordSchema::for_family(families::APPROVAL_TICKET);
pub(super) const PENDING_DISPATCH: RecordSchema<DispatchId> =
    RecordSchema::for_family(families::PENDING_DISPATCH);
pub(super) const PTY_SNAPSHOT_SEQUENCE: RecordSchema<u64> =
    RecordSchema::for_family(families::PTY_SNAPSHOT_SEQUENCE);
pub(super) const PREFERENCES: RecordSchema<Preferences> =
    RecordSchema::for_family(families::PREFERENCES);
