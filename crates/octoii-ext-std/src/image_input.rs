//! Request-only image derivatives follow the selected catalogue model's limits.
use crate::{Error, Result};
use bytes::Bytes;
use octoii_core::llm::InputLimits;
use std::io::Cursor;
pub struct PreparedImage {
    pub bytes: Bytes,
    pub media_type: String,
}
pub async fn prepare_image(bytes: Bytes, limits: InputLimits) -> Result<PreparedImage> {
    tokio::task::spawn_blocking(move || {
        let format = image::guess_format(&bytes).map_err(Error::external)?;
        let mut reader = image::ImageReader::with_format(Cursor::new(bytes.as_ref()), format);
        let (width, height) = reader.into_dimensions().map_err(Error::external)?;
        let side = limits
            .image_side_pixels
            .unwrap_or(u64::from(u32::MAX))
            .min(u64::from(u32::MAX)) as u32;
        let byte_limit = limits.image_bytes.unwrap_or(u64::MAX);
        if side == 0 || byte_limit == 0 {
            return Err(Error::invalid("model image limit is zero"));
        }
        if width <= side && height <= side && bytes.len() as u64 <= byte_limit {
            return Ok(PreparedImage {
                bytes,
                media_type: format.to_mime_type().into(),
            });
        }
        reader = image::ImageReader::with_format(Cursor::new(bytes.as_ref()), format);
        let mut allocation = image::Limits::default();
        allocation.max_alloc = Some(64 * 1024 * 1024);
        reader.limits(allocation);
        let mut image = reader.decode().map_err(Error::external)?.resize(
            side,
            side,
            image::imageops::FilterType::Triangle,
        );
        loop {
            let mut output = Cursor::new(Vec::new());
            image
                .write_to(&mut output, image::ImageFormat::Png)
                .map_err(Error::external)?;
            if output.get_ref().len() as u64 <= byte_limit {
                return Ok(PreparedImage {
                    bytes: output.into_inner().into(),
                    media_type: "image/png".into(),
                });
            }
            if image.width() == 1 && image.height() == 1 {
                return Err(Error::invalid("image cannot fit the model byte limit"));
            }
            image = image.resize(
                (image.width() * 3 / 4).max(1),
                (image.height() * 3 / 4).max(1),
                image::imageops::FilterType::Triangle,
            );
        }
    })
    .await
    .map_err(Error::external)?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn model_input_limits_resize_derivatives_without_changing_frozen_source_bytes() {
        let source = image::DynamicImage::new_rgba8(120, 80);
        let mut encoded = Cursor::new(Vec::new());
        source
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let original = Bytes::from(encoded.into_inner());
        let copy = original.clone();
        let prepared = prepare_image(
            original,
            InputLimits {
                image_side_pixels: Some(30),
                image_bytes: Some(2048),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let dimensions = image::ImageReader::new(Cursor::new(&prepared.bytes))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert_eq!(dimensions, (30, 20));
        assert!(prepared.bytes.len() <= 2048);
        assert_eq!(image::load_from_memory(&copy).unwrap().width(), 120);
    }
}
