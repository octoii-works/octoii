//! Authenticated client contract for the resident Agent-OS process service.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use octoii_core::proc_kernel::{
    GateError, LiveDelta, ProcInstance, ProcToken, Syscall, SyscallReply, TerminalFrame,
    TranscriptItem,
};
use octoii_storage::StoreError;
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;
use tokio::time::timeout;

use crate::ipc::{read_frame, write_frame};
use crate::profile::{load_host_secret, persist_host_secret};

pub const SOCKET_NAME: &str = "proc.sock";
pub const PROTOCOL_VERSION: u32 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialKey {
    Host,
    Holder(u64),
}

impl CredentialKey {
    fn filename(self) -> String {
        match self {
            Self::Host => "proc-host.v1".into(),
            Self::Holder(generation) => format!("term-holder.{generation}.v1"),
        }
    }
}

/// The profile's host-installed credential store opens this private record.
pub fn load_credential(directory: &Path, key: CredentialKey) -> io::Result<[u8; 32]> {
    load_host_secret(directory, &key.filename())?
        .try_into()
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Agent-OS credential length",
            )
        })
}

/// Publishes a profile reference atomically. The installed store keeps the secret.
pub fn persist_credential(
    directory: &Path,
    key: CredentialKey,
    material: &[u8; 32],
) -> io::Result<()> {
    persist_host_secret(directory, &key.filename(), material)
}

#[derive(Clone, Serialize, Deserialize)]
pub enum ProcCredential {
    Host([u8; 32]),
    Proc(#[serde(with = "proc_bearer")] ProcToken),
}

mod proc_bearer {
    use octoii_core::proc_kernel::ProcToken;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        token: &ProcToken,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        token.with_secret(|bytes| bytes.serialize(serializer))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ProcToken, D::Error> {
        <[u8; 32]>::deserialize(deserializer).map(ProcToken::from_bytes)
    }
}

impl fmt::Debug for ProcCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(_) => f.write_str("Host([REDACTED])"),
            Self::Proc(_) => f.write_str("Proc([REDACTED])"),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub protocol_version: u32,
    pub credential: ProcCredential,
    pub syscall: Syscall,
}

#[derive(Serialize, Deserialize)]
pub enum Frame {
    Reply(Box<Result<SyscallReply, ProcRpcError>>),
    Terminal(TerminalFrame),
    Transcript(TranscriptFrame),
}

impl Frame {
    pub fn reply(result: Result<SyscallReply, ProcRpcError>) -> Self {
        Self::Reply(Box::new(result))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TranscriptFrame {
    Live(LiveDelta),
    Committed {
        seq: u64,
        item: TranscriptItem,
    },
    /// Discard provisional items and reopen after the last committed sequence.
    ResyncRequired,
    /// The verified store could not supply the next part of the committed log.
    ColdGap,
    /// The Proc is terminal and its committed log has been drained.
    Ended,
}

#[derive(Debug, Serialize, Deserialize, thiserror::Error)]
pub enum ProcRpcError {
    #[error("Agent-OS authentication failed")]
    Unauthorized,
    #[error("Agent-OS protocol version is unsupported")]
    UnsupportedProtocol,
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{message}")]
    Host { message: String },
}

#[derive(Debug, thiserror::Error)]
pub enum ProcClientError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Remote(Box<ProcRpcError>),
    #[error("unexpected response from the Agent-OS daemon")]
    InvalidReply,
    #[error("timed out opening the Agent-OS daemon connection")]
    Timeout,
}

#[derive(Clone)]
pub struct ProcClient {
    socket: PathBuf,
    credential: ProcCredential,
}

impl ProcClient {
    pub fn new(socket: PathBuf, credential: ProcCredential) -> Self {
        Self { socket, credential }
    }

    pub async fn call(&self, syscall: Syscall) -> Result<SyscallReply, ProcClientError> {
        let (reply, _) = self.subscribe(syscall).await?;
        Ok(reply)
    }

