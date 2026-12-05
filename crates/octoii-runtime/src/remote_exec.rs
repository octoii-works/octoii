use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use futures_util::FutureExt as _;
use octoii_sandbox::remote::{
    MAX_OUTPUT_CREDIT, MAX_REMOTE_FRAME_LEN, ManagedLaunch, ProcessOutput, RemoteError,
    RemoteExecClient, RemoteExecTransport,
};
use octoii_tunnel::{FrameError, FramedStream, PeerAddr, RecvStream, SendStream, Session, Tunnel};

mod wire;
use octoii_sandbox::{
    ChildProcess, CommandSpec, Executor, GrepMatch, ProcessExit, ProcessIdentity, PtyControl,
    PtyProcess, PtyReader, PtySize, Result, SandboxError,
};
use tokio::runtime::Handle;
use tokio::sync::Mutex;
pub use wire::{
    ExecFrame, ExecTarget, MAX_PTY_DATA, MAX_TARGET_LEN, MAX_WORKSPACE_ID_LEN, WorkspaceRequest,
    WorkspaceResponse,
};

pub const EXEC_ALPN: &[u8] = b"octoii/exec/v1";

/// Bind the Siphon launch digest to the verified execution checkout.
pub fn checkout_action_digest(generation: [u8; 32], action: [u8; 32]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new_derive_key("octoii/exec/v1/checkout-action");
    hash.update(&generation);
    hash.update(&action);
    *hash.finalize().as_bytes()
}

pub use crate::peer_sync::RosterAuthorizer;

const IO_TIMEOUT: Duration = Duration::from_secs(30);
// Siphon admits up to 16 subscriptions per connection. Leave room for
// encoded metadata on top of their cumulative outstanding credit.
const MAX_PENDING_OUTPUT_BYTES: usize = MAX_OUTPUT_CREDIT as usize * 17;
const MAX_PENDING_OUTPUT_FRAMES: usize = 2048;
pub const HANDSHAKE_ID: u64 = 0;
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub fn framed(send: SendStream, recv: RecvStream) -> Result<FramedStream> {
    FramedStream::with_max_frame_len(send, recv, MAX_REMOTE_FRAME_LEN).map_err(frame_error)
}

pub fn frame_error(error: FrameError) -> SandboxError {
    match error {
        FrameError::Limit(_) | FrameError::TooLarge { .. } => SandboxError::Overflow,
        _ => io::Error::other(error).into(),
    }
}

pub async fn read_frame(stream: &mut FramedStream) -> Result<Option<ExecFrame>> {
    stream
        .recv()
        .await
        .map_err(frame_error)?
        .map(|frame| ExecFrame::decode(frame.into_bytes()))
        .transpose()
}

pub async fn io_timeout<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(IO_TIMEOUT, operation)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "RemoteExec I/O timed out"))?
}

async fn read_response(stream: &mut FramedStream, expected_id: u64) -> Result<WorkspaceResponse> {
    match read_frame(stream).await? {
        Some(ExecFrame::Response { id, response }) if id == expected_id => Ok(response),
        _ => Err(SandboxError::Invalid(
            "missing or mismatched RemoteExec response",
        )),
    }
}

