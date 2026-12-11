//! Length-prefixed standard binary CBOR (RFC 8949 / `ciborium`) wire framing for `octoii/v1`.

use octoii_core::{EventSubId, KernelError, KernelEvent, SignedGrant, TerminalAttachmentId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::rpc::{RpcCall, RpcReply, TerminalStreamEvent};

/// Unified QUIC/UDS ALPN identifier for Octoii microkernel v1.
pub const PROTOCOL_ALPN: &[u8] = b"octoii/v1";
/// Wire envelope version.
pub const PROTOCOL_VERSION: u16 = 1;
/// Advertised `octoii/v1` protocol capabilities exchanged via `WireFrame::Hello`.
pub const PROTOCOL_FEATURES: &[&str] = &[
    "cbor",
    "lz4",
    "osc7900",
    "osc7901",
    "pipe",
    "events",
    "scoped_sandbox",
];
/// Maximum single frame payload size (4 MiB) to prevent OOM DoS.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum WireError {
    #[error("frame length {len} exceeds maximum {MAX_FRAME_BYTES}")]
    FrameTooLarge { len: usize },
    #[error("unsupported protocol version {0} (expected {PROTOCOL_VERSION})")]
    UnsupportedVersion(u16),
    #[error("codec error: {0}")]
    Codec(String),
}

/// Top-level multiplexed `octoii/v1` wire frame.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum WireFrame {
    /// Optional capability negotiation frame exchanged at connection start.
    Hello {
        version: u16,
        features: Vec<String>,
    },
    Request {
        version: u16,
        id: u64,
        /// Optional Ed25519 delegation chain (required for remote/non-root callers).
        grant_chain: Vec<SignedGrant>,
        /// Optional two-phase `OCTOII_TOKEN` identifying a spawned child `Proc` on local UDS.
        #[serde(default)]
        proc_token: Option<String>,
        call: RpcCall,
    },
    Response {
        id: u64,
        result: Result<RpcReply, KernelError>,
    },
    TerminalStream {
        attachment_id: TerminalAttachmentId,
        event: TerminalStreamEvent,
    },
    KernelEvent {
        sub_id: EventSubId,
        event: KernelEvent,
    },
}

impl WireFrame {
    pub fn hello() -> Self {
        Self::Hello {
            version: PROTOCOL_VERSION,
            features: PROTOCOL_FEATURES.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    pub fn request(id: u64, grant_chain: Vec<SignedGrant>, call: RpcCall) -> Self {
        Self::Request {
            version: PROTOCOL_VERSION,
            id,
            grant_chain,
            proc_token: None,
            call,
        }
    }

    pub fn proc_request(id: u64, proc_token: String, call: RpcCall) -> Self {
        Self::Request {
            version: PROTOCOL_VERSION,
            id,
            grant_chain: Vec::new(),
            proc_token: Some(proc_token),
            call,
        }
    }

    pub fn response(id: u64, result: Result<RpcReply, KernelError>) -> Self {
        Self::Response { id, result }
    }
}

/// Serializes `frame` into a CBOR payload bounded by [`MAX_FRAME_BYTES`].
pub fn encode_frame(frame: &WireFrame) -> Result<Vec<u8>, WireError> {
    let mut payload = Vec::new();
    ciborium::into_writer(frame, &mut payload).map_err(|e| WireError::Codec(e.to_string()))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(WireError::FrameTooLarge { len: payload.len() });
    }
    Ok(payload)
}

/// Decodes a CBOR payload bounded by [`MAX_FRAME_BYTES`] and validates protocol version.
pub fn decode_frame(bytes: &[u8]) -> Result<WireFrame, WireError> {
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(WireError::FrameTooLarge { len: bytes.len() });
    }
    let mut cursor = std::io::Cursor::new(bytes);
    let frame: WireFrame =
        ciborium::from_reader(&mut cursor).map_err(|e| WireError::Codec(e.to_string()))?;
    if cursor.position() as usize != bytes.len() {
        return Err(WireError::Codec("trailing bytes after wire frame".into()));
    }
    match &frame {
        WireFrame::Request { version, .. } | WireFrame::Hello { version, .. }
            if *version != PROTOCOL_VERSION =>
        {
            return Err(WireError::UnsupportedVersion(*version));
        }
        _ => {}
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{PressureLevel, KernelErrorCode};
    use crate::rpc::NodeMetrics;

    #[test]
    fn wire_frame_roundtrip_and_version_validation() {
        let req = WireFrame::request(42, vec![], RpcCall::NodeMetrics);
        let encoded = encode_frame(&req).unwrap();
        let decoded = decode_frame(&encoded).unwrap();
        assert_eq!(decoded, req);

        let reply = WireFrame::response(
            42,
            Ok(RpcReply::NodeMetrics(NodeMetrics {
                uptime_ms: 1234,
                active_local_procs: 3,
                disk_available_percent: Some(64),
                disk_pressure: PressureLevel::Normal,
                memory_pressure: PressureLevel::Normal,
                cpu_io_pressure: PressureLevel::Normal,
            })),
        );
        let encoded_reply = encode_frame(&reply).unwrap();
        assert_eq!(decode_frame(&encoded_reply).unwrap(), reply);

        let err_reply = WireFrame::response(43, Err(KernelError::edeadlk("wait cycle")));
        let decoded_err = decode_frame(&encode_frame(&err_reply).unwrap()).unwrap();
        match decoded_err {
            WireFrame::Response {
                id: 43,
                result: Err(err),
            } => assert_eq!(err.code, KernelErrorCode::Edeadlk),
            other => panic!("unexpected frame: {other:?}"),
        }

        // KernelEvent CBOR roundtrip (verifies binary enum compatibility + compact encoding)
        let ev_frame = WireFrame::KernelEvent {
            sub_id: octoii_core::EventSubId(7),
            event: octoii_core::KernelEvent {
                seq: 1,
                timestamp_ms: 999,
                actor: octoii_core::ActorId([0xaa; 32]),
                session_id: Some(octoii_core::SessionId([0xbb; 16])),
                kind: octoii_core::KernelEventKind::SessionUpdated {
                    session_id: octoii_core::SessionId([0xbb; 16]),
                    rev: 1,
                    status: octoii_core::SessionStatus::Active,
                },
            },
        };
        let encoded_ev = encode_frame(&ev_frame).unwrap();
        assert_eq!(decode_frame(&encoded_ev).unwrap(), ev_frame);

        // Trailing bytes must be rejected
        let mut trailing = encoded_ev.clone();
        trailing.push(0x00);
        assert!(matches!(decode_frame(&trailing), Err(WireError::Codec(_))));

        // Bad version rejected
        let bad = WireFrame::Request {
            version: 99,
            id: 1,
            grant_chain: vec![],
            proc_token: None,
            call: RpcCall::NodeInfo,
        };
        let mut raw = Vec::new();
        ciborium::into_writer(&bad, &mut raw).unwrap();
        assert!(matches!(
            decode_frame(&raw),
            Err(WireError::UnsupportedVersion(99))
        ));
    }
}
