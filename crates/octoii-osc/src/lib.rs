//! Pure-Rust implementation of RFC-0000 and RFC-0001 open terminal protocols,
//! HMAC-SHA256 verification, and 4-bucket headless PTY stream filtering.

#![forbid(unsafe_code)]

pub mod filter;
pub mod open_osc;
pub mod osc7900;
pub mod osc7901;

use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};
use base64::engine::DecodePaddingMode;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use thiserror::Error;

/// Hard maximum size (16 KiB) for any single OSC frame or payload.
pub const MAX_OSC_FRAME_BYTES: usize = 16 * 1024;

type HmacSha256 = Hmac<Sha256>;

const URL_SAFE_INDIFFERENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

const STANDARD_INDIFFERENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Unified error type for OSC frame parsing, encoding, and HMAC verification.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OscError {
    #[error("OSC frame exceeds maximum allowed size of {MAX_OSC_FRAME_BYTES} bytes")]
    FrameTooLarge,

    #[error("invalid OSC frame framing or terminator")]
    InvalidFraming,

    #[error("unexpected OSC protocol number: expected {expected}, got {actual}")]
    UnexpectedProtocol { expected: u16, actual: u16 },

    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(String),

    #[error("invalid key=value syntax: {0}")]
    InvalidSyntax(&'static str),

    #[error("duplicate key in payload: {0}")]
    DuplicateKey(String),

    #[error("missing required field: {0}")]
    MissingField(&'static str),

    #[error("invalid field value for `{field}`: {reason}")]
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },

    #[error("invalid base64 encoding in field `{0}`")]
    InvalidBase64(&'static str),

    #[error("invalid UTF-8 in decoded field `{0}`")]
    InvalidUtf8(&'static str),

    #[error("missing HMAC signature")]
    MissingMac,

    #[error("invalid HMAC format")]
    InvalidMacFormat,

    #[error("HMAC verification failed")]
    MacMismatch,

    #[error("region nesting depth exceeds limit of {0}")]
    RegionDepthExceeded(usize),
}

/// Validates an RFC-0001 ABNF key: `[a-z][a-z0-9_]{0,15}`.
pub(crate) fn is_valid_rfc_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 16 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Validates an RFC-0001 ABNF value: `1*(VCHAR_NO_COLON)`, i.e. `0x21..=0x7E` excluding `':'`.
pub(crate) fn is_valid_rfc_value(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes
            .iter()
            .all(|&b| (0x21..=0x7E).contains(&b) && b != b':')
}

/// Validates an ASCII identifier without control chars, whitespace, or delimiters.
pub(crate) fn is_valid_ascii_id(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/')
        })
}

/// Splits an RFC-0001 colon-delimited payload into validated `(key, value)` pairs,
/// rejecting empty pairs, invalid ABNF tokens, and duplicate keys.
pub(crate) fn parse_rfc_pairs(payload: &str) -> Result<Vec<(&str, &str)>, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    if payload.is_empty() {
        return Err(OscError::InvalidSyntax("empty payload"));
    }
    let mut pairs = Vec::new();
    for raw_pair in payload.split(':') {
        if raw_pair.is_empty() {
            return Err(OscError::InvalidSyntax("empty key=value pair"));
        }
        let Some((key, value)) = raw_pair.split_once('=') else {
            return Err(OscError::InvalidSyntax("missing '=' in pair"));
        };
        if !is_valid_rfc_key(key) {
            return Err(OscError::InvalidSyntax("invalid key syntax"));
        }
        if !is_valid_rfc_value(value) {
            return Err(OscError::InvalidSyntax("invalid value syntax"));
        }
        if pairs.iter().any(|(existing, _)| *existing == key) {
            return Err(OscError::DuplicateKey(key.to_string()));
        }
        pairs.push((key, value));
    }
    Ok(pairs)
}

/// Unwraps a complete OSC frame `ESC ] <num> ; <payload> (ESC \ | BEL)` and validates protocol number.
pub(crate) fn unwrap_osc_frame(frame: &[u8], expected_num: u16) -> Result<&str, OscError> {
    if frame.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    let after_prefix = frame
        .strip_prefix(b"\x1b]")
        .ok_or(OscError::InvalidFraming)?;
    let body = if let Some(b) = after_prefix.strip_suffix(b"\x1b\\") {
        b
    } else if let Some(b) = after_prefix.strip_suffix(b"\x07") {
        b
    } else {
        return Err(OscError::InvalidFraming);
    };
    let body_str = std::str::from_utf8(body).map_err(|_| OscError::InvalidFraming)?;
    let (num_str, payload) = body_str
        .split_once(';')
        .ok_or(OscError::InvalidFraming)?;
    let actual: u16 = num_str.parse().map_err(|_| OscError::InvalidFraming)?;
    if actual != expected_num {
        return Err(OscError::UnexpectedProtocol {
            expected: expected_num,
            actual,
        });
    }
    Ok(payload)
}

/// Wraps an OSC payload into canonical `ESC ] <num> ; <payload> ESC \`.
pub(crate) fn wrap_osc_frame(osc_num: u16, payload: &str) -> Result<String, OscError> {
    let frame = format!("\x1b]{osc_num};{payload}\x1b\\");
    if frame.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    Ok(frame)
}

pub(crate) fn encode_b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn decode_b64url_bytes(encoded: &str, field: &'static str) -> Result<Vec<u8>, OscError> {
    URL_SAFE_INDIFFERENT
        .decode(encoded.as_bytes())
        .map_err(|_| OscError::InvalidBase64(field))
}

pub(crate) fn decode_b64url_utf8(encoded: &str, field: &'static str) -> Result<String, OscError> {
    let bytes = decode_b64url_bytes(encoded, field)?;
    String::from_utf8(bytes).map_err(|_| OscError::InvalidUtf8(field))
}

/// Decodes either standard Base64 or Base64url (with optional padding) into UTF-8.
pub(crate) fn decode_any_b64_utf8(encoded: &str, field: &'static str) -> Result<String, OscError> {
    let bytes = STANDARD_INDIFFERENT
        .decode(encoded.as_bytes())
        .or_else(|_| URL_SAFE_INDIFFERENT.decode(encoded.as_bytes()))
        .map_err(|_| OscError::InvalidBase64(field))?;
    String::from_utf8(bytes).map_err(|_| OscError::InvalidUtf8(field))
}

/// Computes lowercase hex HMAC-SHA256 with domain prefix.
pub(crate) fn compute_hmac_sha256_hex(token: &[u8], domain: &[u8], prefix: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(token).expect("HMAC-SHA256 accepts keys of any length");
    mac.update(domain);
    mac.update(prefix);
    hex::encode(mac.finalize().into_bytes())
}

/// Constant-time verification of a 64-char lowercase hex HMAC-SHA256 tag.
pub(crate) fn verify_hmac_sha256_hex(
    token: &[u8],
    domain: &[u8],
    prefix: &[u8],
    mac_hex: &str,
) -> Result<(), OscError> {
    if mac_hex.len() != 64 || !mac_hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(OscError::InvalidMacFormat);
    }
    let expected_bytes = hex::decode(mac_hex).map_err(|_| OscError::InvalidMacFormat)?;
    let mut mac =
        HmacSha256::new_from_slice(token).expect("HMAC-SHA256 accepts keys of any length");
    mac.update(domain);
    mac.update(prefix);
    let computed = mac.finalize().into_bytes();
    if computed.as_slice().ct_eq(&expected_bytes).into() {
        Ok(())
    } else {
        Err(OscError::MacMismatch)
    }
}
