use serde::{Deserialize, Serialize};

use crate::{
    HostId, StoreError,
    codec::{self, RecordFamily, VersionedRecord, families},
};

pub const MAX_HOME_FILE_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HomeFileRecord {
    #[serde(with = "serde_bytes")]
    pub content: Vec<u8>,
    pub blake3: [u8; 32],
    pub rev: u64,
    pub updated_at_ms: u64,
    pub updated_by: HostId,
    pub deleted: bool,
}

impl VersionedRecord for HomeFileRecord {
    const FAMILY: RecordFamily = families::HOME_FILE;
}

impl HomeFileRecord {
    pub fn is_text(bytes: &[u8]) -> bool {
        bytes.len() <= MAX_HOME_FILE_BYTES
            && std::str::from_utf8(bytes).is_ok()
            && !bytes
                .iter()
                .any(|&byte| byte.is_ascii_control() && !matches!(byte, b'\t' | b'\r' | b'\n'))
    }

    pub fn encode(&self) -> Result<Vec<u8>, StoreError> {
        self.validate()?;
        codec::encode_record(self)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        if bytes.len() > MAX_HOME_FILE_BYTES + 256 {
            return Err(invalid());
        }
        let row: Self = codec::decode_record(bytes)?;
        row.validate()?;
        Ok(row)
    }

    fn validate(&self) -> Result<(), StoreError> {
        if self.rev == 0
            || self.deleted && !self.content.is_empty()
            || !Self::is_text(&self.content)
            || blake3::hash(&self.content).as_bytes() != &self.blake3
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn invalid() -> StoreError {
    StoreError::Corrupt {
        detail: "invalid User Home text record".into(),
    }
}
