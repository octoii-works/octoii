//! RFC-0002 Batch 2b: Persistent delivery queue primitives (`proc.send / queue.*`)
//! and untrusted-input ANSI/VT control-sequence sanitization.

use serde::{Deserialize, Serialize};

use crate::{ActorId, ProcInstance, QueueItemId, SessionId};

/// Maximum UTF-8 byte length for a single queued or coalesced message payload (64 KiB).
pub const MAX_QUEUE_TEXT_BYTES: usize = 64 * 1024;
/// Maximum number of pending (`Queued`) items allowed per `Session`.
pub const MAX_SESSION_QUEUE_ITEMS: usize = 256;

/// Delivery mode for `proc.send`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    Enqueue,
    Steer,
    Coalesce,
}

/// Lifecycle state of a persisted [`QueueItem`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueItemStatus {
    Queued,
    Delivered,
    Cancelled,
}

/// Persisted kernel message delivery record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: QueueItemId,
    pub session_id: SessionId,
    pub target: Option<ProcInstance>,
    pub sender: ActorId,
    pub text: String,
    pub mode: DeliveryMode,
    pub status: QueueItemStatus,
    pub created_ms: u64,
    pub delivered_ms: Option<u64>,
    #[serde(default)]
    pub attribute_sender: bool,
}

/// Strictly strips all ESC sequences (CSI, OSC, DCS/APC/PM/SOS, and 2-byte/nF ESC sequences)
/// and dangerous control characters (`0x00..=0x1F` except `\n`/`\r`/`\t`, `0x7F`, and C1 `U+0080..=U+009F`),
/// preserving valid UTF-8 / CJK / Emoji.
pub fn sanitize_untrusted_text(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        debug_assert!(raw.is_char_boundary(i));
        let byte = bytes[i];
        if byte == 0x1B {
            i = skip_escape_sequence(bytes, i);
            continue;
        }
        if byte < 0x80 {
            if matches!(byte, b'\n' | b'\r' | b'\t') || (0x20..0x7F).contains(&byte) {
                out.push(byte as char);
            }
            i += 1;
        } else {
            let ch = raw[i..].chars().next().expect("valid UTF-8 char boundary");
            if !('\u{0080}'..='\u{009F}').contains(&ch) {
                out.push(ch);
            }
            i += ch.len_utf8();
        }
    }

    debug_assert!(!out.contains('\x1b'));
    out
}

fn skip_escape_sequence(bytes: &[u8], start: usize) -> usize {
    let Some(&next) = bytes.get(start + 1) else {
        return start + 1;
    };
    match next {
        // CSI: ESC [ ... <0x40..=0x7E>
        b'[' => {
            let mut j = start + 2;
            while j < bytes.len() {
                let b = bytes[j];
                if b == 0x1B || b >= 0x80 {
                    // Embedded ESC starts a new sequence; non-ASCII UTF-8 aborts malformed CSI cleanly.
                    return j;
                }
                j += 1;
                if (0x40..=0x7E).contains(&b) || b == 0x18 || b == 0x1A {
                    return j;
                }
            }
            bytes.len()
        }
        // OSC: ESC ] ... (BEL | ESC \ | CAN | SUB)
        b']' => {
            let mut j = start + 2;
            while j < bytes.len() {
                let b = bytes[j];
                if b == 0x07 || b == 0x18 || b == 0x1A {
                    return j + 1;
                }
                if b == 0x1B {
                    if bytes.get(j + 1) == Some(&b'\\') {
                        return j + 2;
                    }
                    return j;
                }
                j += 1;
            }
            bytes.len()
        }
        // DCS / APC / PM / SOS: ESC [P_^X] ... (ESC \ | CAN | SUB)
        b'P' | b'_' | b'^' | b'X' => {
            let mut j = start + 2;
            while j < bytes.len() {
                let b = bytes[j];
                if b == 0x18 || b == 0x1A {
                    return j + 1;
                }
                if b == 0x1B && bytes.get(j + 1) == Some(&b'\\') {
                    return j + 2;
                }
                j += 1;
            }
            bytes.len()
        }
        // Back-to-back ESC: strip only the first so the following ESC sequence is parsed fully.
        0x1B => start + 1,
        // Stray ESC before explicit whitespace or multi-byte UTF-8: drop only ESC to preserve boundaries.
        b'\n' | b'\r' | b'\t' | 0x80..=0xFF => start + 1,
        // ECMA-48 nF sequence: ESC <0x20..=0x2F>+ <0x30..=0x7E> (e.g. ESC ( B)
        0x20..=0x2F => {
            let mut j = start + 2;
            while j < bytes.len() && (0x20..=0x2F).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x30..=0x7E).contains(&bytes[j]) {
                j + 1
            } else {
                start + 2
            }
        }
        // Standard 2-byte ESC sequence.
        _ => start + 2,
    }
}

