use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::FutureExt as _;
use octoii_tunnel::{FrameError, FramedStream, PeerAddr, RecvStream, SendStream, Session, Tunnel};
use siphon_sandbox::remote::{
    MAX_REMOTE_DATA_LEN, MAX_REMOTE_FRAME_LEN, RemoteError, RemoteFrame, RemoteOutput,
    RemoteRequest, RemoteResponse,
};
use siphon_sandbox::{
    ChildProcess, CommandSpec, Executor, GrepMatch, ProcessExit, ProcessIdentity, PtyControl,
    PtyProcess, PtyReader, PtySize, Result, SandboxError,
};
use tokio::runtime::Handle;
use tokio::sync::Mutex;

pub const SYNC_ALPN: &[u8] = b"octoii/sync/v2";
pub const EXEC_ALPN: &[u8] = b"octoii/exec/v1";

pub use crate::peer_sync::RosterAuthorizer;

const IO_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_WORKSPACE_ID_LEN: usize = 128;
pub const HANDSHAKE_ID: u64 = 0;
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub fn validate_workspace_id(bytes: &[u8]) -> Result<&str> {
    if bytes.len() > MAX_WORKSPACE_ID_LEN {
        return Err(SandboxError::Overflow);
    }
    if bytes.is_empty() {
        return Err(SandboxError::Invalid("empty RemoteExec workspace ID"));
    }
    std::str::from_utf8(bytes)
        .map_err(|_| SandboxError::Invalid("RemoteExec workspace ID must be UTF-8"))
}

pub fn framed(send: SendStream, recv: RecvStream) -> Result<FramedStream> {
    FramedStream::with_max_frame_len(send, recv, MAX_REMOTE_FRAME_LEN).map_err(frame_error)
}

pub fn frame_error(error: FrameError) -> SandboxError {
    match error {
        FrameError::Limit(_) | FrameError::TooLarge { .. } => SandboxError::Overflow,
        _ => io::Error::other(error).into(),
    }
}

pub async fn read_frame(stream: &mut FramedStream) -> Result<Option<RemoteFrame>> {
    stream
        .recv()
        .await
        .map_err(frame_error)?
        .map(|frame| RemoteFrame::decode(frame.into_bytes()))
        .transpose()
}

pub async fn io_timeout<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(IO_TIMEOUT, operation)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "RemoteExec I/O timed out"))?
}

async fn read_response(stream: &mut FramedStream, expected_id: u64) -> Result<RemoteResponse> {
    match read_frame(stream).await? {
        Some(RemoteFrame::Response { id, response }) if id == expected_id => Ok(response),
        _ => Err(SandboxError::Invalid(
            "missing or mismatched RemoteExec response",
        )),
    }
}

fn into_response(response: RemoteResponse) -> Result<RemoteResponse> {
    match response {
        RemoteResponse::Error(error) => Err(sandbox_error(error)),
        response => Ok(response),
    }
}

fn sandbox_error(error: RemoteError) -> SandboxError {
    match error {
        RemoteError::Io { message, .. } => SandboxError::Io(io::Error::other(message)),
        RemoteError::Denied(path) => SandboxError::Denied(path),
        RemoteError::Invalid(message) => {
            io::Error::new(io::ErrorKind::InvalidInput, message).into()
        }
        RemoteError::Unsupported(message) => {
            io::Error::new(io::ErrorKind::Unsupported, message).into()
        }
        RemoteError::ProcessChanged => SandboxError::ProcessChanged,
        RemoteError::Overflow => SandboxError::Overflow,
        RemoteError::Unauthorized => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "remote operation is unauthorized",
        )
        .into(),
        RemoteError::Fenced => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "remote authority no longer holds the lease",
        )
        .into(),
        RemoteError::IdentityConflict => io::Error::new(
            io::ErrorKind::AlreadyExists,
            "remote effect identity conflicts with a previous operation",
        )
        .into(),
        RemoteError::UnknownEffect => {
            io::Error::new(io::ErrorKind::NotFound, "remote effect is unavailable").into()
        }
        RemoteError::Capacity => {
            io::Error::new(io::ErrorKind::WouldBlock, "remote execution is at capacity").into()
        }
    }
}

struct Client {
    stream: FramedStream,
    id: u64,
}

/// An authenticated remote workspace that implements Siphon's Executor API.
///
/// The synchronous child and PTY handles use the connection's Tokio runtime.
/// Call their I/O and process control methods on blocking threads.
#[derive(Clone)]
pub struct RemoteExecutor {
    session: Session,
    runtime: Handle,
    client: Arc<Mutex<Option<Client>>>,
}