    /// Starts the reply stream on the same authorized attachment connection.
    /// Commands such as `Wait` define their own duration after admission.
    pub async fn subscribe(
        &self,
        syscall: Syscall,
    ) -> Result<(SyscallReply, ProcFrames), ProcClientError> {
        let initial = async {
            let mut stream = UnixStream::connect(&self.socket).await?;
            write_frame(
                &mut stream,
                &Request {
                    protocol_version: PROTOCOL_VERSION,
                    credential: self.credential.clone(),
                    syscall,
                },
            )
            .await?;
            Ok::<_, io::Error>(stream)
        };
        let mut stream = timeout(CONNECT_TIMEOUT, initial)
            .await
            .map_err(|_| ProcClientError::Timeout)??;
        match read_frame(&mut stream).await? {
            Frame::Reply(reply) => match *reply {
                Ok(reply) => Ok((reply, ProcFrames { stream })),
                Err(error) => Err(ProcClientError::Remote(Box::new(error))),
            },
            Frame::Terminal(_) | Frame::Transcript(_) => Err(ProcClientError::InvalidReply),
        }
    }

    /// Replay the committed log after `after`, then follow the exact Proc instance.
    pub async fn follow_transcript(
        &self,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<TranscriptFrames, ProcClientError> {
        let (reply, frames) = self
            .subscribe(Syscall::FollowTranscript { target, after })
            .await?;
        if reply != SyscallReply::Ack {
            return Err(ProcClientError::InvalidReply);
        }
        Ok(TranscriptFrames {
            stream: frames.stream,
        })
    }
}

pub struct ProcFrames {
    stream: UnixStream,
}

impl ProcFrames {
    pub async fn next_frame(&mut self) -> Result<Option<TerminalFrame>, ProcClientError> {
        match read_frame::<Frame>(&mut self.stream).await {
            Ok(Frame::Terminal(frame)) => Ok(Some(frame)),
            Ok(Frame::Transcript(_)) => Err(ProcClientError::InvalidReply),
            Ok(Frame::Reply(reply)) => match *reply {
                Err(error) => Err(ProcClientError::Remote(Box::new(error))),
                Ok(_) => Err(ProcClientError::InvalidReply),
            },
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

pub struct TranscriptFrames {
    pub(crate) stream: UnixStream,
}

impl TranscriptFrames {
    pub async fn next_frame(&mut self) -> Result<Option<TranscriptFrame>, ProcClientError> {
        match read_frame::<Frame>(&mut self.stream).await {
            Ok(Frame::Transcript(frame)) => Ok(Some(frame)),
            Ok(Frame::Reply(reply)) => match *reply {
                Err(error) => Err(ProcClientError::Remote(Box::new(error))),
                Ok(_) => Err(ProcClientError::InvalidReply),
            },
            Ok(Frame::Terminal(_)) => Err(ProcClientError::InvalidReply),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

/// Ensure the profile's Proc listener is accepting connections.
pub async fn ensure_daemon(directory: &Path, executable: &Path) -> Result<(), ProcClientError> {
    let socket = directory.join(SOCKET_NAME);
    let listening = match UnixStream::connect(&socket).await {
        Ok(_) => true,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            false
        }
        Err(error) => return Err(error.into()),
    };
    if !listening {
        let mut child = std::process::Command::new(executable)
            .arg("--data-dir")
            .arg(directory)
            .arg("daemon")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()?;
        // A native window or short-lived CLI does not own the daemon's lifetime.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    timeout(CONNECT_TIMEOUT, async {
        loop {
            match UnixStream::connect(&socket).await {
                Ok(_) => match load_credential(directory, CredentialKey::Host) {
                    Ok(_) => return Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                },
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) => {}
                Err(error) => return Err(ProcClientError::Io(error)),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| ProcClientError::Timeout)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_diagnostics_are_redacted() {
        let host = ProcCredential::Host([0x7f; 32]);
        assert_eq!(format!("{host:?}"), "Host([REDACTED])");
        let scoped = ProcCredential::Proc(ProcToken::from_bytes([0x62; 32]));
        assert_eq!(format!("{scoped:?}"), "Proc([REDACTED])");
        let encoded = postcard::to_allocvec(&scoped).unwrap();
        let decoded: ProcCredential = postcard::from_bytes(&encoded).unwrap();
        assert!(
            matches!(decoded, ProcCredential::Proc(token) if token == ProcToken::from_bytes([0x62;32]))
        );
    }
}