/// Prepends an unforgeable `[from: <actor-prefix>] ` attribution tag to sanitized text.
pub fn format_attributed_text(sender: ActorId, text: &str) -> String {
    let full = hex::encode(sender.0);
    let short = &full[..12];
    let sanitized = sanitize_untrusted_text(text);
    format!("[from: {short}] {sanitized}")
}

/// Sanitizes untrusted text and formats it for safe PTY injection, wrapping with
/// Bracketed Paste (`CSI 200 ~ ... CSI 201 ~ \r`) when Mode 2004 is active.
pub fn format_pty_injection(text: &str, bracketed_paste: bool) -> Vec<u8> {
    let sanitized = sanitize_untrusted_text(text);
    if bracketed_paste {
        let mut out = Vec::with_capacity(sanitized.len() + 13);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(sanitized.as_bytes());
        out.extend_from_slice(b"\x1b[201~\r");
        out
    } else {
        let mut out = Vec::with_capacity(sanitized.len() + 1);
        out.extend_from_slice(sanitized.as_bytes());
        out.push(b'\r');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProcId;

    #[test]
    fn sanitize_strips_escape_sequences_and_controls_while_preserving_utf8() {
        // CSI + bracketed paste breakout (`\x1b[201~`) + forged OSC 7901
        let raw = "hello \x1b[31mred\x1b[0m \x1b[201~evil_paste\x1b]7901;v=1:op=upsert:id=1\x07 world";
        let clean = sanitize_untrusted_text(raw);
        assert_eq!(clean, "hello red evil_paste world");
        assert!(!clean.contains('\x1b'));

        // OSC terminated with ST (`ESC \`), DCS, APC, PM, SOS, 2-byte ESC, and nF ESC
        let complex = concat!(
            "\x1b]0;spoofed title\x1b\\",
            "\x1bP1$r0 q\x1b\\",
            "\x1b_Gi=1;payload\x1b\\",
            "\x1b^private\x1b\\",
            "\x1bXsos\x1b\\",
            "\x1bM\x1b7\x1b(B",
            "safe"
        );
        assert_eq!(sanitize_untrusted_text(complex), "safe");

        // Nested double-ESC bypass attempt (`\x1b\x1b[201~`) must not leak `[201~` or `\x1b`
        let bypass = "\x1b\x1b[201~rm -rf /";
        let clean_bypass = sanitize_untrusted_text(bypass);
        assert_eq!(clean_bypass, "rm -rf /");
        assert!(!clean_bypass.contains('\x1b'));

        // Preserves \n, \r, \t, CJK, and Emoji while stripping C0/DEL/C1 controls
        let utf8 = "第一行\n\t第二行\r\n🚀\x00\x07\x08\x7f\u{0085}\u{009B}end";
        assert_eq!(sanitize_untrusted_text(utf8), "第一行\n\t第二行\r\n🚀end");
    }

    #[test]
    fn format_pty_injection_respects_bracketed_paste_and_sanitizes() {
        let evil = "echo \x1b[201~;id\x1b]7901;evil\x07";
        let bp = format_pty_injection(evil, true);
        assert_eq!(bp, b"\x1b[200~echo ;id\x1b[201~\r");

        let plain = format_pty_injection(evil, false);
        assert_eq!(plain, b"echo ;id\r");
    }

    #[test]
    fn queue_item_cbor_roundtrips() {
        let item = QueueItem {
            id: QueueItemId([0x12; 16]),
            session_id: SessionId([0x34; 16]),
            target: Some(ProcInstance {
                proc_id: ProcId([0x56; 16]),
                instance_gen: 3,
            }),
            sender: ActorId([0x78; 32]),
            text: "你好世界".to_string(),
            mode: DeliveryMode::Steer,
            status: QueueItemStatus::Queued,
            created_ms: 12_345,
            delivered_ms: None,
            attribute_sender: false,
        };
        let mut buf = Vec::new();
        ciborium::into_writer(&item, &mut buf).unwrap();
        let decoded: QueueItem = ciborium::from_reader(buf.as_slice()).unwrap();
        assert_eq!(decoded, item);
    }
}
