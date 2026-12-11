//! RFC-0001 §3: `OSC 7901` Signed Program Message Protocol (`OSC7901_TOKEN` HMAC-SHA256).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    compute_hmac_sha256_hex, decode_b64url_utf8, encode_b64url, is_valid_ascii_id,
    is_valid_rfc_value, parse_rfc_pairs, unwrap_osc_frame, verify_hmac_sha256_hex, wrap_osc_frame,
    OscError, MAX_OSC_FRAME_BYTES,
};

pub const OSC7901_HMAC_DOMAIN: &[u8] = b"osc7901-v1\x00";
pub const MAX_OSC7901_REFS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Osc7901Op {
    #[default]
    Upsert,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Osc7901Ref {
    pub uri: String,
    pub mime: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Osc7901Message {
    pub id: String,
    pub op: Osc7901Op,
    pub to: Option<String>,
    pub body: Option<String>,
    pub body_ref: Option<String>,
    pub refs: Vec<Osc7901Ref>,
}

impl Osc7901Message {
    /// Computes a deterministic SHA-256 hash of message content for idempotent `(id, content_hash)` deduplication.
    pub fn content_hash(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"osc7901-content-v1\x00");
        hash_str(&mut hasher, &self.id);
        hasher.update([match self.op {
            Osc7901Op::Upsert => 1,
            Osc7901Op::Delete => 2,
        }]);
        hash_opt_str(&mut hasher, self.to.as_deref());
        hash_opt_str(&mut hasher, self.body.as_deref());
        hash_opt_str(&mut hasher, self.body_ref.as_deref());
        hasher.update((self.refs.len() as u32).to_be_bytes());
        for r in &self.refs {
            hash_str(&mut hasher, &r.uri);
            hash_opt_str(&mut hasher, r.mime.as_deref());
        }
        hasher.finalize().into()
    }
}

fn hash_str(hasher: &mut Sha256, s: &str) {
    hasher.update((s.len() as u32).to_be_bytes());
    hasher.update(s.as_bytes());
}

fn hash_opt_str(hasher: &mut Sha256, s: Option<&str>) {
    match s {
        Some(v) => {
            hasher.update([1]);
            hash_str(hasher, v);
        }
        None => hasher.update([0]),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DedupeOutcome {
    New,
    Updated,
    Deleted,
    Duplicate,
}

/// Idempotent `(id, content_hash)` deduplication cache per RFC-0001 §3.2.
#[derive(Debug, Clone, Default)]
pub struct Osc7901Deduplicator {
    hashes: BTreeMap<String, [u8; 32]>,
}

impl Osc7901Deduplicator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check_and_record(&mut self, msg: &Osc7901Message) -> DedupeOutcome {
        let hash = msg.content_hash();
        match self.hashes.get(&msg.id) {
            Some(prev) if *prev == hash => DedupeOutcome::Duplicate,
            Some(_) => {
                self.hashes.insert(msg.id.clone(), hash);
                match msg.op {
                    Osc7901Op::Upsert => DedupeOutcome::Updated,
                    Osc7901Op::Delete => DedupeOutcome::Deleted,
                }
            }
            None => {
                self.hashes.insert(msg.id.clone(), hash);
                match msg.op {
                    Osc7901Op::Upsert => DedupeOutcome::New,
                    Osc7901Op::Delete => DedupeOutcome::Deleted,
                }
            }
        }
    }

    pub fn get_hash(&self, id: &str) -> Option<&[u8; 32]> {
        self.hashes.get(id)
    }
}

/// Computes the canonical RFC-0001 §3.2 lowercase hex HMAC-SHA256 tag over `payload_before_colon_mac`.
pub fn compute_mac(token: &[u8], payload_before_colon_mac: &[u8]) -> Result<String, OscError> {
    if token.is_empty() {
        return Err(OscError::MissingField("token"));
    }
    Ok(compute_hmac_sha256_hex(
        token,
        OSC7901_HMAC_DOMAIN,
        payload_before_colon_mac,
    ))
}

/// Parses and verifies a complete `OSC 7901` frame (`ESC ] 7901 ; <payload> (ESC \ | BEL)`).
pub fn parse_osc7901_frame_signed(
    frame: &[u8],
    token: &[u8],
) -> Result<Osc7901Message, OscError> {
    let payload = unwrap_osc_frame(frame, 7901)?;
    parse_osc7901_signed(payload, token)
}

/// Parses and constant-time HMAC-SHA256 verifies an `OSC 7901` payload.
pub fn parse_osc7901_signed(payload: &str, token: &[u8]) -> Result<Osc7901Message, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    if token.is_empty() {
        return Err(OscError::MissingField("token"));
    }
    let Some((prefix, mac_hex)) = payload.rsplit_once(":mac=") else {
        // Distinguish between standalone `mac=...` without id vs completely missing mac.
        if payload.starts_with("mac=") {
            return Err(OscError::MissingField("id"));
        }
        return Err(OscError::MissingMac);
    };
    verify_hmac_sha256_hex(token, OSC7901_HMAC_DOMAIN, prefix.as_bytes(), mac_hex)?;
    let msg = parse_osc7901_fields(prefix)?;
    Ok(msg)
}

/// Parses an `OSC 7901` payload WITHOUT verifying MAC (for Tier 1 inspection only).
/// Returns `(message, has_mac)`. Rejects malformed syntax or malformed `mac` format.
pub fn parse_osc7901_unverified(payload: &str) -> Result<(Osc7901Message, bool), OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    if let Some((prefix, mac_hex)) = payload.rsplit_once(":mac=") {
        if mac_hex.len() != 64 || !mac_hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(OscError::InvalidMacFormat);
        }
        let msg = parse_osc7901_fields(prefix)?;
        Ok((msg, true))
    } else {
        let msg = parse_osc7901_fields(payload)?;
        Ok((msg, false))
    }
}

