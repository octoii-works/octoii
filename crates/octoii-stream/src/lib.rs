//! RFC-0002/0005 PTY transport framing: Viewport-First checkpoints,
//! DEC Mode 2026 atomic batching (32ms timeout), 8ms (120Hz) burst micro-batching,
//! and adaptive stream compression (`< 256B` raw, `>= 512B` LZ4).

#![forbid(unsafe_code)]

pub mod batcher;
pub mod checkpoint;
pub mod codec;

use thiserror::Error;

/// Errors returned by `octoii-stream` framing and decompression helpers.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StreamError {
    #[error("decompressed payload size {declared} bytes exceeds maximum allowed {max} bytes")]
    DecompressedTooLarge { declared: usize, max: usize },

    #[error("invalid compressed LZ4 frame: {0}")]
    InvalidCompressedFrame(String),
}
