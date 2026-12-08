//! Async I/O for the protocol's bounded frame codec.

use std::io;

use octoii_protocol::framing::{HEADER_LEN, decode_frame, encode_frame, payload_len};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

/// Read one frame. Close the stream if the read is cancelled partway through.
pub async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let mut header = [0; HEADER_LEN];
    reader.read_exact(&mut header).await?;
    let mut frame = Zeroizing::new(vec![0; HEADER_LEN + payload_len(header)?]);
    frame[..HEADER_LEN].copy_from_slice(&header);
    reader.read_exact(&mut frame[HEADER_LEN..]).await?;
    decode_frame(&frame)
}

pub async fn write_frame<T: Serialize + ?Sized>(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &T,
) -> io::Result<()> {
    writer.write_all(&encode_frame(value)?).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn consecutive_frames_use_the_synchronous_codec_boundaries() {
        let mut stream = Vec::new();
        write_frame(&mut stream, &300_u16).await.unwrap();
        write_frame(&mut stream, &1_u16).await.unwrap();
        assert_eq!(stream, [0, 0, 0, 2, 0xac, 0x02, 0, 0, 0, 1, 1]);
        let mut received = stream.as_slice();
        assert_eq!(read_frame::<u16>(&mut received).await.unwrap(), 300);
        assert_eq!(read_frame::<u16>(&mut received).await.unwrap(), 1);
        assert!(received.is_empty());
    }
}
