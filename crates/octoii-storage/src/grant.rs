//! Scoped observer coordinates and authority-issued enrollment records.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    StoreError, Volume,
    codec::{RecordFamily, VersionedRecord, families},
};

pub const PROFILE_DIR: &str = "proc.v1";
pub const PACK_DIR: &str = "pack";
pub const READER_DIR: &str = "reader.v1";
pub const RECIPIENT_FILE: &str = "recipient";
const RECIPIENT_HEADER: [u8; 2] = *b"G1";

/// The scoped reader's private recipient record. The version identifies the
/// key material format independently of the native library's C ABI.
pub struct ScopedRecipient {
    pub authority: [u8; 32],
    pub seed: Zeroizing<[u8; 32]>,
}

impl ScopedRecipient {
    pub const ENCODED_LEN: usize = 2 + 32 + 32;

    pub fn encode(&self) -> Zeroizing<[u8; Self::ENCODED_LEN]> {
        let mut record = Zeroizing::new([0; Self::ENCODED_LEN]);
        record[..2].copy_from_slice(&RECIPIENT_HEADER);
        record[2..34].copy_from_slice(&self.authority);
        record[34..].copy_from_slice(self.seed.as_ref());
        record
    }

    pub fn decode(record: &[u8]) -> Result<Self, StoreError> {
        let malformed = || StoreError::Corrupt {
            detail: "invalid scoped recipient record".into(),
        };
        let record = record
            .strip_prefix(&RECIPIENT_HEADER)
            .ok_or_else(malformed)?;
        let ([authority, seed], []) = record.as_chunks::<32>() else {
            return Err(malformed());
        };
        Ok(Self {
            authority: *authority,
            seed: Zeroizing::new(*seed),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopedVolume {
    Catalog,
    Session([u8; 16]),
}

impl ScopedVolume {
    pub fn volume(self) -> Volume {
        match self {
            Self::Catalog => Volume::Catalog,
            Self::Session(id) => Volume::Session(id),
        }
    }

    pub fn record(self) -> String {
        match self {
            Self::Catalog => "catalog".into(),
            Self::Session(id) => format!("session-{}", hex::encode(id)),
        }
    }
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub struct ReadGrant {
    pub authority: [u8; 32],
    pub volume: [u8; 16],
    pub trusted_roster: [u8; 32],
    pub rosters: Vec<Vec<u8>>,
    pub envelopes: Vec<Vec<u8>>,
}

impl VersionedRecord for ReadGrant {
    const FAMILY: RecordFamily = families::READ_GRANT;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_recipient_requires_an_exact_versioned_record() {
        let recipient = ScopedRecipient {
            authority: [17; 32],
            seed: Zeroizing::new([29; 32]),
        };
        let mut encoded = recipient.encode();
        assert_eq!(&encoded[..2], b"G1");
        let decoded = ScopedRecipient::decode(encoded.as_ref()).unwrap();
        assert_eq!(decoded.authority, recipient.authority);
        assert_eq!(decoded.seed.as_ref(), recipient.seed.as_ref());
        assert!(ScopedRecipient::decode(&encoded[..ScopedRecipient::ENCODED_LEN - 1]).is_err());
        let mut oversized = Zeroizing::new([0; ScopedRecipient::ENCODED_LEN + 1]);
        oversized[..ScopedRecipient::ENCODED_LEN].copy_from_slice(encoded.as_ref());
        assert!(ScopedRecipient::decode(oversized.as_ref()).is_err());
        encoded[1] = b'2';
        assert!(ScopedRecipient::decode(encoded.as_ref()).is_err());
    }
}
