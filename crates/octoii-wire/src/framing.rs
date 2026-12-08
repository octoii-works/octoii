//! Bounded frames shared by the proc and display sockets.
use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, ErrorKind};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

const MAX_FRAME_LEN: u32 = 16 * 1024 * 1024;

/// Read a bounded frame consisting of a big-endian length and a postcard payload.
pub async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let length = reader.read_u32().await?;
    if length == 0 || length > MAX_FRAME_LEN {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid IPC frame length",
        ));
    }
    let mut bytes = Zeroizing::new(vec![0; length as usize]);
    reader.read_exact(&mut bytes).await?;
    let (value, remaining) = postcard::take_from_bytes(&bytes)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    if !remaining.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "trailing data in IPC frame",
        ));
    }
    Ok(value)
}

pub async fn write_frame<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &T,
) -> io::Result<()> {
    let bytes = Zeroizing::new(
        postcard::to_allocvec(value)
            .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?,
    );
    let length = u32::try_from(bytes.len())
        .ok()
        .filter(|length| (1..=MAX_FRAME_LEN).contains(length))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid IPC frame length"))?;
    writer.write_u32(length).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use super::*;

    fn ready<T>(future: impl Future<Output = T>) -> T {
        let Poll::Ready(value) = pin!(future).poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("in-memory frame must be ready");
        };
        value
    }

    #[test]
    fn frame_uses_the_exact_length_and_postcard_wire_bytes() {
        let mut output = Vec::new();
        ready(write_frame(&mut output, &300_u16)).unwrap();
        assert_eq!(output, [0, 0, 0, 2, 0xac, 0x02]);
        assert_eq!(
            ready(read_frame::<u16>(&mut output.as_slice())).unwrap(),
            300
        );
    }

    #[test]
    fn frame_rejects_excessive_length_and_trailing_bytes() {
        let oversized = (MAX_FRAME_LEN + 1).to_be_bytes();
        let mut input = oversized.as_slice();
        assert_eq!(
            ready(read_frame::<u16>(&mut input)).unwrap_err().kind(),
            ErrorKind::InvalidData,
        );
        let mut trailing = [0, 0, 0, 3, 0xac, 0x02, 0].as_slice();
        assert_eq!(
            ready(read_frame::<u16>(&mut trailing)).unwrap_err().kind(),
            ErrorKind::InvalidData,
        );
    }
}
