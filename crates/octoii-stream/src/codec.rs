//! Adaptive stream compression codec (`< 256B` / `< 512B` raw, `>= 512B` LZ4 with OOM bomb guard).

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::StreamError;

/// Interactive keystroke/cursor echo threshold below which payloads are never compressed.
pub const RAW_THRESHOLD_BYTES: usize = 256;

/// Minimum payload size eligible for LZ4 compression.
pub const COMPRESS_THRESHOLD_BYTES: usize = 512;

/// Hard upper bound on any decompressed frame (2 MiB) to prevent decompression-bomb OOMs.
pub const MAX_DECOMPRESSED_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireEncoding {
    Raw,
    Lz4,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodedFrame {
    pub encoding: WireEncoding,
    #[serde(with = "serde_bytes_payload")]
    pub payload: Bytes,
}

/// Encodes `raw` adaptively: `< 512` bytes always stay `Raw`; `>= 512` bytes use `Lz4`
/// only when compressed output is strictly smaller than `raw`.
pub fn encode_payload(raw: &[u8]) -> EncodedFrame {
    if raw.len() < COMPRESS_THRESHOLD_BYTES {
        return EncodedFrame {
            encoding: WireEncoding::Raw,
            payload: Bytes::copy_from_slice(raw),
        };
    }

    let compressed = lz4_flex::block::compress_prepend_size(raw);
    if compressed.len() < raw.len() {
        EncodedFrame {
            encoding: WireEncoding::Lz4,
            payload: Bytes::from(compressed),
        }
    } else {
        EncodedFrame {
            encoding: WireEncoding::Raw,
            payload: Bytes::copy_from_slice(raw),
        }
    }
}

/// Decodes an `EncodedFrame`, returning zero-copy `Bytes` for `Raw` or enforcing
/// `MAX_DECOMPRESSED_BYTES` before decompressing `Lz4`.
pub fn decode_payload(frame: &EncodedFrame) -> Result<Bytes, StreamError> {
    match frame.encoding {
        WireEncoding::Raw => Ok(frame.payload.clone()),
        WireEncoding::Lz4 => {
            if frame.payload.len() < 4 {
                return Err(StreamError::InvalidCompressedFrame(
                    "missing 4-byte little-endian uncompressed size prefix".to_string(),
                ));
            }
            let declared = u32::from_le_bytes([
                frame.payload[0],
                frame.payload[1],
                frame.payload[2],
                frame.payload[3],
            ]) as usize;
            if declared > MAX_DECOMPRESSED_BYTES {
                return Err(StreamError::DecompressedTooLarge {
                    declared,
                    max: MAX_DECOMPRESSED_BYTES,
                });
            }
            let out = lz4_flex::block::decompress_size_prepended(&frame.payload)
                .map_err(|e| StreamError::InvalidCompressedFrame(e.to_string()))?;
            if out.len() > MAX_DECOMPRESSED_BYTES {
                return Err(StreamError::DecompressedTooLarge {
                    declared: out.len(),
                    max: MAX_DECOMPRESSED_BYTES,
                });
            }
            Ok(Bytes::from(out))
        }
    }
}

mod serde_bytes_payload {
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(bytes: &Bytes, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_bytes(bytes.as_ref())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Bytes, D::Error>
    where
        D: Deserializer<'de>,
    {
        let vec = Vec::<u8>::deserialize(deserializer)?;
        Ok(Bytes::from(vec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_payloads_below_512_never_compress() {
        for size in [0, 1, 64, RAW_THRESHOLD_BYTES - 1, COMPRESS_THRESHOLD_BYTES - 1] {
            let repetitive = vec![b'A'; size];
            let frame = encode_payload(&repetitive);
            assert_eq!(frame.encoding, WireEncoding::Raw, "size {size} must stay Raw");
            assert_eq!(frame.payload.as_ref(), repetitive.as_slice());
            assert_eq!(decode_payload(&frame).unwrap().as_ref(), repetitive.as_slice());
        }
    }

    #[test]
    fn compressible_large_payload_uses_lz4_and_roundtrips() {
        let data = b"ANSI line \x1b[32mhello world\x1b[0m\n".repeat(128);
        assert!(data.len() >= COMPRESS_THRESHOLD_BYTES);

        let frame = encode_payload(&data);
        assert_eq!(frame.encoding, WireEncoding::Lz4);
        assert!(frame.payload.len() < data.len());

        let decoded = decode_payload(&frame).unwrap();
        assert_eq!(decoded.as_ref(), data.as_slice());
    }

    #[test]
    fn incompressible_large_payload_falls_back_to_raw() {
        // Pseudo-random incompressible bytes >= 512B
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut raw = Vec::with_capacity(1024);
        for _ in 0..1024 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            raw.push((x & 0xFF) as u8);
        }

        let frame = encode_payload(&raw);
        assert_eq!(frame.encoding, WireEncoding::Raw);
        assert_eq!(decode_payload(&frame).unwrap().as_ref(), raw.as_slice());
    }

    #[test]
    fn rejects_decompression_bomb_and_corrupt_lz4_frames() {
        let too_large = (MAX_DECOMPRESSED_BYTES as u32 + 1).to_le_bytes();
        let mut bomb_payload = Vec::from(too_large);
        bomb_payload.extend_from_slice(&[0u8; 8]);
        let bomb_frame = EncodedFrame {
            encoding: WireEncoding::Lz4,
            payload: Bytes::from(bomb_payload),
        };
        assert_eq!(
            decode_payload(&bomb_frame),
            Err(StreamError::DecompressedTooLarge {
                declared: MAX_DECOMPRESSED_BYTES + 1,
                max: MAX_DECOMPRESSED_BYTES,
            })
        );

        let truncated = EncodedFrame {
            encoding: WireEncoding::Lz4,
            payload: Bytes::from_static(&[1, 0]),
        };
        assert!(matches!(
            decode_payload(&truncated),
            Err(StreamError::InvalidCompressedFrame(_))
        ));
    }
}
