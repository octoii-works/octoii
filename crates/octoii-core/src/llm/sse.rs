use bytes::BytesMut;
use futures_util::StreamExt;

use super::LlmError;

const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct Decoder {
    pending: BytesMut,
    data: Vec<u8>,
    after_cr: bool,
}

impl Decoder {
    fn feed(
        &mut self,
        mut bytes: &[u8],
        consume: &mut impl FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(), LlmError> {
        while !bytes.is_empty() {
            if std::mem::take(&mut self.after_cr) && bytes[0] == b'\n' {
                bytes = &bytes[1..];
                continue;
            }
            let length = bytes
                .iter()
                .position(|byte| matches!(byte, b'\r' | b'\n'))
                .unwrap_or(bytes.len());
            if self.pending.len() + self.data.len() + length > MAX_EVENT_BYTES {
                return Err(LlmError::Protocol("SSE event exceeds size limit"));
            }
            self.pending.extend_from_slice(&bytes[..length]);
            let Some(&terminator) = bytes.get(length) else {
                return Ok(());
            };
            bytes = &bytes[length + 1..];
            self.after_cr = terminator == b'\r';
            self.line(consume)?;
        }
        Ok(())
    }

    fn line(
        &mut self,
        consume: &mut impl FnMut(&[u8]) -> Result<(), LlmError>,
    ) -> Result<(), LlmError> {
        let line = self.pending.split();
        if line.is_empty() {
            if self.data.pop().is_some() {
                consume(&self.data)?;
                self.data.clear();
            }
        } else if let Some(value) = line.strip_prefix(b"data:") {
            self.data
                .extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
            self.data.push(b'\n');
        }
        Ok(())
    }
}

pub(super) async fn read(
    response: reqwest::Response,
    mut consume: impl FnMut(&[u8]) -> Result<(), LlmError>,
) -> Result<(), LlmError> {
    let mut bytes = response.error_for_status()?.bytes_stream();
    let mut decoder = Decoder::default();
    while let Some(chunk) = bytes.next().await {
        decoder.feed(&chunk?, &mut consume)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_handle_split_unicode_crlf_and_multiline_data() {
        let input = ": heartbeat\r\ndata: {\"text\":\"你好\"}\r\ndata: next\r\n\r\n".as_bytes();
        let mut decoder = Decoder::default();
        let mut values = Vec::new();
        for byte in input {
            decoder
                .feed(std::slice::from_ref(byte), &mut |event| {
                    values.push(String::from_utf8(event.to_vec()).unwrap());
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(values, ["{\"text\":\"你好\"}\nnext"]);
    }
}
