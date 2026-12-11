//! RFC-0002/0005 PTY transport framing: Viewport-First checkpoints,
//! DEC Mode 2026 atomic batching (32ms timeout), 8ms (120Hz) burst micro-batching,
//! and adaptive stream compression (`< 256B` raw, `>= 512B` LZ4).

#![forbid(unsafe_code)]