fn parse_osc7901_fields(prefix: &str) -> Result<Osc7901Message, OscError> {
    let pairs = parse_rfc_pairs(prefix)?;

    let mut id: Option<String> = None;
    let mut op = Osc7901Op::Upsert;
    let mut to: Option<String> = None;
    let mut body: Option<String> = None;
    let mut body_ref: Option<String> = None;
    let mut refs: Vec<Osc7901Ref> = Vec::new();

    for &(key, val) in &pairs {
        match key {
            "mac" => {
                return Err(OscError::DuplicateKey("mac".to_string()));
            }
            "v" => {
                if val != "1" {
                    return Err(OscError::UnsupportedVersion(val.to_string()));
                }
            }
            "id" => {
                if !is_valid_ascii_id(val) {
                    return Err(OscError::InvalidField {
                        field: "id",
                        reason: "must be ASCII identifier",
                    });
                }
                id = Some(val.to_string());
            }
            "op" => {
                op = match val {
                    "upsert" => Osc7901Op::Upsert,
                    "delete" => Osc7901Op::Delete,
                    _ => {
                        return Err(OscError::InvalidField {
                            field: "op",
                            reason: "expected upsert|delete",
                        })
                    }
                };
            }
            "to" => {
                if !is_valid_ascii_id(val) {
                    return Err(OscError::InvalidField {
                        field: "to",
                        reason: "must be ASCII identifier",
                    });
                }
                to = Some(val.to_string());
            }
            "body" => {
                body = Some(decode_b64url_utf8(val, "body")?);
            }
            "body_ref" => {
                body_ref = Some(decode_b64url_utf8(val, "body_ref")?);
            }
            "refs" => {
                for raw_ref in val.split(',') {
                    if refs.len() >= MAX_OSC7901_REFS {
                        return Err(OscError::InvalidField {
                            field: "refs",
                            reason: "exceeds maximum of 8 attachments",
                        });
                    }
                    if raw_ref.is_empty() {
                        return Err(OscError::InvalidField {
                            field: "refs",
                            reason: "empty attachment entry",
                        });
                    }
                    let (uri_b64, mime) = match raw_ref.split_once(';') {
                        Some((u, m)) => {
                            if m.is_empty() || m.contains(';') || !is_valid_rfc_value(m) {
                                return Err(OscError::InvalidField {
                                    field: "refs",
                                    reason: "invalid attachment mime",
                                });
                            }
                            (u, Some(m.to_string()))
                        }
                        None => (raw_ref, None),
                    };
                    let uri = decode_b64url_utf8(uri_b64, "refs.uri")?;
                    if uri.is_empty() {
                        return Err(OscError::InvalidField {
                            field: "refs",
                            reason: "attachment uri cannot be empty",
                        });
                    }
                    refs.push(Osc7901Ref { uri, mime });
                }
            }
            _ => {}
        }
    }

    let id = id.ok_or(OscError::MissingField("id"))?;
    Ok(Osc7901Message {
        id,
        op,
        to,
        body,
        body_ref,
        refs,
    })
}

