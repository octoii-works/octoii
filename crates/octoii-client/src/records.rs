//! Shared schemas for records written by the resident and read by clients.

use octoii_core::{ProcEntry, ProcRecord, PtySnapshot, SessionId, SessionRecord};
use octoii_protocol::approval::{ApprovalReceipt, ApprovalRequest};
use octoii_storage::codec::{RecordSchema, tags};

pub const SESSION: RecordSchema<SessionRecord> = RecordSchema::new(tags::SESSION);
pub const CATALOG_SESSION_INDEX: RecordSchema<Vec<SessionId>> =
    RecordSchema::new(tags::CATALOG_SESSION_INDEX);
pub const PROC: RecordSchema<ProcRecord> = RecordSchema::new(tags::PROC);
pub const PROC_ENTRY: RecordSchema<ProcEntry> = RecordSchema::new(tags::PROC_ENTRY);
pub const PTY_SNAPSHOT: RecordSchema<PtySnapshot> = RecordSchema::new(tags::PTY_SNAPSHOT);
pub const APPROVAL_REQUEST: RecordSchema<ApprovalRequest> =
    RecordSchema::new(tags::APPROVAL_REQUEST);
pub const APPROVAL_RECEIPT: RecordSchema<ApprovalReceipt> =
    RecordSchema::new(tags::APPROVAL_RECEIPT);
