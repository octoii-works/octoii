//! Typed version envelopes for persisted Octoii records.

use std::marker::PhantomData;

use serde::{Serialize, de::DeserializeOwned};

use crate::StoreError;

pub const ENVELOPE_MAGIC: [u8; 2] = *b"O2";
const HEADER_LEN: usize = 6;

/// Record tags are stable on disk. Extensions to an RFC family use distinct
/// tags so records with overlapping payload shapes cannot cross key families.
pub mod tags {
    pub const SESSION: u16 = 0x0001;
    pub const PROC: u16 = 0x0002;
    pub const PROC_ENTRY: u16 = 0x0003;
    pub const APPROVAL_REQUEST: u16 = 0x0004;
    pub const DRIVER_STATE: u16 = 0x0005;
    pub const OUTBOX: u16 = 0x0006;
    pub const PTY_SNAPSHOT: u16 = 0x0007;
    pub const SCHEDULE: u16 = 0x0008;
    pub const BROWSER_EVIDENCE: u16 = 0x0009;
    pub const ROSTER_REVOCATION: u16 = 0x000a;
    pub const CATALOG_SESSION_INDEX: u16 = 0x0101;
    pub const APPROVAL_RECEIPT: u16 = 0x0104;
    pub const ALARM: u16 = 0x0201;
    pub const LOCAL_VOLUME_IMAGE: u16 = 0x0202;
    pub const EXEC_GRANT: u16 = 0x0203;
    pub const READ_GRANT: u16 = 0x0204;
}

/// Implement for a record in the crate that defines its persisted type.
pub trait VersionedRecord: Serialize + DeserializeOwned {
    const SCHEMA_TAG: u16;
    const CURRENT_VERSION: u16 = 1;
}

/// A single schema binding for a record whose type is owned by another crate.
pub struct RecordSchema<T> {
    tag: u16,
    version: u16,
    record: PhantomData<fn() -> T>,
}

impl<T: Serialize + DeserializeOwned> RecordSchema<T> {
    pub const fn new(tag: u16) -> Self {
        Self::versioned(tag, 1)
    }

    pub const fn versioned(tag: u16, version: u16) -> Self {
        assert!(version != 0, "record schema versions begin at one");
        Self {
            tag,
            version,
            record: PhantomData,
        }
    }

    pub fn encode(&self, value: &T) -> Result<Vec<u8>, StoreError> {
        let mut bytes = Vec::from(ENVELOPE_MAGIC);
        bytes.extend_from_slice(&self.tag.to_be_bytes());
        bytes.extend_from_slice(&self.version.to_be_bytes());
        postcard::to_extend(value, bytes).map_err(|error| StoreError::Persistence {
            operation: "encode record".into(),
            detail: error.to_string(),
        })
    }

    pub fn decode(&self, bytes: &[u8]) -> Result<T, StoreError> {
        self.decode_versioned(bytes, |version, _| Err(self.unsupported(version)))
    }

    /// Decode the current schema or upgrade an explicit older version. A
    /// migration must decode one complete payload through `RecordPayload`.
    pub fn decode_versioned<F>(&self, bytes: &[u8], migrate: F) -> Result<T, StoreError>
    where
        F: FnOnce(u16, RecordPayload<'_>) -> Result<T, StoreError>,
    {
        let envelope = RecordEnvelope::parse(bytes)?;
        if envelope.tag != self.tag {
            return Err(StoreError::SchemaMismatch {
                expected: self.tag,
                found: envelope.tag,
            });
        }
        if envelope.version == 0 || envelope.version > self.version {
            return Err(self.unsupported(envelope.version));
        }
        if envelope.version == self.version {
            return decode_payload(envelope.payload);
        }

        let mut consumed = false;
        let value = migrate(
            envelope.version,
            RecordPayload {
                bytes: envelope.payload,
                consumed: &mut consumed,
            },
        )?;
        if !consumed {
            return Err(corrupt("record migration did not decode its payload"));
        }
        Ok(value)
    }

    fn unsupported(&self, found: u16) -> StoreError {
        StoreError::UnsupportedSchemaVersion {
            tag: self.tag,
            found,
            max_supported: self.version,
        }
    }
}

pub fn encode_record<T: VersionedRecord>(value: &T) -> Result<Vec<u8>, StoreError> {
    RecordSchema::versioned(T::SCHEMA_TAG, T::CURRENT_VERSION).encode(value)
}

pub fn decode_record<T: VersionedRecord>(bytes: &[u8]) -> Result<T, StoreError> {
    RecordSchema::versioned(T::SCHEMA_TAG, T::CURRENT_VERSION).decode(bytes)
}

pub fn decode_record_versioned<T: VersionedRecord, F>(
    bytes: &[u8],
    migrate: F,
) -> Result<T, StoreError>
where
    F: FnOnce(u16, RecordPayload<'_>) -> Result<T, StoreError>,
{
    RecordSchema::versioned(T::SCHEMA_TAG, T::CURRENT_VERSION).decode_versioned(bytes, migrate)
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

/// One older record payload available to an explicit schema migration.
pub struct RecordPayload<'a> {
    bytes: &'a [u8],
    consumed: &'a mut bool,
}

impl RecordPayload<'_> {
    pub fn decode<T: DeserializeOwned>(self) -> Result<T, StoreError> {
        let value = decode_payload(self.bytes)?;
        *self.consumed = true;
        Ok(value)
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
        const SCHEMA_TAG: u16 = 0x1234;
        const CURRENT_VERSION: u16 = 2;
    }

    #[test]
    fn envelope_binds_magic_tag_version_and_entire_payload() {
        let wire = encode_record(&Record(42)).unwrap();
        assert_eq!(wire, *b"O2\x12\x34\x00\x02\x2a");
        assert_eq!(decode_record::<Record>(&wire), Ok(Record(42)));
        assert_eq!(
            RecordSchema::<u8>::new(0x1235).decode(&wire),
            Err(StoreError::SchemaMismatch {
                expected: 0x1235,
                found: 0x1234
            })
        );
        let mut damaged = wire.clone();
        damaged[5] = 3;
        assert_eq!(
            decode_record_versioned::<Record, _>(&damaged, |_, _| panic!("future version")),
            Err(StoreError::UnsupportedSchemaVersion {
                tag: Record::SCHEMA_TAG,
                found: 3,
                max_supported: 2
            })
        );
        damaged[5] = 0;
        assert!(matches!(
            decode_record_versioned::<Record, _>(&damaged, |_, _| panic!("zero version")),
            Err(StoreError::UnsupportedSchemaVersion { found: 0, .. })
        ));
        damaged[5] = 2;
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

    #[test]
    fn explicit_upgrade_requires_a_complete_older_payload() {
        let mut bytes = RecordSchema::<u8>::new(Record::SCHEMA_TAG)
            .encode(&41)
            .unwrap();
        assert!(matches!(
            decode_record::<Record>(&bytes),
            Err(StoreError::UnsupportedSchemaVersion { found: 1, .. })
        ));
        let upgrade = |version, payload: RecordPayload<'_>| {
            assert_eq!(version, 1);
            Ok(Record(payload.decode::<u8>()? + 1))
        };
        assert_eq!(decode_record_versioned(&bytes, upgrade), Ok(Record(42)));
        assert!(matches!(
            decode_record_versioned(&bytes, |_, _| Ok(Record(42))),
            Err(StoreError::Corrupt { .. })
        ));
        bytes.push(0);
        assert!(matches!(
            decode_record_versioned(&bytes, upgrade),
            Err(StoreError::Corrupt { .. })
        ));
    }
}