impl RemoteExecutor {
    /// Whether the session and workspace stream can still attempt a request.
    pub fn is_connected(&self) -> bool {
        self.session.closed().now_or_never().is_none()
            && self
                .client
                .try_lock()
                .map_or(true, |client| client.is_some())
    }

    /// The authenticated tunnel session, including live path telemetry.
    pub fn session(&self) -> &Session {
        &self.session
    }

    pub async fn connect_tunnel(
        tunnel: &Tunnel,
        target: PeerAddr,
        workspace_id: &str,
    ) -> Result<Self> {
        validate_workspace_id(workspace_id.as_bytes())?;
        io_timeout(async {
            let session = Box::pin(tunnel.connect(target, EXEC_ALPN))
                .await
                .map_err(io::Error::other)?;
            let (send, recv) = session.open_bi().await.map_err(io::Error::other)?;
            let mut stream = framed(send, recv)?;
            stream
                .send(Bytes::copy_from_slice(workspace_id.as_bytes()))
                .await
                .map_err(frame_error)?;
            let response = into_response(read_response(&mut stream, HANDSHAKE_ID).await?)?;
            expected(matches!(response, RemoteResponse::Ack).then_some(()))?;
            Ok(Self {
                session,
                runtime: Handle::current(),
                client: Arc::new(Mutex::new(Some(Client {
                    stream,
                    id: HANDSHAKE_ID,
                }))),
            })
        })
        .await
    }

    async fn request(&self, request: RemoteRequest) -> Result<RemoteResponse> {
        let mut slot = self.client.lock().await;
        let id = slot
            .as_ref()
            .ok_or(SandboxError::Invalid("RemoteExec connection closed"))?
            .id
            .checked_add(1)
            .ok_or(SandboxError::Overflow)?;
        let wire = RemoteFrame::Request { id, request }.encode()?;

        // An interrupted exchange may already have caused a side effect.
        // Drop its stream on error or cancellation to prevent replay.
        let mut client = slot.take().expect("client checked before encoding");
        let response = io_timeout(async {
            client.stream.send(wire).await.map_err(frame_error)?;
            read_response(&mut client.stream, id).await
        })
        .await?;
        client.id = id;
        *slot = Some(client);
        into_response(response)
    }

    async fn start_process(&self, request: RemoteRequest) -> Result<RemoteChild> {
        match self.request(request).await? {
            RemoteResponse::Started(process) => Ok(RemoteChild::new(self.clone(), process)),
            _ => expected(None),
        }
    }

    fn request_blocking(&self, request: RemoteRequest) -> Result<RemoteResponse> {
        self.runtime.block_on(self.request(request))
    }
}

fn expected<T>(value: Option<T>) -> Result<T> {
    value.ok_or(SandboxError::Invalid("unexpected RemoteExec response"))
}

impl Executor for RemoteExecutor {
    type Process = RemoteChild;
    type PtyReader = RemotePtyReader;
    type PtyControl = RemotePty;

    async fn spawn_cmd(&self, command: CommandSpec) -> Result<Self::Process> {
        self.start_process(RemoteRequest::SpawnCmd(command)).await
    }

    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Self::PtyReader, Self::PtyControl>> {
        let child = self
            .start_process(RemoteRequest::OpenPty { command, size })
            .await?;
        let reader = RemotePtyReader {
            executor: self.clone(),
            id: child.id,
        };
        Ok(PtyProcess::new(reader, RemotePty(child)))
    }

    async fn read_file(&self, path: &Path) -> Result<Bytes> {
        match self
            .request(RemoteRequest::ReadFile(path.to_path_buf()))
            .await?
        {
            RemoteResponse::File(bytes) => Ok(bytes),
            _ => expected(None),
        }
    }

    async fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let response = self
            .request(RemoteRequest::WriteFile {
                path: path.to_path_buf(),
                bytes: Bytes::copy_from_slice(bytes),
            })
            .await?;
        expected(matches!(response, RemoteResponse::Ack).then_some(()))
    }

    async fn glob(&self, root: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        match self
            .request(RemoteRequest::Glob {
                root: root.to_path_buf(),
                pattern: pattern.into(),
            })
            .await?
        {
            RemoteResponse::Paths(paths) => Ok(paths),
            _ => expected(None),
        }
    }

    async fn grep(&self, root: &Path, needle: &[u8]) -> Result<Vec<GrepMatch>> {
        match self
            .request(RemoteRequest::Grep {
                root: root.to_path_buf(),
                needle: Bytes::copy_from_slice(needle),
            })
            .await?
        {
            RemoteResponse::Matches(matches) => Ok(matches),
            _ => expected(None),
        }
    }
}

