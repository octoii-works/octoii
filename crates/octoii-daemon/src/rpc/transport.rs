//! Async control socket I/O over the portable length-prefixed framing codec.

use std::io;

use octoii_protocol::framing::{HEADER_LEN, decode_frame, encode_frame, payload_len};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

pub(crate) async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let mut header = [0; HEADER_LEN];
    reader.read_exact(&mut header).await?;
    let len = payload_len(header)?;
    let mut framed = Zeroizing::new(vec![0; HEADER_LEN + len]);
    framed[..HEADER_LEN].copy_from_slice(&header);
    reader.read_exact(&mut framed[HEADER_LEN..]).await?;
    decode_frame(&framed)
}

pub(crate) async fn write_frame<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &T,
) -> io::Result<()> {
    let framed = encode_frame(value)?;
    writer.write_all(&framed).await?;
    writer.flush().await
}
