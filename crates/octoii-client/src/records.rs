//! DTO bindings for the record families read by the client.

#[cfg(all(unix, feature = "native-read"))]
use octoii_core::SessionId;
use octoii_core::{ProcEntry, ProcRecord, SessionRecord};
use octoii_protocol::approval::ApprovalReceipt;
use octoii_storage::codec::{RecordSchema, families};

pub(crate) const SESSION: RecordSchema<SessionRecord> = RecordSchema::for_family(families::SESSION);
#[cfg(all(unix, feature = "native-read"))]
pub(crate) const CATALOG_SESSION_INDEX: RecordSchema<Vec<SessionId>> =
    RecordSchema::for_family(families::CATALOG_SESSION_INDEX);
pub(crate) const PROC: RecordSchema<ProcRecord> = RecordSchema::for_family(families::PROC);
pub(crate) const PROC_ENTRY: RecordSchema<ProcEntry> =
    RecordSchema::for_family(families::PROC_ENTRY);
pub(crate) const APPROVAL_RECEIPT: RecordSchema<ApprovalReceipt> =
    RecordSchema::for_family(families::APPROVAL_RECEIPT);

#[cfg(test)]
mod tests {
    use octoii_core::{
        ArtifactLink, ArtifactPointer, EntryBody, EntryId, EntryKey, HostId, RunId, SessionId,
    };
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
        assert_eq!(&bytes[..6], b"O2\x00\x03\x00\x02");
        assert_eq!(PROC_ENTRY.decode(&bytes).unwrap(), entry);

        let mut old = bytes.clone();
        old[4..6].copy_from_slice(&1_u16.to_be_bytes());
        assert_eq!(
            PROC_ENTRY.decode(&old),
            Err(StoreError::UnsupportedSchemaVersion {
                tag: families::PROC_ENTRY.tag(),
                found: 1,
                max_supported: 2,
            })
        );
    }
}
