//! Synchronous codec for a big-endian length followed by one Postcard value.

use std::io::{self, ErrorKind, Write};

use serde::{Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

pub const HEADER_LEN: usize = 4;
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Validate the payload length before allocating space for the frame.
pub fn payload_len(header: [u8; HEADER_LEN]) -> io::Result<usize> {
    let len = u32::from_be_bytes(header) as usize;
    if !(1..=MAX_FRAME_LEN).contains(&len) {
        return Err(invalid_length());
    }
    Ok(len)
}

/// Encode one complete, bounded frame. The buffer may contain credentials.
pub fn encode_frame<T: Serialize + ?Sized>(value: &T) -> io::Result<Zeroizing<Vec<u8>>> {
    let writer = FrameWriter(Zeroizing::new(vec![0; HEADER_LEN]));
    let mut frame = postcard::to_io(value, writer).map_err(invalid_data)?.0;
    let len = frame.len() - HEADER_LEN;
    if len == 0 {
        return Err(invalid_length());
    }
    // The bounded writer guarantees this fits the length prefix.
    frame[..HEADER_LEN].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(frame)
}

/// Decode one complete frame and reject bytes past its header length or value.
pub fn decode_frame<T: DeserializeOwned>(frame: &[u8]) -> io::Result<T> {
    let Some((header, payload)) = frame.split_first_chunk::<HEADER_LEN>() else {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "truncated IPC frame header",
        ));
    };
    let expected = payload_len(*header)?;
    if payload.len() < expected {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "truncated IPC frame payload",
        ));
    }
    if payload.len() > expected {
        return Err(trailing());
    }
    let (value, remaining) = postcard::take_from_bytes(payload).map_err(invalid_data)?;
    if !remaining.is_empty() {
        return Err(trailing());
    }
    Ok(value)
}

struct FrameWriter(Zeroizing<Vec<u8>>);

impl Write for FrameWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > HEADER_LEN + MAX_FRAME_LEN - self.0.len() {
            return Err(invalid_length());
        }
        let needed = self.0.len() + bytes.len();
        if needed > self.0.capacity() {
            // The old allocation can already hold a credential. Zeroize it
            // before freeing it, including when the encoder grows the buffer.
            let size = needed
                .max(self.0.capacity() * 2)
                .min(HEADER_LEN + MAX_FRAME_LEN);
            let mut next = Zeroizing::new(Vec::with_capacity(size));
            next.extend_from_slice(&self.0);
            self.0 = next;
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn invalid_data(error: postcard::Error) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, error)
}

fn invalid_length() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid IPC frame length")
}

fn trailing() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "trailing data in IPC frame")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_uses_the_exact_length_and_postcard_wire_bytes() {
        let frame = encode_frame(&300_u16).unwrap();
        assert_eq!(&*frame, &[0, 0, 0, 2, 0xac, 0x02]);
        assert_eq!(decode_frame::<u16>(&frame).unwrap(), 300);
        assert_eq!(
            payload_len((MAX_FRAME_LEN as u32).to_be_bytes()).unwrap(),
            MAX_FRAME_LEN
        );
    }

    #[test]
    fn frame_rejects_empty_excessive_truncated_and_trailing_bytes() {
        let oversized = (MAX_FRAME_LEN as u32 + 1).to_be_bytes();
        for frame in [
            oversized.as_slice(),
            &[0, 0, 0, 0],
            &[0, 0, 0, 3, 0xac, 0x02, 0],
            &[0, 0, 0, 2, 0xac, 0x02, 0],
        ] {
            assert_eq!(
                decode_frame::<u16>(frame).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
        for frame in [[0, 0, 0].as_slice(), &[0, 0, 0, 2, 0xac]] {
            assert_eq!(
                decode_frame::<u16>(frame).unwrap_err().kind(),
                ErrorKind::UnexpectedEof
            );
        }
        assert_eq!(
            encode_frame(&()).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        let excessive = "x".repeat(MAX_FRAME_LEN + 1);
        assert_eq!(
            encode_frame(&excessive).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}
