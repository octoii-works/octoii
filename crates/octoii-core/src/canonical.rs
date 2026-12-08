//! Stable hash inputs independent of Serde and Rust declaration order.

#[derive(Default)]
pub(crate) struct CanonicalEncoder(Vec<u8>);

impl CanonicalEncoder {
    pub(crate) fn discriminant(&mut self, value: u8) {
        self.0.push(value);
    }

    pub(crate) fn fixed<const N: usize>(&mut self, bytes: &[u8; N]) {
        self.0.extend_from_slice(bytes);
    }

    /// Variable-width fields carry an unsigned 64-bit big-endian size.
    pub(crate) fn len(&mut self, len: usize) {
        self.fixed(&(len as u64).to_be_bytes());
    }

    pub(crate) fn text(&mut self, text: &str) {
        self.len(text.len());
        self.0.extend_from_slice(text.as_bytes());
    }

    pub(crate) fn optional_text(&mut self, text: Option<&str>) {
        match text {
            None => self.discriminant(0),
            Some(text) => {
                self.discriminant(1);
                self.text(text);
            }
        }
    }

    pub(crate) fn text_list(&mut self, items: &[String]) {
        self.len(items.len());
        for item in items {
            self.text(item);
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_count_utf8_bytes_and_optional_fields_distinguish_absence_from_empty() {
        let mut encoder = CanonicalEncoder::default();
        encoder.text("é");
        encoder.optional_text(None);
        encoder.optional_text(Some(""));
        assert_eq!(
            encoder.as_bytes(),
            b"\x00\x00\x00\x00\x00\x00\x00\x02\xc3\xa9\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00"
        );
    }
}