fn into_response(response: WorkspaceResponse) -> Result<WorkspaceResponse> {
    match response {
        WorkspaceResponse::Error(error) => Err(sandbox_error(error)),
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
        RemoteError::Fenced { .. } => io::Error::new(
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
    challenge: [u8; 32],
    generation: [u8; 32],
}

/// An authenticated remote workspace that implements Siphon's Executor API.
///
/// The synchronous child and PTY handles use the connection's Tokio runtime.
/// Call their I/O and process control methods on blocking threads.
#[derive(Clone)]
pub struct RemoteExecutor {
    session: Session,
    runtime: Handle,
    target: ExecTarget,
    signer: SigningKey,
    generation: [u8; 32],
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
        identity: ExecTarget,
        signer: SigningKey,
    ) -> Result<Self> {
        io_timeout(async {
            let session = Box::pin(tunnel.connect(target, EXEC_ALPN))
                .await
                .map_err(io::Error::other)?;
            let client = open_stream(&session, &identity).await?;
            Ok(Self {
                session,
                runtime: Handle::current(),
                target: identity,
                signer,
                generation: client.generation,
                client: Arc::new(Mutex::new(Some(client))),
            })
        })
        .await
    }

    /// Host-attested checkout generation at admission of this executor.
    pub fn checkout_generation(&self) -> [u8; 32] {
        self.generation
    }

    async fn request(&self, request: WorkspaceRequest) -> Result<WorkspaceResponse> {
        let mut slot = self.client.lock().await;
        let connected = slot
            .as_ref()
            .ok_or(SandboxError::Invalid("RemoteExec connection closed"))?;
        let id = connected.id.checked_add(1).ok_or(SandboxError::Overflow)?;
        let wire = ExecFrame::call(id, &self.target, connected.challenge, request, &self.signer)?
            .encode()?;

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

    /// Opens a connection-local managed session on the authenticated workspace.
    pub async fn managed(&self) -> Result<RemoteExecClient<ManagedTransport>> {
        let client = io_timeout(open_stream(&self.session, &self.target)).await?;
        Ok(RemoteExecClient::new(ManagedTransport {
            client: Some(client),
            target: self.target.clone(),
            signer: self.signer.clone(),
            pending: VecDeque::new(),
            pending_bytes: 0,
        }))
    }

    fn request_blocking(&self, request: WorkspaceRequest) -> Result<WorkspaceResponse> {
        self.runtime.block_on(self.request(request))
    }
}

async fn open_stream(session: &Session, target: &ExecTarget) -> Result<Client> {
    let (send, recv) = session.open_bi().await.map_err(io::Error::other)?;
    let mut stream = framed(send, recv)?;
    stream.send(target.encode()?).await.map_err(frame_error)?;
    let response = into_response(read_response(&mut stream, HANDSHAKE_ID).await?)?;
    let WorkspaceResponse::Ready {
        challenge,
        generation,
    } = response
    else {
        return expected(None);
    };
    Ok(Client {
        stream,
        id: HANDSHAKE_ID,
        challenge,
        generation,
    })
}

/// Transports Siphon's replies and subscription pushes over one workspace stream.
pub struct ManagedTransport {
    client: Option<Client>,
    target: ExecTarget,
    signer: SigningKey,
    pending: VecDeque<Bytes>,
    pending_bytes: usize,
}

impl RemoteExecTransport for ManagedTransport {
    async fn exchange(&mut self, wire: Bytes) -> Result<Bytes> {
        let mut client = self.client.take().ok_or_else(closed)?;
        let id = client.id.checked_add(1).ok_or(SandboxError::Overflow)?;
        let request = WorkspaceRequest::Managed(wire);
        let frame = ExecFrame::call(id, &self.target, client.challenge, request, &self.signer)?;
        let reply = io_timeout(async {
            client
                .stream
                .send(frame.encode()?)
                .await
                .map_err(frame_error)?;
            loop {
                match read_frame(&mut client.stream).await? {
                    Some(ExecFrame::Response {
                        id: actual,
                        response,
                    }) if actual == id => {
                        return match into_response(response)? {
                            WorkspaceResponse::Managed(reply) => Ok(reply),
                            _ => expected(None),
                        };
                    }
                    Some(ExecFrame::ManagedOutput(push)) => {
                        self.pending_bytes = self
                            .pending_bytes
                            .checked_add(push.len())
                            .ok_or(SandboxError::Overflow)?;
                        if self.pending_bytes > MAX_PENDING_OUTPUT_BYTES
                            || self.pending.len() == MAX_PENDING_OUTPUT_FRAMES
                        {
                            return Err(SandboxError::Overflow);
                        }
                        self.pending.push_back(push);
                    }
                    _ => return expected(None),
                }
            }
        })
        .await?;
        client.id = id;
        self.client = Some(client);
        Ok(reply)
    }

    fn poll_output(&mut self, cx: &mut Context<'_>) -> Poll<Result<Bytes>> {
        if let Some(push) = self.pending.pop_front() {
            self.pending_bytes -= push.len();
            return Poll::Ready(Ok(push));
        }
        let Some(client) = &mut self.client else {
            return Poll::Ready(Err(closed()));
        };
        // FramedStream retains partial frame bytes if the receive future is dropped.
        let incoming = ready!(std::pin::pin!(read_frame(&mut client.stream)).poll(cx));
        match incoming {
            Ok(Some(ExecFrame::ManagedOutput(push))) => Poll::Ready(Ok(push)),
            outcome => {
                self.client = None;
                Poll::Ready(outcome.and_then(|frame| match frame {
                    None => Err(closed()),
                    Some(_) => expected(None),
                }))
            }
        }
    }
}

fn closed() -> SandboxError {
    io::Error::new(io::ErrorKind::UnexpectedEof, "RemoteExec connection closed").into()
}

fn expected<T>(value: Option<T>) -> Result<T> {
    value.ok_or(SandboxError::Invalid("unexpected RemoteExec response"))
}

impl Executor for RemoteExecutor {
    type Process = RemotePty;
    type PtyReader = RemotePtyReader;
    type PtyControl = RemotePty;

    async fn spawn_cmd(&self, _: CommandSpec) -> Result<Self::Process> {
        Err(SandboxError::Unsupported(
            "remote commands require managed execution",
        ))
    }

    async fn spawn_managed(&self, _: ManagedLaunch, _: ProcessOutput) -> Result<Self::Process> {
        Err(SandboxError::Unsupported(
            "remote managed launch requires host authorization",
        ))
    }

    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Self::PtyReader, Self::PtyControl>> {
        let WorkspaceResponse::Started(id) = self
            .request(WorkspaceRequest::OpenPty { command, size })
            .await?
        else {
            return expected(None);
        };
        let reader = RemotePtyReader {
            executor: self.clone(),
            id,
        };
        let control = RemotePty {
            executor: self.clone(),
            id,
            exit: None,
        };
        Ok(PtyProcess::new(reader, control))
    }

    async fn read_file(&self, path: &Path) -> Result<Bytes> {
        match self
            .request(WorkspaceRequest::ReadFile(path.to_path_buf()))
            .await?
        {
            WorkspaceResponse::File(bytes) => Ok(bytes),
            WorkspaceResponse::FileMissing => Err(io::Error::from(io::ErrorKind::NotFound).into()),
            _ => expected(None),
        }
    }

    async fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let response = self
            .request(WorkspaceRequest::WriteFile {
                path: path.to_path_buf(),
                bytes: Bytes::copy_from_slice(bytes),
            })
            .await?;
        expected(matches!(response, WorkspaceResponse::Ack).then_some(()))
    }

    async fn glob(&self, root: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        match self
            .request(WorkspaceRequest::Glob {
                root: root.to_path_buf(),
                pattern: pattern.into(),
            })
            .await?
        {
            WorkspaceResponse::Paths(paths) => Ok(paths),
            _ => expected(None),
        }
    }

    async fn grep(&self, root: &Path, needle: &[u8]) -> Result<Vec<GrepMatch>> {
        match self
            .request(WorkspaceRequest::Grep {
                root: root.to_path_buf(),
                needle: Bytes::copy_from_slice(needle),
            })
            .await?
        {
            WorkspaceResponse::Matches(matches) => Ok(matches),
            _ => expected(None),
        }
    }
}

pub struct RemotePty {
    executor: RemoteExecutor,
    id: ProcessIdentity,
    exit: Option<ProcessExit>,
}

impl Drop for RemotePty {
    fn drop(&mut self) {
        let executor = self.executor.clone();
        let id = self.id;
        self.executor.runtime.spawn(async move {
            let _ = executor.request(WorkspaceRequest::Terminate(id)).await;
        });
    }
}

impl ChildProcess for RemotePty {
    fn identity(&self) -> ProcessIdentity {
        self.id
    }

    fn try_wait(&mut self) -> Result<Option<ProcessExit>> {
        if self.exit.is_none() {
            match self
                .executor
                .request_blocking(WorkspaceRequest::TryWait(self.id))?
            {
                WorkspaceResponse::Exit(exit) => self.exit = Some(exit),
                WorkspaceResponse::Running => {}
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
            .request_blocking(WorkspaceRequest::Terminate(self.id))?;
        expected(matches!(response, WorkspaceResponse::Ack).then_some(()))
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
        let max_bytes = output.len().min(MAX_PTY_DATA);
        let response = self
            .executor
            .request_blocking(WorkspaceRequest::ReadOutput {
                process: self.id,
                max_bytes: max_bytes as u32,
            })
            .map_err(io::Error::other)?;
        match response {
            WorkspaceResponse::Output(bytes) if bytes.len() <= max_bytes => {
                output[..bytes.len()].copy_from_slice(&bytes);
                Ok(bytes.len())
            }
            WorkspaceResponse::Running => Err(io::ErrorKind::WouldBlock.into()),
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
        let input = &input[..input.len().min(MAX_PTY_DATA - 12)];
        let response = self
            .executor
            .request_blocking(WorkspaceRequest::WriteInput {
                process: self.identity(),
                bytes: Bytes::copy_from_slice(input),
            })
            .map_err(io::Error::other)?;
        match response {
            WorkspaceResponse::InputWritten(count) if count as usize <= input.len() => {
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
            .executor
            .request_blocking(WorkspaceRequest::FlushInput(self.identity()))
            .map_err(io::Error::other)?;
        expected(matches!(response, WorkspaceResponse::Ack).then_some(())).map_err(io::Error::other)
    }
}

impl PtyControl for RemotePty {
    fn resize(&mut self, size: PtySize) -> Result<()> {
        let response = self.executor.request_blocking(WorkspaceRequest::Resize {
            process: self.identity(),
            size,
        })?;
        expected(matches!(response, WorkspaceResponse::Ack).then_some(()))
    }
}