/// Encodes an `Osc7901Message` payload and appends `:mac=<64_hex_lowercase>`.
pub fn encode_osc7901_signed(msg: &Osc7901Message, token: &[u8]) -> Result<String, OscError> {
    if !is_valid_ascii_id(&msg.id) {
        return Err(OscError::InvalidField {
            field: "id",
            reason: "must be ASCII identifier",
        });
    }
    if msg.refs.len() > MAX_OSC7901_REFS {
        return Err(OscError::InvalidField {
            field: "refs",
            reason: "exceeds maximum of 8 attachments",
        });
    }
    let mut parts = vec![format!("id={}", msg.id)];
    if msg.op == Osc7901Op::Delete {
        parts.push("op=delete".to_string());
    }
    if let Some(to) = &msg.to {
        if !is_valid_ascii_id(to) {
            return Err(OscError::InvalidField {
                field: "to",
                reason: "must be ASCII identifier",
            });
        }
        parts.push(format!("to={to}"));
    }
    if let Some(body) = &msg.body {
        parts.push(format!("body={}", encode_b64url(body.as_bytes())));
    }
    if let Some(body_ref) = &msg.body_ref {
        parts.push(format!("body_ref={}", encode_b64url(body_ref.as_bytes())));
    }
    if !msg.refs.is_empty() {
        let mut encoded_refs = Vec::with_capacity(msg.refs.len());
        for r in &msg.refs {
            if r.uri.is_empty() {
                return Err(OscError::InvalidField {
                    field: "refs",
                    reason: "attachment uri cannot be empty",
                });
            }
            let uri_b64 = encode_b64url(r.uri.as_bytes());
            match &r.mime {
                Some(m) => {
                    if m.is_empty() || m.contains(';') || m.contains(',') || !is_valid_rfc_value(m)
                    {
                        return Err(OscError::InvalidField {
                            field: "refs",
                            reason: "invalid attachment mime",
                        });
                    }
                    encoded_refs.push(format!("{uri_b64};{m}"));
                }
                None => encoded_refs.push(uri_b64),
            }
        }
        parts.push(format!("refs={}", encoded_refs.join(",")));
    }
    let prefix = parts.join(":");
    let mac = compute_mac(token, prefix.as_bytes())?;
    let payload = format!("{prefix}:mac={mac}");
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    Ok(payload)
}

