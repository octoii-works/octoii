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
