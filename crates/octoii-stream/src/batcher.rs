//! Deterministic DEC Mode 2026 atomic batcher (32ms guard) + 8ms (120Hz) burst micro-batcher.

use bytes::{Bytes, BytesMut};

use crate::codec::RAW_THRESHOLD_BYTES;

/// Maximum hold time for an unclosed `DEC Mode 2026` synchronized output frame (32ms).
pub const SYNC_2026_TIMEOUT_MS: u64 = 32;

/// Coalescing window for high-throughput non-2026 terminal bursts (~120Hz = 8ms).
pub const BURST_BATCH_WINDOW_MS: u64 = 8;

/// Maximum buffered batch size (64 KiB) before forced flush.
pub const MAX_BATCH_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BatchMode {
    #[default]
    Idle,
    Sync2026 {
        started_at_ms: u64,
    },
    Burst {
        started_at_ms: u64,
    },
}

/// Pure deterministic frame batcher driven by caller-supplied `now_ms: u64` timestamps.
#[derive(Debug, Default)]
pub struct FrameBatcher {
    buf: BytesMut,
    mode: BatchMode,
    last_flush_ms: Option<u64>,
}

impl FrameBatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Feeds terminal output bytes and current `DEC Mode 2026` state at timestamp `now_ms`.
    pub fn push(&mut self, data: &[u8], in_mode_2026: bool, now_ms: u64) -> Option<Bytes> {
        // 1. Exiting DEC Mode 2026 (ESU): flush the complete atomic frame immediately.
        if !in_mode_2026 && matches!(self.mode, BatchMode::Sync2026 { .. }) {
            self.buf.extend_from_slice(data);
            return self.flush_now(now_ms);
        }

        // 2. Inside DEC Mode 2026 (BSU..ESU): hold until exit, 32ms timeout, or 64 KiB cap.
        if in_mode_2026 {
            if !data.is_empty() {
                self.buf.extend_from_slice(data);
            }
            if !self.buf.is_empty() && !matches!(self.mode, BatchMode::Sync2026 { .. }) {
                self.mode = BatchMode::Sync2026 {
                    started_at_ms: now_ms,
                };
            }
            if let BatchMode::Sync2026 { started_at_ms } = self.mode
                && (self.buf.len() >= MAX_BATCH_BYTES
                    || now_ms.saturating_sub(started_at_ms) >= SYNC_2026_TIMEOUT_MS)
            {
                return self.flush_now(now_ms);
            }
            return None;
        }

        // 3. Normal non-2026 output.
        if data.is_empty() {
            return self.poll_flush(now_ms);
        }

        let elapsed_since_flush = self
            .last_flush_ms
            .map_or(BURST_BATCH_WINDOW_MS, |prev| now_ms.saturating_sub(prev));

        // Zero-latency direct send for small interactive packets (< 256B) with no backlog
        // when at least 8ms has elapsed since the previous flush.
        if self.buf.is_empty()
            && data.len() < RAW_THRESHOLD_BYTES
            && elapsed_since_flush >= BURST_BATCH_WINDOW_MS
        {
            self.mode = BatchMode::Idle;
            self.last_flush_ms = Some(now_ms);
            return Some(Bytes::copy_from_slice(data));
        }

        // Burst micro-batching inside 8ms window.
        if !matches!(self.mode, BatchMode::Burst { .. }) {
            self.mode = BatchMode::Burst {
                started_at_ms: now_ms,
            };
        }
        self.buf.extend_from_slice(data);

        if let BatchMode::Burst { started_at_ms } = self.mode
            && (self.buf.len() >= MAX_BATCH_BYTES
                || now_ms.saturating_sub(started_at_ms) >= BURST_BATCH_WINDOW_MS)
        {
            return self.flush_now(now_ms);
        }

        None
    }

    /// Flushes buffered data if the active Mode 2026 (32ms) or burst (8ms) deadline has elapsed.
    pub fn poll_flush(&mut self, now_ms: u64) -> Option<Bytes> {
        if self.buf.is_empty() {
            self.mode = BatchMode::Idle;
            return None;
        }
        let expired = match self.mode {
            BatchMode::Sync2026 { started_at_ms } => {
                now_ms.saturating_sub(started_at_ms) >= SYNC_2026_TIMEOUT_MS
            }
            BatchMode::Burst { started_at_ms } => {
                now_ms.saturating_sub(started_at_ms) >= BURST_BATCH_WINDOW_MS
            }
            BatchMode::Idle => false,
        };
        if expired {
            self.flush_now(now_ms)
        } else {
            None
        }
    }

    /// Returns the exact timestamp (ms) when `poll_flush` should next be woken, or `None` when idle.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        if self.buf.is_empty() {
            return None;
        }
        match self.mode {
            BatchMode::Sync2026 { started_at_ms } => {
                Some(started_at_ms.saturating_add(SYNC_2026_TIMEOUT_MS))
            }
            BatchMode::Burst { started_at_ms } => {
                Some(started_at_ms.saturating_add(BURST_BATCH_WINDOW_MS))
            }
            BatchMode::Idle => None,
        }
    }

    /// Forces an immediate flush of any buffered bytes.
    pub fn flush_now(&mut self, now_ms: u64) -> Option<Bytes> {
        self.mode = BatchMode::Idle;
        if self.buf.is_empty() {
            return None;
        }
        self.last_flush_ms = Some(now_ms);
        Some(self.buf.split().freeze())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_interactive_echo_flushes_with_zero_latency_and_idle_has_no_deadline() {
        let mut batcher = FrameBatcher::new();
        assert_eq!(batcher.next_deadline_ms(), None);

        let first = batcher.push(b"a", false, 100).unwrap();
        assert_eq!(first.as_ref(), b"a");
        assert_eq!(batcher.next_deadline_ms(), None);

        // >= 8ms later, another keystroke also goes out with zero delay.
        let second = batcher.push(b"b", false, 108).unwrap();
        assert_eq!(second.as_ref(), b"b");
        assert_eq!(batcher.next_deadline_ms(), None);
    }

    #[test]
    fn burst_window_coalesces_packets_within_8ms_and_flushes_on_deadline() {
        let mut batcher = FrameBatcher::new();
        assert_eq!(batcher.push(b"x", false, 100).unwrap().as_ref(), b"x");

        // Within 8ms of previous flush -> enters Burst batching
        assert_eq!(batcher.push(b"line1\n", false, 102), None);
        assert_eq!(batcher.next_deadline_ms(), Some(110));
        assert_eq!(batcher.push(b"line2\n", false, 105), None);
        assert_eq!(batcher.poll_flush(109), None);

        let flushed = batcher.poll_flush(110).unwrap();
        assert_eq!(flushed.as_ref(), b"line1\nline2\n");
        assert_eq!(batcher.next_deadline_ms(), None);
    }

    #[test]
    fn mode_2026_holds_until_esu_or_32ms_timeout_or_64kib_cap() {
        let mut batcher = FrameBatcher::new();

        // Atomic frame held across chunks until Mode 2026 exits
        assert_eq!(batcher.push(b"\x1b[?2026hframe-", true, 1000), None);
        assert_eq!(batcher.next_deadline_ms(), Some(1032));
        assert_eq!(batcher.push(b"body", true, 1020), None);
        assert_eq!(batcher.poll_flush(1031), None);

        let atomic = batcher.push(b"-end\x1b[?2026l", false, 1025).unwrap();
        assert_eq!(atomic.as_ref(), b"\x1b[?2026hframe-body-end\x1b[?2026l");
        assert_eq!(batcher.next_deadline_ms(), None);

        // Anti-stall 32ms timeout if ESU never arrives
        assert_eq!(batcher.push(b"stalled-frame", true, 2000), None);
        assert_eq!(batcher.next_deadline_ms(), Some(2032));
        assert_eq!(batcher.poll_flush(2031), None);
        assert_eq!(
            batcher.poll_flush(2032).unwrap().as_ref(),
            b"stalled-frame"
        );
        assert_eq!(batcher.next_deadline_ms(), None);

        // 64 KiB cap forces flush even inside Mode 2026
        let half = vec![b'M'; MAX_BATCH_BYTES / 2];
        assert_eq!(batcher.push(&half, true, 3000), None);
        let capped = batcher.push(&half, true, 3001).unwrap();
        assert_eq!(capped.len(), MAX_BATCH_BYTES);
        assert_eq!(batcher.next_deadline_ms(), None);
    }

    #[test]
    fn flush_now_forces_immediate_drain() {
        let mut batcher = FrameBatcher::new();
        assert_eq!(batcher.flush_now(10), None);
        assert_eq!(batcher.push(b"queued", true, 10), None);
        assert_eq!(batcher.flush_now(11).unwrap().as_ref(), b"queued");
        assert_eq!(batcher.next_deadline_ms(), None);
    }
}
