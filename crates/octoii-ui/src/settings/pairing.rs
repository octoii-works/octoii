use std::{borrow::Cow, fmt};

use octara::{model::paint::IconShape, prelude::*};
use qrcodegen::{QrCode, QrCodeEcc};

use super::secondary;

/// A transient pairing presentation for a trusted host security surface.
/// Only the encoded modules and optional verified six-digit SAS are retained.
#[derive(Clone)]
pub struct PairingCard {
    qr: QrCode,
    sas: Option<[u8; 6]>,
    expires_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairingCardError {
    InvalidPayload,
    InvalidCode,
}

impl fmt::Display for PairingCardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidPayload => "The pairing invitation cannot be encoded.",
            Self::InvalidCode => "The pairing verification code must contain six digits.",
        })
    }
}

impl std::error::Error for PairingCardError {}

impl PairingCard {
    pub fn from_payload(
        payload: &str,
        sas: Option<&str>,
        expires_at_ms: u64,
    ) -> Result<Self, PairingCardError> {
        let sas = sas
            .map(|sas| {
                let digits: [u8; 6] = sas
                    .as_bytes()
                    .try_into()
                    .map_err(|_| PairingCardError::InvalidCode)?;
                if !digits.iter().all(u8::is_ascii_digit) {
                    return Err(PairingCardError::InvalidCode);
                }
                Ok(digits)
            })
            .transpose()?;
        if payload.is_empty() {
            return Err(PairingCardError::InvalidPayload);
        }
        // Native pairing packets use case-insensitive hex. The QR alphanumeric
        // mode keeps longer peer responses scannable without changing the packet.
        let payload = if payload.len().is_multiple_of(2)
            && payload.bytes().all(|ch| ch.is_ascii_hexdigit())
        {
            Cow::Owned(payload.to_ascii_uppercase())
        } else {
            Cow::Borrowed(payload)
        };
        let qr = QrCode::encode_text(&payload, QrCodeEcc::Medium)
            .or_else(|_| QrCode::encode_text(&payload, QrCodeEcc::Low))
            .map_err(|_| PairingCardError::InvalidPayload)?;
        Ok(Self {
            qr,
            sas,
            expires_at_ms,
        })
    }

    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_ms
    }

    /// The host removes this view on timeout, cancellation, or exchange completion.
    #[ui]
    pub fn view(&self) -> El {
        let size = self.qr.size();
        // QR readers expect a clear four-module quiet zone on every edge.
        let extent = size + 8;
        let view_size = (240 / extent).max(2) * extent;
        let mut path = Path::new();
        for y in 0..size {
            for x in 0..size {
                if self.qr.get_module(x, y) {
                    let (x, y) = ((x + 4) as f32, (y + 4) as f32);
                    path = path
                        .move_to(Point::new(x, y))
                        .line_to(Point::new(x + 1., y))
                        .line_to(Point::new(x + 1., y + 1.))
                        .line_to(Point::new(x, y + 1.))
                        .close();
                }
            }
        }
        let qr = octara::icon(Icon::new(
            "octoii-device-pairing",
            Rect::new(0., 0., extent as f32, extent as f32),
            [IconShape {
                path,
                style: PathStyle::Fill(FillRule::NonZero),
            }],
        ))
        .foreground(Color::BLACK)
        .background(Color::WHITE)
        .size(view_size)
        .shrink(0.)
        .semantic_role(SemanticRole::Media)
        .label("One-time device pairing QR code")
        .test_id("settings-pairing-qr");
        let code = self.sas.map(|digits| {
            let code = String::from_utf8_lossy(&digits);
            text(format!("{} {}", &code[..3], &code[3..]))
                .font(Font::Title2)
                .style(StyleProp::TabularNums(true))
                .test_id("settings-pairing-sas")
                .select_none()
        });
        vstack()
            .sensitive()
            .test_id("settings-pairing")
            .spacing(12)
            .align(Align::Start)
            .child(secondary(
                "Scan this one-time QR code with the device you want to pair.",
            ))
            .child(qr)
            .child(code)
            .child(secondary(if self.sas.is_some() {
                "Compare all six digits on both devices before approving."
            } else {
                "After scanning, wait for the six-digit code on both devices."
            }))
    }
}
