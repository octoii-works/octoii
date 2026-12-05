use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::schema::named_key;

pub(crate) const KEY_FIELD: &str = "idempotency_key";

/// Identity and canonical arguments of an authorized Platform tool invocation.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolIdempotency {
    identity: [u8; 32],
    digest: [u8; 32],
}

impl ToolIdempotency {
    pub fn key(&self) -> Bytes {
        named_key("tool-receipt/", &hex::encode(self.identity))
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
}