/// Encodes and signs a complete `ESC ] 7901 ; <payload> ESC \` frame.
pub fn encode_osc7901_frame_signed(
    msg: &Osc7901Message,
    token: &[u8],
) -> Result<String, OscError> {
    let payload = encode_osc7901_signed(msg, token)?;
    wrap_osc_frame(7901, &payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TOKEN: &[u8] = b"0123456789abcdef0123456789abcdef";

    #[test]
    fn rfc0001_test_vector_4_signed_message() {
        let frame = b"\x1b]7901;id=m1:to=in_42:body=SGVsbG8gZnJvbSBhZ2VudA:refs=ZmlsZTovLy90bXAvY2hhcnQucG5n;image/png:mac=7efda37a4deecebba3750f3009c75ccea59ea8a336722d3b983bebe15a67d307\x1b\\";
        let msg = parse_osc7901_frame_signed(frame, TEST_TOKEN).unwrap();
        assert_eq!(
            msg,
            Osc7901Message {
                id: "m1".to_string(),
                op: Osc7901Op::Upsert,
                to: Some("in_42".to_string()),
                body: Some("Hello from agent".to_string()),
                body_ref: None,
                refs: vec![Osc7901Ref {
                    uri: "file:///tmp/chart.png".to_string(),
                    mime: Some("image/png".to_string()),
                }],
            }
        );

        // Encoding the same struct produces the exact canonical Test Vector 4 bytes.
        let reencoded = encode_osc7901_frame_signed(&msg, TEST_TOKEN).unwrap();
        assert_eq!(reencoded.as_bytes(), frame);
    }

    #[test]
    fn rejects_single_byte_tampering_anywhere() {
        let payload = "id=m1:to=in_42:body=SGVsbG8gZnJvbSBhZ2VudA:refs=ZmlsZTovLy90bXAvY2hhcnQucG5n;image/png:mac=7efda37a4deecebba3750f3009c75ccea59ea8a336722d3b983bebe15a67d307";
        for i in 0..payload.len() {
            let mut tampered = payload.as_bytes().to_vec();
            tampered[i] = if tampered[i] == b'a' { b'b' } else { b'a' };
            let tampered_str = std::str::from_utf8(&tampered).unwrap();
            assert!(
                parse_osc7901_signed(tampered_str, TEST_TOKEN).is_err(),
                "tampered byte at index {i} was not rejected"
            );
        }
    }

    #[test]
    fn rejects_missing_and_invalid_mac() {
        // Missing mac
        let no_mac = "id=m1:to=in_42:body=SGVsbG8gZnJvbSBhZ2VudA";
        assert_eq!(
            parse_osc7901_signed(no_mac, TEST_TOKEN),
            Err(OscError::MissingMac)
        );

        // Wrong mac (valid 64 lowercase hex, wrong tag)
        let wrong_mac = format!("{no_mac}:mac={}", "0".repeat(64));
        assert_eq!(
            parse_osc7901_signed(&wrong_mac, TEST_TOKEN),
            Err(OscError::MacMismatch)
        );

        // Uppercase hex rejected
        let upper_mac = "id=m1:mac=7EFDA37A4DEECEBBA3750F3009C75CCEA59EA8A336722D3B983BEBE15A67D307";
        assert_eq!(
            parse_osc7901_signed(upper_mac, TEST_TOKEN),
            Err(OscError::InvalidMacFormat)
        );

        // Wrong length mac rejected
        let short_mac = "id=m1:mac=abcd";
        assert_eq!(
            parse_osc7901_signed(short_mac, TEST_TOKEN),
            Err(OscError::InvalidMacFormat)
        );

        // Wrong token rejected
        let valid_payload = "id=m1:to=in_42:body=SGVsbG8gZnJvbSBhZ2VudA:refs=ZmlsZTovLy90bXAvY2hhcnQucG5n;image/png:mac=7efda37a4deecebba3750f3009c75ccea59ea8a336722d3b983bebe15a67d307";
        assert_eq!(
            parse_osc7901_signed(valid_payload, b"wrong-token"),
            Err(OscError::MacMismatch)
        );
    }

    #[test]
    fn supports_delete_op_body_ref_and_multi_refs() {
        let delete_msg = Osc7901Message {
            id: "m_del".to_string(),
            op: Osc7901Op::Delete,
            to: Some("in_42".to_string()),
            body: None,
            body_ref: None,
            refs: vec![],
        };
        let encoded_del = encode_osc7901_frame_signed(&delete_msg, TEST_TOKEN).unwrap();
        let parsed_del = parse_osc7901_frame_signed(encoded_del.as_bytes(), TEST_TOKEN).unwrap();
        assert_eq!(parsed_del, delete_msg);

        let multi = Osc7901Message {
            id: "m_multi".to_string(),
            op: Osc7901Op::Upsert,
            to: None,
            body: Some("**Done**".to_string()),
            body_ref: Some("file:///tmp/full_report.md".to_string()),
            refs: vec![
                Osc7901Ref {
                    uri: "file:///tmp/a.png".to_string(),
                    mime: Some("image/png".to_string()),
                },
                Osc7901Ref {
                    uri: "file:///tmp/b.log".to_string(),
                    mime: Some("text/plain".to_string()),
                },
                Osc7901Ref {
                    uri: "https://example.com/artifact".to_string(),
                    mime: None,
                },
            ],
        };
        let encoded_multi = encode_osc7901_signed(&multi, TEST_TOKEN).unwrap();
        let parsed_multi = parse_osc7901_signed(&encoded_multi, TEST_TOKEN).unwrap();
        assert_eq!(parsed_multi, multi);

        // >8 refs rejected
        let mut too_many = multi.clone();
        too_many.refs = (0..9)
            .map(|i| Osc7901Ref {
                uri: format!("file:///tmp/{i}.txt"),
                mime: None,
            })
            .collect();
        assert!(encode_osc7901_signed(&too_many, TEST_TOKEN).is_err());
    }

    #[test]
    fn deduplicator_tracks_id_and_content_hash() {
        let mut dedupe = Osc7901Deduplicator::new();
        let msg_v1 = Osc7901Message {
            id: "b1".to_string(),
            op: Osc7901Op::Upsert,
            to: None,
            body: Some("Thinking...".to_string()),
            body_ref: None,
            refs: vec![],
        };
        assert_eq!(dedupe.check_and_record(&msg_v1), DedupeOutcome::New);
        assert_eq!(dedupe.check_and_record(&msg_v1), DedupeOutcome::Duplicate);

        let mut msg_v2 = msg_v1.clone();
        msg_v2.body = Some("Finished!".to_string());
        assert_eq!(dedupe.check_and_record(&msg_v2), DedupeOutcome::Updated);
        assert_eq!(dedupe.check_and_record(&msg_v2), DedupeOutcome::Duplicate);

        let del = Osc7901Message {
            id: "b1".to_string(),
            op: Osc7901Op::Delete,
            to: None,
            body: None,
            body_ref: None,
            refs: vec![],
        };
        assert_eq!(dedupe.check_and_record(&del), DedupeOutcome::Deleted);
        assert_eq!(dedupe.check_and_record(&del), DedupeOutcome::Duplicate);
    }
}
