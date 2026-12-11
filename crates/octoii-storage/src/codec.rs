//! Typed CBOR (RFC 8949) version envelopes (`O1` + `(tag, version)`) for persisted Octoii records.

use std::io::Cursor;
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

/// Canonical persisted record families for Octoii microkernel and userland services.
pub mod families {
    use super::RecordFamily;

    pub const SESSION: RecordFamily = RecordFamily::new(0x0001, 1);
    pub const PROC: RecordFamily = RecordFamily::new(0x0002, 1);
    pub const ASK_REQUEST: RecordFamily = RecordFamily::new(0x0003, 1);
    pub const REVOCATION: RecordFamily = RecordFamily::new(0x0004, 1);
    pub const ARTIFACT: RecordFamily = RecordFamily::new(0x0005, 1);
    pub const QUEUE_ITEM: RecordFamily = RecordFamily::new(0x0006, 1);
    pub const HOME_FILE: RecordFamily = RecordFamily::new(0x0007, 1);
    pub const SCHEDULE: RecordFamily = RecordFamily::new(0x0008, 1);
    pub const CODE_MODE_JOURNAL: RecordFamily = RecordFamily::new(0x0009, 1);
    pub const READ_GRANT: RecordFamily = RecordFamily::new(0x000a, 1);
    pub const EVENT_LOG: RecordFamily = RecordFamily::new(0x000b, 1);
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
        ciborium::into_writer(value, &mut bytes).map_err(|error| StoreError::Persistence {
            operation: "encode record".into(),
            detail: error.to_string(),
        })?;
        Ok(bytes)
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

/// The validated envelope header plus its still-encoded CBOR payload.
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
    let mut cursor = Cursor::new(bytes);
    let value: T = ciborium::from_reader(&mut cursor).map_err(corrupt)?;
    if cursor.position() as usize != bytes.len() {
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
    struct RecordV1 {
        value: u8,
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct RecordV1Extended {
        value: u8,
        #[serde(default)]
        extra: Option<String>,
    }

    impl VersionedRecord for RecordV1 {
        const FAMILY: RecordFamily = families::ASK_REQUEST;
    }

    impl VersionedRecord for RecordV1Extended {
        const FAMILY: RecordFamily = families::ASK_REQUEST;
    }

    #[test]
    fn envelope_binds_magic_tag_version_and_supports_cbor_field_evolution() {
        let wire = encode_record(&RecordV1 { value: 42 }).unwrap();
        assert_eq!(&wire[..6], b"O1\x00\x03\x00\x01");
        assert_eq!(decode_record::<RecordV1>(&wire), Ok(RecordV1 { value: 42 }));

        // Forward/backward additive field evolution works seamlessly in CBOR without shims.
        assert_eq!(
            decode_record::<RecordV1Extended>(&wire),
            Ok(RecordV1Extended {
                value: 42,
                extra: None
            })
        );
        let extended_wire = encode_record(&RecordV1Extended {
            value: 42,
            extra: Some("future".into()),
        })
        .unwrap();
        assert_eq!(
            decode_record::<RecordV1>(&extended_wire),
            Ok(RecordV1 { value: 42 })
        );

        assert_eq!(
            RecordSchema::<u8>::for_family(families::SESSION).decode(&wire),
            Err(StoreError::SchemaMismatch {
                expected: 1,
                found: 3
            })
        );
        for found in [0_u16, 2] {
            let mut damaged = wire.clone();
            damaged[4..6].copy_from_slice(&found.to_be_bytes());
            assert_eq!(
                decode_record::<RecordV1>(&damaged),
                Err(StoreError::UnsupportedSchemaVersion {
                    tag: RecordV1::FAMILY.tag(),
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
                decode_record::<RecordV1>(bytes),
                Err(StoreError::Corrupt { .. })
            ));
        }
    }
}