pub struct RemoteChild {
    executor: RemoteExecutor,
    id: ProcessIdentity,
    exit: Option<ProcessExit>,
}

impl RemoteChild {
    fn new(executor: RemoteExecutor, id: ProcessIdentity) -> Self {
        Self {
            executor,
            id,
            exit: None,
        }
    }
}

impl Drop for RemoteChild {
    fn drop(&mut self) {
        if self.exit.is_some() {
            return;
        }
        let executor = self.executor.clone();
        let id = self.id;
        self.executor.runtime.spawn(async move {
            let _ = executor.request(RemoteRequest::Terminate(id)).await;
        });
    }
}

impl ChildProcess for RemoteChild {
    fn identity(&self) -> ProcessIdentity {
        self.id
    }

    fn try_wait(&mut self) -> Result<Option<ProcessExit>> {
        if self.exit.is_none() {
            match self
                .executor
                .request_blocking(RemoteRequest::TryWait(self.id))?
            {
                RemoteResponse::Exit(exit) => self.exit = Some(exit),
                RemoteResponse::Running => {}
                _ => return expected(None),
            }
        }
        Ok(self.exit)
    }

    fn wait(&mut self) -> Result<ProcessExit> {
        loop {
            if let Some(exit) = self.try_wait()? {
                return Ok(exit);
            }
            std::thread::sleep(PROCESS_POLL_INTERVAL);
        }
    }

    fn terminate(&mut self) -> Result<()> {
        let response = self
            .executor
            .request_blocking(RemoteRequest::Terminate(self.id))?;
        expected(matches!(response, RemoteResponse::Ack).then_some(()))
    }
}

pub struct RemotePty(RemoteChild);

impl ChildProcess for RemotePty {
    fn identity(&self) -> ProcessIdentity {
        self.0.identity()
    }

    fn try_wait(&mut self) -> Result<Option<ProcessExit>> {
        self.0.try_wait()
    }

    fn wait(&mut self) -> Result<ProcessExit> {
        self.0.wait()
    }

    fn terminate(&mut self) -> Result<()> {
        self.0.terminate()
    }
}

pub struct RemotePtyReader {
    executor: RemoteExecutor,
    id: ProcessIdentity,
}

impl Read for RemotePtyReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let max_bytes = output.len().min(MAX_REMOTE_DATA_LEN);
        let response = self
            .executor
            .request_blocking(RemoteRequest::ReadOutput {
                process: self.id,
                stream: RemoteOutput::Pty,
                max_bytes: max_bytes as u32,
            })
            .map_err(io::Error::other)?;
        match response {
            RemoteResponse::Output(bytes) if bytes.len() <= max_bytes => {
                output[..bytes.len()].copy_from_slice(&bytes);
                Ok(bytes.len())
            }
            RemoteResponse::Running => Err(io::ErrorKind::WouldBlock.into()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid RemoteExec PTY output",
            )),
        }
    }
}

impl PtyReader for RemotePtyReader {
    fn read_timeout(&mut self, output: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match self.read(output) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                }
                result => return result,
            }
        }
    }
}

impl Write for RemotePty {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        if input.is_empty() {
            return Ok(0);
        }
        // Allow space for the process handle and length fields.
        let input = &input[..input.len().min(MAX_REMOTE_DATA_LEN - 12)];
        let response = self
            .0
            .executor
            .request_blocking(RemoteRequest::WriteInput {
                process: self.identity(),
                bytes: Bytes::copy_from_slice(input),
            })
            .map_err(io::Error::other)?;
        match response {
            RemoteResponse::InputWritten(count) if count as usize <= input.len() => {
                Ok(count as usize)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid RemoteExec input count",
            )),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let response = self
            .0
            .executor
            .request_blocking(RemoteRequest::FlushInput(self.identity()))
            .map_err(io::Error::other)?;
        expected(matches!(response, RemoteResponse::Ack).then_some(())).map_err(io::Error::other)
    }
}

impl PtyControl for RemotePty {
    fn resize(&mut self, size: PtySize) -> Result<()> {
        let response = self.0.executor.request_blocking(RemoteRequest::Resize {
            process: self.identity(),
            size,
        })?;
        expected(matches!(response, RemoteResponse::Ack).then_some(()))
    }
}
