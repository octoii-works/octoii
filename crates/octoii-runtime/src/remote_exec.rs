use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use futures_util::FutureExt as _;
use octoii_tunnel::{FrameError, FramedStream, PeerAddr, RecvStream, SendStream, Session, Tunnel};
use siphon_sandbox::remote::{
    MAX_REMOTE_FRAME_LEN, ManagedStatus, RemoteEffectKey, RemoteError, RemoteExecClient,
    RemoteExecClientError, RemoteExecTransport, RemoteFrame, RemoteRequest,
};

mod wire;
use siphon_sandbox::{
    ChildProcess, CommandSpec, Executor, GrepMatch, ProcessExit, ProcessIdentity, PtyControl,
    PtyProcess, PtyReader, PtySize, Result, SandboxError,
};
use tokio::runtime::Handle;
use tokio::sync::Mutex;
pub use wire::{
    ExecFrame, ExecTarget, MAX_PTY_DATA, MAX_TARGET_LEN, WorkspaceRequest, WorkspaceResponse,
};

pub const EXEC_ALPN: &[u8] = b"octoii/exec/v1";

pub use crate::peer_sync::RosterAuthorizer;

const IO_TIMEOUT: Duration = Duration::from_secs(30);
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
    challenge: [u8; 32],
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
        let target_frame = identity.encode()?;
        io_timeout(async {
            let session = Box::pin(tunnel.connect(target, EXEC_ALPN))
                .await
                .map_err(io::Error::other)?;
            let (send, recv) = session.open_bi().await.map_err(io::Error::other)?;
            let mut stream = framed(send, recv)?;
            stream.send(target_frame).await.map_err(frame_error)?;
            let response = into_response(read_response(&mut stream, HANDSHAKE_ID).await?)?;
            let WorkspaceResponse::Ready(challenge) = response else {
                return expected(None);
            };
            Ok(Self {
                session,
                runtime: Handle::current(),
                target: identity,
                signer,
                client: Arc::new(Mutex::new(Some(Client {
                    stream,
                    id: HANDSHAKE_ID,
                    challenge,
                }))),
            })
        })
        .await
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

    /// Launch a human-signed effect exactly once, then poll its durable identity.
    /// On an ambiguous transport error, reconnect and use `recover_managed`.
    pub async fn run_managed(
        &self,
        frame: RemoteFrame,
        key: RemoteEffectKey,
        wait: Duration,
    ) -> std::result::Result<ManagedStatus, RemoteExecClientError> {
        let RemoteFrame::Request {
            request:
                RemoteRequest::StartManaged {
                    key: signed,
                    command,
                    approval,
                },
            ..
        } = frame
        else {
            return Err(SandboxError::Invalid("expected managed Start").into());
        };
        if signed != key || key.scope_id != self.target.scope().0 {
            return Err(SandboxError::Invalid("managed Start targets a different effect").into());
        }
        let mut client = RemoteExecClient::new(self);
        let status = client.start(key, command, approval).await?;
        await_managed(&mut client, key, status, wait).await
    }

    /// Reconcile a previously dispatched effect using its original key.
    pub async fn recover_managed(
        &self,
        key: RemoteEffectKey,
        wait: Duration,
    ) -> std::result::Result<ManagedStatus, RemoteExecClientError> {
        let mut client = RemoteExecClient::new(self);
        let status = client.attach(key).await?;
        await_managed(&mut client, key, status, wait).await
    }

    pub async fn reap_managed(
        &self,
        key: RemoteEffectKey,
        process: ProcessIdentity,
    ) -> std::result::Result<ManagedStatus, RemoteExecClientError> {
        RemoteExecClient::new(self).reap(key, process).await
    }

    async fn start_process(&self, request: WorkspaceRequest) -> Result<RemoteChild> {
        match self.request(request).await? {
            WorkspaceResponse::Started(process) => Ok(RemoteChild::new(self.clone(), process)),
            _ => expected(None),
        }
    }

    fn request_blocking(&self, request: WorkspaceRequest) -> Result<WorkspaceResponse> {
        self.runtime.block_on(self.request(request))
    }
}

impl RemoteExecTransport for &RemoteExecutor {
    async fn exchange(&mut self, wire: Bytes) -> Result<Bytes> {
        match self.request(WorkspaceRequest::Managed(wire)).await? {
            WorkspaceResponse::Managed(response) => Ok(response),
            _ => expected(None),
        }
    }
}

async fn await_managed(
    client: &mut RemoteExecClient<impl RemoteExecTransport>,
    key: RemoteEffectKey,
    mut status: ManagedStatus,
    wait: Duration,
) -> std::result::Result<ManagedStatus, RemoteExecClientError> {
    let deadline = tokio::time::Instant::now() + wait;
    while matches!(status, ManagedStatus::Running(_)) {
        let next = tokio::time::timeout_at(deadline, async {
            tokio::time::sleep(PROCESS_POLL_INTERVAL).await;
            client.poll(key).await
        })
        .await;
        match next {
            Ok(next) => status = next?,
            Err(_) => return Ok(status),
        }
    }
    Ok(status)
}

fn expected<T>(value: Option<T>) -> Result<T> {
    value.ok_or(SandboxError::Invalid("unexpected RemoteExec response"))
}

impl Executor for RemoteExecutor {
    type Process = RemoteChild;
    type PtyReader = RemotePtyReader;
    type PtyControl = RemotePty;

    async fn spawn_cmd(&self, command: CommandSpec) -> Result<Self::Process> {
        self.start_process(WorkspaceRequest::SpawnCmd(command))
            .await
    }

    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Self::PtyReader, Self::PtyControl>> {
        let child = self
            .start_process(WorkspaceRequest::OpenPty { command, size })
            .await?;
        let reader = RemotePtyReader {
            executor: self.clone(),
            id: child.id,
        };
        Ok(PtyProcess::new(reader, RemotePty(child)))
    }

    async fn read_file(&self, path: &Path) -> Result<Bytes> {
        match self
            .request(WorkspaceRequest::ReadFile(path.to_path_buf()))
            .await?
        {
            WorkspaceResponse::File(bytes) => Ok(bytes),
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
            let _ = executor.request(WorkspaceRequest::Terminate(id)).await;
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
            .0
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
            .0
            .executor
            .request_blocking(WorkspaceRequest::FlushInput(self.identity()))
            .map_err(io::Error::other)?;
        expected(matches!(response, WorkspaceResponse::Ack).then_some(())).map_err(io::Error::other)
    }
}

impl PtyControl for RemotePty {
    fn resize(&mut self, size: PtySize) -> Result<()> {
        let response = self.0.executor.request_blocking(WorkspaceRequest::Resize {
            process: self.identity(),
            size,
        })?;
        expected(matches!(response, WorkspaceResponse::Ack).then_some(()))
    }
}
