//! Typed version envelopes for persisted Octoii records.

use std::marker::PhantomData;

use serde::{Serialize, de::DeserializeOwned};

use crate::StoreError;

pub const ENVELOPE_MAGIC: [u8; 2] = *b"O1";
const HEADER_LEN: usize = 6;

/// A stable on-disk family and its current payload version.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordFamily {
    tag: u16,
    version: u16,
}

impl RecordFamily {
    const fn new(tag: u16, version: u16) -> Self {
        assert!(version != 0, "record schema versions begin at one");
        Self { tag, version }
    }

    pub const fn tag(self) -> u16 {
        self.tag
    }

    pub const fn version(self) -> u16 {
        self.version
    }
}

/// Assign each durable family one tag and one version, independent of the
/// business DTOs bound to it by the writer and readers.
pub mod families {
    use super::RecordFamily;

    pub const SESSION: RecordFamily = RecordFamily::new(0x0001, 1);
    pub const PROC: RecordFamily = RecordFamily::new(0x0002, 1);
    pub const PROC_ENTRY: RecordFamily = RecordFamily::new(0x0003, 1);
    pub const APPROVAL_REQUEST: RecordFamily = RecordFamily::new(0x0004, 1);
    pub const DRIVER_STATE: RecordFamily = RecordFamily::new(0x0005, 1);
    pub const OUTBOX: RecordFamily = RecordFamily::new(0x0006, 1);
    pub const PTY_SNAPSHOT: RecordFamily = RecordFamily::new(0x0007, 1);
    pub const SCHEDULE: RecordFamily = RecordFamily::new(0x0008, 1);
    pub const ROSTER_REVOCATION: RecordFamily = RecordFamily::new(0x0009, 1);
    pub const CATALOG_SESSION_INDEX: RecordFamily = RecordFamily::new(0x000a, 1);
    pub const APPROVAL_RECEIPT: RecordFamily = RecordFamily::new(0x000b, 1);
    pub const APPROVAL_TICKET: RecordFamily = RecordFamily::new(0x000c, 1);
    pub const ALARM: RecordFamily = RecordFamily::new(0x000d, 1);
    pub const EXEC_GRANT: RecordFamily = RecordFamily::new(0x000e, 1);
    pub const READ_GRANT: RecordFamily = RecordFamily::new(0x000f, 1);
    pub const QUEUED_INPUT: RecordFamily = RecordFamily::new(0x0010, 1);
    pub const SCHEDULED_INPUT: RecordFamily = RecordFamily::new(0x0011, 1);
    pub const LOCAL_BINDING: RecordFamily = RecordFamily::new(0x0012, 1);
    pub const DISPATCH_RECORD: RecordFamily = RecordFamily::new(0x0013, 1);
    pub const HOST_ARTIFACT: RecordFamily = RecordFamily::new(0x0014, 1);
    pub const STORED_ADMISSION: RecordFamily = RecordFamily::new(0x0015, 1);
    pub const ARTIFACT_MANIFEST: RecordFamily = RecordFamily::new(0x0016, 1);
    pub const LAUNCH_RESERVATION: RecordFamily = RecordFamily::new(0x0017, 1);
    pub const OPERATOR_APPROVAL: RecordFamily = RecordFamily::new(0x0018, 1);
    pub const PTY_SNAPSHOT_BACKGROUND: RecordFamily = RecordFamily::new(0x0019, 1);
    pub const EXEC_AUTHORITY: RecordFamily = RecordFamily::new(0x001a, 1);
    pub const PENDING_DISPATCH: RecordFamily = RecordFamily::new(0x001b, 1);
    pub const PTY_SNAPSHOT_SEQUENCE: RecordFamily = RecordFamily::new(0x001c, 1);
    pub const PREFERENCES: RecordFamily = RecordFamily::new(0x001d, 1);
    pub const QUARANTINED_INBOX: RecordFamily = RecordFamily::new(0x001e, 1);
    pub const PENDING_EXIT: RecordFamily = RecordFamily::new(0x001f, 1);
    pub const DISPATCH_RECEIPT: RecordFamily = RecordFamily::new(0x0020, 1);
    pub const WORKSPACE_CONFIG_APPROVAL: RecordFamily = RecordFamily::new(0x0021, 1);
    pub const CODE_MODE_JOURNAL: RecordFamily = RecordFamily::new(0x0022, 1);
    pub const MAILBOX_ENVELOPE: RecordFamily = RecordFamily::new(0x0023, 1);
    pub const WORKTREE_LEASE: RecordFamily = RecordFamily::new(0x0024, 1);
}

