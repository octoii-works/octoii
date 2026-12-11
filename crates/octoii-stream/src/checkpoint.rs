//! Viewport-First fast-resync checkpoint (< 8 KiB target) and lazy scrollback history pagination.

use serde::{Deserialize, Serialize};

use crate::codec::{encode_payload, EncodedFrame};

/// Target maximum size (8 KiB) for the initial Viewport-First attach/resync frame.
pub const VIEWPORT_FIRST_TARGET_BYTES: usize = 8 * 1024;

/// Authoritative terminal mode bits synchronized alongside a viewport checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct VtModeBits {
    pub alt_screen: bool,
    pub bracketed_paste: bool,
    pub sync_output: bool,
    pub sgr_mouse_1006: bool,
    pub termios_echo: bool,
}

/// Lightweight Viewport-First checkpoint for fast initial attach/resync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewportCheckpoint {
    pub stream_offset: u64,
    pub cols: u16,
    pub rows: u16,
    pub modes: VtModeBits,
    pub viewport_ansi: EncodedFrame,
    pub has_scrollback_history: bool,
    pub total_scrollback_lines: u64,
}

impl ViewportCheckpoint {
    /// Builds a `ViewportCheckpoint`, automatically applying adaptive stream compression.
    pub fn build(
        stream_offset: u64,
        cols: u16,
        rows: u16,
        modes: VtModeBits,
        raw_viewport_ansi: &[u8],
        has_scrollback_history: bool,
        total_scrollback_lines: u64,
    ) -> Self {
        Self {
            stream_offset,
            cols,
            rows,
            modes,
            viewport_ansi: encode_payload(raw_viewport_ansi),
            has_scrollback_history,
            total_scrollback_lines,
        }
    }

    /// Returns `true` if the encoded viewport payload exceeds the 8 KiB fast-first-frame budget.
    pub fn exceeds_fast_first_frame_budget(&self) -> bool {
        self.viewport_ansi.payload.len() > VIEWPORT_FIRST_TARGET_BYTES
    }
}

/// Paginated historical scrollback slice fetched lazily over `Bulk(-1)` priority streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub start_line: u64,
    pub end_line: u64,
    pub encoded_lines: EncodedFrame,
    pub has_more: bool,
}

impl HistoryPage {
    /// Builds a `HistoryPage`, automatically applying adaptive stream compression.
    pub fn build(start_line: u64, end_line: u64, raw_lines: &[u8], has_more: bool) -> Self {
        Self {
            start_line,
            end_line,
            encoded_lines: encode_payload(raw_lines),
            has_more,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{decode_payload, WireEncoding};

    #[test]
    fn viewport_checkpoint_compresses_and_checks_8kib_budget() {
        let modes = VtModeBits {
            alt_screen: false,
            bracketed_paste: true,
            sync_output: false,
            sgr_mouse_1006: true,
            termios_echo: true,
        };
        let ansi = b"\x1b[2J\x1b[Hprompt> \x1b[32mok\x1b[0m\n".repeat(40);
        let ckpt = ViewportCheckpoint::build(4096, 120, 40, modes, &ansi, true, 500);

        assert_eq!(ckpt.viewport_ansi.encoding, WireEncoding::Lz4);
        assert!(!ckpt.exceeds_fast_first_frame_budget());
        assert_eq!(decode_payload(&ckpt.viewport_ansi).unwrap().as_ref(), ansi.as_slice());

        // Incompressible > 8 KiB payload triggers budget warning
        let mut x: u64 = 0x1234_5678_9ABC_DEF0;
        let mut huge = Vec::with_capacity(VIEWPORT_FIRST_TARGET_BYTES + 256);
        for _ in 0..(VIEWPORT_FIRST_TARGET_BYTES + 256) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            huge.push((x & 0xFF) as u8);
        }
        let big_ckpt = ViewportCheckpoint::build(8192, 120, 40, modes, &huge, false, 0);
        assert!(big_ckpt.exceeds_fast_first_frame_budget());
    }

    #[test]
    fn history_page_builds_and_roundtrips() {
        let lines = b"log entry line\n".repeat(100);
        let page = HistoryPage::build(100, 200, &lines, true);
        assert_eq!(page.start_line, 100);
        assert_eq!(page.end_line, 200);
        assert!(page.has_more);
        assert_eq!(page.encoded_lines.encoding, WireEncoding::Lz4);
        assert_eq!(
            decode_payload(&page.encoded_lines).unwrap().as_ref(),
            lines.as_slice()
        );
    }
}
