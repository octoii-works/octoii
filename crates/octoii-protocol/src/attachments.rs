//! Attachment limits, safe names, and portable media detection.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum AttachmentError {
    #[error("attachment count exceeds the limit")]
    Count,
    #[error("invalid attachment name")]
    Name,
    #[error("attachment data is empty or exceeds the byte limit")]
    Size,
    #[error("unsupported attachment media type")]
    MediaType,
}

/// Bytes from a confirmed native file selection. The source path stays with the picker.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ComposerAttachment {
    name: String,
    bytes: Vec<u8>,
}

impl ComposerAttachment {
    pub const MAX_COUNT: usize = 8;
    pub const MAX_TOTAL_BYTES: usize = octoii_core::ArtifactPointer::MAX_BYTES;

    pub fn new(name: String, bytes: Vec<u8>) -> Result<Self, AttachmentError> {
        let attachment = Self { name, bytes };
        Self::validate(std::slice::from_ref(&attachment))?;
        Ok(attachment)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn media_type(&self) -> Option<&'static str> {
        let bytes = self.bytes();
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some("image/png")
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            Some("image/jpeg")
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some("image/gif")
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some("image/webp")
        } else if bytes.starts_with(b"%PDF-") {
            Some("application/pdf")
        } else if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
            Some("text/plain")
        } else {
            None
        }
    }

    pub fn validate(attachments: &[Self]) -> Result<(), AttachmentError> {
        if attachments.len() > Self::MAX_COUNT {
            return Err(AttachmentError::Count);
        }
        let mut size = 0usize;
        for attachment in attachments {
            let name = attachment.name();
            if name.trim().is_empty()
                || name.len() > 255
                || matches!(name, "." | "..")
                || name.contains(['/', '\\'])
                || name.chars().any(char::is_control)
            {
                return Err(AttachmentError::Name);
            }
            size = size.saturating_add(attachment.bytes().len());
            if attachment.bytes().is_empty() || size > Self::MAX_TOTAL_BYTES {
                return Err(AttachmentError::Size);
            }
            if attachment.media_type().is_none() {
                return Err(AttachmentError::MediaType);
            }
        }
        Ok(())
    }

    pub fn into_parts(self) -> (String, Vec<u8>) {
        (self.name, self.bytes)
    }
}

impl fmt::Debug for ComposerAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ComposerAttachment([REDACTED])")
    }
}
