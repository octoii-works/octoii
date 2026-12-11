//! RFC-0002: Content-addressed binary artifact metadata, quotas, and digest validation.

use serde::{Deserialize, Serialize};

use crate::{KernelError, SessionId};

/// Hard size cap for a single artifact payload (2 MiB, safely within `MAX_FRAME_BYTES`).
pub const MAX_ARTIFACT_BYTES: usize = 2 * 1024 * 1024;

/// Per-session cumulative storage quota for artifacts (32 MiB).
pub const MAX_SESSION_ARTIFACT_BYTES: u64 = 32 * 1024 * 1024;

/// Metadata record for a content-addressed artifact scoped to a single [`SessionId`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArtifactMeta {
    pub hash_hex: String,
    pub session_id: SessionId,
    pub size_bytes: u64,
    pub mime: String,
    pub name: Option<String>,
    pub created_ms: u64,
}

impl ArtifactMeta {
    /// Returns the canonical content-addressed URI (`blake3:<64-lowercase-hex>`).
    pub fn uri(&self) -> String {
        format!("blake3:{}", self.hash_hex)
    }
}

/// Metadata plus raw payload returned by `artifact.get`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArtifactBlob {
    pub meta: ArtifactMeta,
    #[serde(with = "serde_bytes")]
    pub bytes: Vec<u8>,
}

/// Validates that `hash_hex` is exactly 64 lowercase hexadecimal characters (`0-9a-f`).
pub fn validate_artifact_hash(hash_hex: &str) -> Result<(), KernelError> {
    if hash_hex.len() != 64
        || !hash_hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(KernelError::enoent("invalid artifact hash"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KernelErrorCode;

    #[test]
    fn validate_artifact_hash_accepts_64_lowercase_hex_and_rejects_malformed() {
        let valid = "0123456789abcdef".repeat(4);
        assert_eq!(valid.len(), 64);
        assert!(validate_artifact_hash(&valid).is_ok());

        let invalid_cases = [
            "",
            "abcd",
            &"a".repeat(63),
            &"a".repeat(65),
            &"AB".repeat(32),
            &format!("{}A", "a".repeat(63)),
            &"zz".repeat(32),
            &format!("../{}", "a".repeat(61)),
        ];
        for bad in invalid_cases {
            let err = validate_artifact_hash(bad).unwrap_err();
            assert_eq!(err.code, KernelErrorCode::Enoent, "case: {bad}");
        }
    }

    #[test]
    fn artifact_meta_uri_and_cbor_roundtrip() {
        let hash_hex = "fe".repeat(32);
        let meta = ArtifactMeta {
            hash_hex: hash_hex.clone(),
            session_id: SessionId([0x11; 16]),
            size_bytes: 5,
            mime: "text/plain".to_string(),
            name: Some("hello.txt".to_string()),
            created_ms: 42_000,
        };
        assert_eq!(meta.uri(), format!("blake3:{hash_hex}"));

        let blob = ArtifactBlob {
            meta: meta.clone(),
            bytes: b"hello".to_vec(),
        };
        let mut encoded = Vec::new();
        ciborium::into_writer(&blob, &mut encoded).unwrap();
        let decoded: ArtifactBlob = ciborium::from_reader(encoded.as_slice()).unwrap();
        assert_eq!(decoded, blob);
    }
}