/// Implement for a record in the crate that defines its persisted type.
pub trait VersionedRecord: Serialize + DeserializeOwned {
    const FAMILY: RecordFamily;
}

/// A schema binding for a record whose type is owned by another crate.
pub struct RecordSchema<T> {
    family: RecordFamily,
    record: PhantomData<fn() -> T>,
}

impl<T: Serialize + DeserializeOwned> RecordSchema<T> {
    pub const fn for_family(family: RecordFamily) -> Self {
        Self {
            family,
            record: PhantomData,
        }
    }

    pub fn encode(&self, value: &T) -> Result<Vec<u8>, StoreError> {
        let mut bytes = Vec::from(ENVELOPE_MAGIC);
        bytes.extend_from_slice(&self.family.tag.to_be_bytes());
        bytes.extend_from_slice(&self.family.version.to_be_bytes());
        postcard::to_extend(value, bytes).map_err(|error| StoreError::Persistence {
            operation: "encode record".into(),
            detail: error.to_string(),
        })
    }

    pub fn decode(&self, bytes: &[u8]) -> Result<T, StoreError> {
        let envelope = RecordEnvelope::parse(bytes)?;
        if envelope.tag != self.family.tag {
            return Err(StoreError::SchemaMismatch {
                expected: self.family.tag,
                found: envelope.tag,
            });
        }
        if envelope.version != self.family.version {
            return Err(StoreError::UnsupportedSchemaVersion {
                tag: self.family.tag,
                found: envelope.version,
                max_supported: self.family.version,
            });
        }
        decode_payload(envelope.payload)
    }
}

pub fn encode_record<T: VersionedRecord>(value: &T) -> Result<Vec<u8>, StoreError> {
    RecordSchema::for_family(T::FAMILY).encode(value)
}

pub fn decode_record<T: VersionedRecord>(bytes: &[u8]) -> Result<T, StoreError> {
    RecordSchema::for_family(T::FAMILY).decode(bytes)
}

/// The validated envelope header plus its still-encoded payload.
struct RecordEnvelope<'a> {
    tag: u16,
    version: u16,
    payload: &'a [u8],
}

impl<'a> RecordEnvelope<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self, StoreError> {
        let Some(([magic_a, magic_b, tag_a, tag_b, version_a, version_b], payload)) =
            bytes.split_first_chunk::<HEADER_LEN>()
        else {
            return Err(corrupt("truncated record header"));
        };
        if [*magic_a, *magic_b] != ENVELOPE_MAGIC {
            return Err(corrupt("invalid record magic"));
        }
        Ok(Self {
            tag: u16::from_be_bytes([*tag_a, *tag_b]),
            version: u16::from_be_bytes([*version_a, *version_b]),
            payload,
        })
    }
}

fn decode_payload<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
    let (value, rest) = postcard::take_from_bytes(bytes).map_err(corrupt)?;
    if !rest.is_empty() {
        return Err(corrupt("trailing bytes after record payload"));
    }
    Ok(value)
}

fn corrupt(detail: impl ToString) -> StoreError {
    StoreError::Corrupt {
        detail: detail.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Record(u8);

    impl VersionedRecord for Record {
        const FAMILY: RecordFamily = families::DISPATCH_RECEIPT;
    }

    #[test]
    fn envelope_binds_magic_tag_version_and_entire_payload() {
        let wire = encode_record(&Record(42)).unwrap();
        assert_eq!(wire, *b"O1\x00\x20\x00\x01\x2a");
        assert_eq!(decode_record::<Record>(&wire), Ok(Record(42)));
        assert_eq!(
            RecordSchema::<u8>::for_family(families::SESSION).decode(&wire),
            Err(StoreError::SchemaMismatch {
                expected: 1,
                found: 32
            })
        );
        for found in [0_u16, 2] {
            let mut damaged = wire.clone();
            damaged[4..6].copy_from_slice(&found.to_be_bytes());
            assert_eq!(
                decode_record::<Record>(&damaged),
                Err(StoreError::UnsupportedSchemaVersion {
                    tag: Record::FAMILY.tag(),
                    found,
                    max_supported: 1
                })
            );
        }
        let mut damaged = wire.clone();
        damaged[0] = b'X';
        for bytes in [
            &wire[..5],
            &wire[..6],
            &wire[6..],
            &damaged,
            &[wire.as_slice(), &[0]].concat(),
        ] {
            assert!(matches!(
                decode_record::<Record>(bytes),
                Err(StoreError::Corrupt { .. })
            ));
        }
    }
}
