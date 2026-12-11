//! Zero-buffering sliding-window streaming secret redactor for SSE and chunked HTTP bodies.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use zeroize::{Zeroize, ZeroizeOnDrop};

pub const MIN_REDACT_SECRET_BYTES: usize = 8;
pub const REDACTED_MARKER: &[u8] = b"[REDACTED]";

/// Streaming byte-stream redactor that replaces raw, Base64, and URL-percent-encoded
/// occurrences of protected secrets with `[REDACTED]` without whole-body buffering.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct StreamingRedactor {
    patterns: Vec<Vec<u8>>,
    tail: Vec<u8>,
    #[zeroize(skip)]
    max_pat_len: usize,
}

impl StreamingRedactor {
    /// Builds a `StreamingRedactor` from sensitive plaintext secrets.
    ///
    /// Secrets shorter than 8 bytes are ignored to prevent false positives; for each
    /// retained secret, raw bytes, standard Base64, and URL-percent-encoded variants
    /// are automatically derived.
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let mut patterns: Vec<Vec<u8>> = Vec::new();
        for item in secrets {
            let raw = item.as_ref();
            if raw.len() < MIN_REDACT_SECRET_BYTES {
                continue;
            }
            push_unique(&mut patterns, raw.to_vec());

            let b64 = STANDARD.encode(raw).into_bytes();
            if b64.len() >= MIN_REDACT_SECRET_BYTES {
                push_unique(&mut patterns, b64);
            }

            let pct_upper = percent_encode(raw, true);
            if pct_upper.len() >= MIN_REDACT_SECRET_BYTES {
                push_unique(&mut patterns, pct_upper);
            }
            let pct_lower = percent_encode(raw, false);
            if pct_lower.len() >= MIN_REDACT_SECRET_BYTES {
                push_unique(&mut patterns, pct_lower);
            }
        }

        // Longest patterns first for deterministic longest-match replacement.
        patterns.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let max_pat_len = patterns.iter().map(Vec::len).max().unwrap_or(0);

        Self {
            patterns,
            tail: Vec::new(),
            max_pat_len,
        }
    }

    pub fn max_pattern_len(&self) -> usize {
        self.max_pat_len
    }

    /// Feeds a chunk and immediately returns all safe/redacted prefix bytes.
    ///
    /// At most `max_pattern_len - 1` trailing bytes are held back, and only when the
    /// suffix is an active prefix of a protected pattern.
    pub fn push_chunk(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.patterns.is_empty() {
            return chunk.to_vec();
        }
        self.tail.extend_from_slice(chunk);
        let mut out = Vec::with_capacity(self.tail.len());
        let mut pos = 0;

        while pos < self.tail.len() {
            let rem = &self.tail[pos..];
            let best_full = self
                .patterns
                .iter()
                .find(|pat| rem.starts_with(pat))
                .map(Vec::len);

            if let Some(full_len) = best_full {
                let has_longer_partial = self
                    .patterns
                    .iter()
                    .any(|pat| pat.len() > full_len && pat.starts_with(rem));
                if has_longer_partial {
                    break;
                }
                out.extend_from_slice(REDACTED_MARKER);
                pos += full_len;
            } else {
                let is_partial_prefix = self.patterns.iter().any(|pat| pat.starts_with(rem));
                if is_partial_prefix {
                    break;
                }
                out.push(self.tail[pos]);
                pos += 1;
            }
        }

        if pos > 0 {
            self.tail.drain(..pos);
        }
        out
    }

    /// Flushes and redacts any remaining buffered tail bytes without consuming the redactor.
    pub fn flush(&mut self) -> Vec<u8> {
        if self.tail.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.tail.len());
        let mut pos = 0;
        while pos < self.tail.len() {
            let rem = &self.tail[pos..];
            if let Some(pat) = self.patterns.iter().find(|pat| rem.starts_with(pat)) {
                out.extend_from_slice(REDACTED_MARKER);
                pos += pat.len();
            } else {
                out.push(self.tail[pos]);
                pos += 1;
            }
        }
        self.tail.zeroize();
        out
    }

    /// Flushes and redacts any remaining buffered tail bytes at end-of-stream.
    pub fn finish(mut self) -> Vec<u8> {
        self.flush()
    }
}

