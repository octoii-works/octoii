//! Shared schemas for records written by the resident and read by clients.

use octoii_core::{ProcEntry, ProcRecord, PtySnapshot, SessionId, SessionRecord};
use octoii_protocol::approval::ApprovalReceipt;
use octoii_storage::codec::{RecordSchema, tags};

pub const SESSION: RecordSchema<SessionRecord> = RecordSchema::new(tags::SESSION);
pub const CATALOG_SESSION_INDEX: RecordSchema<Vec<SessionId>> =
    RecordSchema::new(tags::CATALOG_SESSION_INDEX);
pub const PROC: RecordSchema<ProcRecord> = RecordSchema::new(tags::PROC);
pub const PROC_ENTRY: RecordSchema<ProcEntry> = RecordSchema::versioned(tags::PROC_ENTRY, 2);
pub const PTY_SNAPSHOT: RecordSchema<PtySnapshot> = RecordSchema::new(tags::PTY_SNAPSHOT);
pub const APPROVAL_RECEIPT: RecordSchema<ApprovalReceipt> =
    RecordSchema::new(tags::APPROVAL_RECEIPT);

#[cfg(test)]
mod tests {
    use octoii_core::{ArtifactLink, ArtifactPointer, EntryBody, EntryId, EntryKey, HostId, RunId};
    use octoii_storage::StoreError;

    use super::*;

    #[test]
    fn entry_records_require_the_current_artifact_schema() {
        let entry = ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId("artifact".into()),
            },
            dispatch_id: None,
            revision: 1,
            body: EntryBody::Artifact(ArtifactLink {
                session_id: SessionId([1; 16]),
                title: "Result".into(),
                content: ArtifactPointer {
                    origin: HostId([2; 32]),
                    digest: [3; 32],
                    size: 8,
                },
            }),
        };
        let bytes = PROC_ENTRY.encode(&entry).unwrap();
        assert_eq!(PROC_ENTRY.decode(&bytes).unwrap(), entry);

        let old = RecordSchema::new(tags::PROC_ENTRY).encode(&entry).unwrap();
        assert_eq!(
            PROC_ENTRY.decode(&old),
            Err(StoreError::UnsupportedSchemaVersion {
                tag: tags::PROC_ENTRY,
                found: 1,
                max_supported: 2,
            })
        );
    }
}
