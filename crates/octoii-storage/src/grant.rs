//! Scoped observer coordinates and authority-issued enrollment records.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    StoreError, Volume,
    codec::{VersionedRecord, tags},
};

pub const PROFILE_DIR: &str = "proc.v1";
pub const PACK_DIR: &str = "pack";
pub const READER_DIR: &str = "desktop-reader.v1";
pub const RECIPIENT_FILE: &str = "recipient";
const RECIPIENT_HEADER: [u8; 2] = [2, 1];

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
    Memory,
    Session([u8; 16]),
}

impl ScopedVolume {
    pub fn volume(self) -> Volume {
        match self {
            Self::Catalog => Volume::Catalog,
            Self::Memory => Volume::Memory,
            Self::Session(id) => Volume::Session(id),
        }
    }

    pub fn record(self) -> String {
        match self {
            Self::Catalog => "catalog".into(),
            Self::Memory => "memory".into(),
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
    const SCHEMA_TAG: u16 = tags::READ_GRANT;
}