fn push_unique(patterns: &mut Vec<Vec<u8>>, candidate: Vec<u8>) {
    if !patterns.iter().any(|existing| existing == &candidate) {
        patterns.push(candidate);
    }
}

fn percent_encode(bytes: &[u8], uppercase: bool) -> Vec<u8> {
    const UPPER: &[u8; 16] = b"0123456789ABCDEF";
    const LOWER: &[u8; 16] = b"0123456789abcdef";
    let hex = if uppercase { UPPER } else { LOWER };
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b);
        } else {
            out.push(b'%');
            out.push(hex[(b >> 4) as usize]);
            out.push(hex[(b & 0x0F) as usize]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_single_byte_split_across_chunk_boundaries() {
        let secret = "sk-proj-supersecret-987654";
        let mut redactor = StreamingRedactor::new([secret]);
        let input = format!("prefix {secret} suffix");

        let mut out = Vec::new();
        for byte in input.as_bytes() {
            out.extend_from_slice(&redactor.push_chunk(std::slice::from_ref(byte)));
        }
        out.extend_from_slice(&redactor.finish());

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "prefix [REDACTED] suffix"
        );
    }

    #[test]
    fn streams_sse_lines_immediately_without_buffering_safe_data() {
        let secret = "sk-live-secret-token-42";
        let mut redactor = StreamingRedactor::new([secret]);

        let evt1 = b"data: {\"delta\":\"hello\"}\n\n";
        let out1 = redactor.push_chunk(evt1);
        assert_eq!(out1, evt1, "safe SSE chunk must flush immediately");

        let evt2_part1 = b"data: {\"echo\":\"sk-live-sec";
        let out2_p1 = redactor.push_chunk(evt2_part1);
        assert_eq!(out2_p1, b"data: {\"echo\":\"");

        let evt2_part2 = b"ret-token-42\"}\n\n";
        let out2_p2 = redactor.push_chunk(evt2_part2);
        assert_eq!(out2_p2, b"[REDACTED]\"}\n\n");
        assert!(redactor.finish().is_empty());
    }

    #[test]
    fn redacts_base64_and_percent_encoded_variants_and_ignores_short_secrets() {
        let secret = "key+1/a=secret99";
        let b64 = STANDARD.encode(secret.as_bytes());
        let pct = "key%2B1%2Fa%3Dsecret99";

        let mut redactor = StreamingRedactor::new([secret, "short"]);
        let input = format!("raw={secret} b64={b64} pct={pct} keep=short");
        let mut out = redactor.push_chunk(input.as_bytes());
        out.extend_from_slice(&redactor.finish());

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "raw=[REDACTED] b64=[REDACTED] pct=[REDACTED] keep=short"
        );
    }

    #[test]
    fn handles_overlapping_prefixes_and_normal_text_without_modification() {
        let mut redactor = StreamingRedactor::new(["abcd1234", "abcd123456"]);

        // Normal text untouched
        let normal = "normal output with abcd123 only and utf8 中文\n";
        let mut out = redactor.push_chunk(normal.as_bytes());
        // Overlapping partial prefix followed by full match
        out.extend_from_slice(&redactor.push_chunk(b"abcd123"));
        out.extend_from_slice(&redactor.push_chunk(b"abcd123456"));
        out.extend_from_slice(&redactor.push_chunk(b"abcd1234"));
        out.extend_from_slice(&redactor.finish());

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "normal output with abcd123 only and utf8 中文\nabcd123[REDACTED][REDACTED]"
        );
    }
}
