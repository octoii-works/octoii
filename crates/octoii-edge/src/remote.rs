#[cfg(feature = "host")]
use std::collections::{HashMap, VecDeque};
use std::fmt::Display;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
#[cfg(feature = "host")]
use rustls::{ServerConfig, ServerConnection};
use siphon_sandbox::remote::{
    MAX_REMOTE_DATA_LEN, MAX_REMOTE_FRAME_LEN, RemoteError, RemoteFrame, RemoteOutput,
    RemoteRequest, RemoteResponse,
};
use siphon_sandbox::{
    ChildProcess, CommandSpec, Executor, GrepMatch, ProcessExit, ProcessIdentity, PtyControl,
    PtyProcess, PtyReader, PtySize, Result, SandboxError,
};
#[cfg(feature = "host")]
use tokio::net::TcpListener;
use tokio::runtime::Handle;
#[cfg(feature = "host")]
use tokio::sync::Semaphore;

const IO_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(feature = "host")]
const MAX_PROCESSES: usize = 64;
#[cfg(feature = "host")]
const MAX_SESSIONS: usize = 64;
const READY: &[u8] = b"octoii-remote-exec/v1";

/// A workspace endpoint over mutual TLS. The supplied TLS configuration
/// determines which client certificates may act on this workspace.
#[cfg(feature = "host")]
pub struct RemoteExecServer<E> {
    executor: Arc<E>,
    tls: Arc<ServerConfig>,
}

#[cfg(feature = "host")]
impl<E: Executor + Send + Sync + 'static> RemoteExecServer<E> {
    pub fn new(executor: E, tls: ServerConfig) -> Self {
        Self {
            executor: Arc::new(executor),
            tls: Arc::new(tls),
        }
    }

    pub async fn serve(&self, listener: TcpListener) -> io::Result<()> {
        let capacity = Arc::new(Semaphore::new(MAX_SESSIONS));
        let runtime = Handle::current();
        loop {
            let permit = Arc::clone(&capacity)
                .acquire_owned()
                .await
                .map_err(io::Error::other)?;
            let (socket, _) = listener.accept().await?;
            let socket = socket.into_std()?;
            let executor = Arc::clone(&self.executor);
            let tls = Arc::clone(&self.tls);
            let runtime = runtime.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let _ = serve_connection(socket, tls, executor.as_ref(), &runtime);
            });
        }
    }
}

fn configure(socket: &TcpStream) -> io::Result<()> {
    socket.set_nonblocking(false)?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(IO_TIMEOUT))?;
    socket.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(())
}

#[cfg(feature = "host")]
fn serve_connection<E: Executor>(
    socket: TcpStream,
    tls: Arc<ServerConfig>,
    executor: &E,
    runtime: &Handle,
) -> Result<()> {
    configure(&socket)?;
    let mut connection = ServerConnection::new(tls).map_err(io::Error::other)?;
    let mut socket = socket;
    while connection.is_handshaking() {
        connection.complete_io(&mut socket)?;
    }
    if connection
        .peer_certificates()
        .is_none_or(|certificates| certificates.is_empty())
    {
        return Err(SandboxError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "RemoteExec requires a verified client certificate",
        )));
    }
    let mut stream = StreamOwned::new(connection, socket);
    stream.write_all(READY)?;
    stream.flush()?;
    let mut session = ProcessSession::default();
    let mut last_id = 0;
    while let Some(frame) = read_frame(&mut stream)? {
        let RemoteFrame::Request { id, request } = frame else {
            return Err(SandboxError::Invalid("expected RemoteExec request"));
        };
        if id <= last_id {
            return Err(SandboxError::Invalid(
                "RemoteExec request IDs must increase",
            ));
        }
        last_id = id;
        let response = match runtime.block_on(session.dispatch(executor, request)) {
            Ok(response) => response,
            Err(error) => RemoteResponse::Error(RemoteError::from(&error)),
        };
        let frame = RemoteFrame::Response { id, response };
        let wire = match frame.encode() {
            Ok(wire) => wire,
            Err(error) => RemoteFrame::Response {
                id,
                response: RemoteResponse::Error(RemoteError::from(&error)),
            }
            .encode()?,
        };
        stream.write_all(&wire)?;
        stream.flush()?;
    }
    Ok(())
}

fn read_frame(stream: &mut impl Read) -> Result<Option<RemoteFrame>> {
    // The pinned Siphon frame has a fixed 8-byte header. Let its codec
    // validate all fields before reading or allocating the advertised body.
    let mut header = [0; 8];
    match stream.read(&mut header[..1]) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    stream.read_exact(&mut header[1..])?;
    RemoteFrame::decode_prefix(&mut Bytes::copy_from_slice(&header))?;
    let size = u32::from_le_bytes(header[4..].try_into().expect("4-byte frame length")) as usize;
    if size > MAX_REMOTE_FRAME_LEN - header.len() {
        return Err(SandboxError::Overflow);
    }
    let mut frame = vec![0; size + header.len()];
    frame[..header.len()].copy_from_slice(&header);
    stream.read_exact(&mut frame[header.len()..])?;
    Ok(Some(RemoteFrame::decode(frame.into())?))
}

#[cfg(feature = "host")]
type ProcessKey = (u32, u64);

#[cfg(feature = "host")]
fn process_key(process: ProcessIdentity) -> ProcessKey {
    (process.pid, process.start_time)
}

#[cfg(feature = "host")]
enum Process<P, R, T> {
    Command(P),
    Pty(R, T),
}

#[cfg(feature = "host")]
impl<P: ChildProcess, R: PtyReader, T: PtyControl> Process<P, R, T> {
    fn child(&mut self) -> &mut dyn ChildProcess {
        match self {
            Self::Command(child) => child,
            Self::Pty(_, child) => child,
        }
    }

    fn pty(&mut self) -> Result<&mut T> {
        match self {
            Self::Pty(_, pty) => Ok(pty),
            Self::Command(_) => Err(SandboxError::Unsupported(
                "piped command I/O is unavailable in Siphon v0.0.3",
            )),
        }
    }
}

#[cfg(feature = "host")]
struct ProcessSession<P: ChildProcess, R: PtyReader, T: PtyControl> {
    children: HashMap<ProcessKey, Process<P, R, T>>,
    terminated: VecDeque<(ProcessKey, ProcessExit)>,
}

#[cfg(feature = "host")]
impl<P: ChildProcess, R: PtyReader, T: PtyControl> Default for ProcessSession<P, R, T> {
    fn default() -> Self {
        Self {
            children: HashMap::new(),
            terminated: VecDeque::new(),
        }
    }
}

#[cfg(feature = "host")]
impl<P: ChildProcess, R: PtyReader, T: PtyControl> Drop for ProcessSession<P, R, T> {
    fn drop(&mut self) {
        for child in self.children.values_mut() {
            let _ = child.child().terminate();
        }
    }
}

#[cfg(feature = "host")]
impl<P: ChildProcess, R: PtyReader, T: PtyControl> ProcessSession<P, R, T> {
    async fn dispatch(
        &mut self,
        executor: &impl Executor<Process = P, PtyReader = R, PtyControl = T>,
        request: RemoteRequest,
    ) -> Result<RemoteResponse> {
        match request {
            RemoteRequest::SpawnCmd(command) => {
                self.reserve_process()?;
                let child = executor.spawn_cmd(command).await?;
                let id = child.identity();
                self.children
                    .insert(process_key(id), Process::Command(child));
                Ok(RemoteResponse::Started(id))
            }
            RemoteRequest::OpenPty { command, size } => {
                self.reserve_process()?;
                let (reader, control) = executor.open_pty(command, size).await?.into_parts();
                let id = control.identity();
                self.children
                    .insert(process_key(id), Process::Pty(reader, control));
                Ok(RemoteResponse::Started(id))
            }
            RemoteRequest::ReadFile(path) => {
                executor.read_file(&path).await.map(RemoteResponse::File)
            }
            RemoteRequest::WriteFile { path, bytes } => {
                executor.write_file(&path, &bytes).await?;
                Ok(RemoteResponse::Ack)
            }
            RemoteRequest::Glob { root, pattern } => executor
                .glob(&root, &pattern)
                .await
                .map(RemoteResponse::Paths),
            RemoteRequest::Grep { root, needle } => executor
                .grep(&root, &needle)
                .await
                .map(RemoteResponse::Matches),
            RemoteRequest::ReadOutput {
                process,
                stream: RemoteOutput::Pty,
                max_bytes,
            } => {
                let Process::Pty(reader, _) = self.process(process)? else {
                    return Err(SandboxError::Invalid("process is not a terminal"));
                };
                let mut output = vec![0; max_bytes as usize];
                let count = match reader.read_timeout(&mut output, Duration::from_millis(25)) {
                    Ok(count) => count,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) =>
                    {
                        return Ok(RemoteResponse::Running);
                    }
                    Err(error) => return Err(error.into()),
                };
                output.truncate(count);
                Ok(RemoteResponse::Output(output.into()))
            }
            RemoteRequest::ReadOutput { .. } | RemoteRequest::CloseInput(_) => Err(
                SandboxError::Unsupported("piped command I/O is unavailable in Siphon v0.0.3"),
            ),
            RemoteRequest::WriteInput { process, bytes } => {
                let count = self.process(process)?.pty()?.write(&bytes)?;
                Ok(RemoteResponse::InputWritten(
                    count.try_into().map_err(|_| SandboxError::Overflow)?,
                ))
            }
            RemoteRequest::FlushInput(process) => {
                self.process(process)?.pty()?.flush()?;
                Ok(RemoteResponse::Ack)
            }
            RemoteRequest::Wait(id) => {
                if let Some(exit) = self.terminated(id) {
                    return Ok(RemoteResponse::Exit(exit));
                }
                self.process(id)?.child().wait().map(RemoteResponse::Exit)
            }
            RemoteRequest::TryWait(id) => {
                if let Some(exit) = self.terminated(id) {
                    return Ok(RemoteResponse::Exit(exit));
                }
                let exit = self.process(id)?.child().try_wait()?;
                Ok(exit.map_or(RemoteResponse::Running, RemoteResponse::Exit))
            }
            RemoteRequest::Terminate(id) => {
                if self.terminated(id).is_none() {
                    let key = process_key(id);
                    let child = self.process(id)?.child();
                    child.terminate()?;
                    let exit = child.wait()?;
                    self.children.remove(&key);
                    if self.terminated.len() == MAX_PROCESSES {
                        self.terminated.pop_front();
                    }
                    self.terminated.push_back((key, exit));
                }
                Ok(RemoteResponse::Ack)
            }
            RemoteRequest::Resize { process, size } => {
                self.process(process)?.pty()?.resize(size)?;
                Ok(RemoteResponse::Ack)
            }
        }
    }

    fn reserve_process(&self) -> Result<()> {
        if self.children.len() >= MAX_PROCESSES {
            return Err(SandboxError::Overflow);
        }
        Ok(())
    }

    fn process(&mut self, id: ProcessIdentity) -> Result<&mut Process<P, R, T>> {
        self.children
            .get_mut(&process_key(id))
            .ok_or(SandboxError::ProcessChanged)
    }

    fn terminated(&self, id: ProcessIdentity) -> Option<ProcessExit> {
        self.terminated
            .iter()
            .find(|(key, _)| *key == process_key(id))
            .map(|(_, exit)| *exit)
    }
}

struct Client {
    stream: StreamOwned<ClientConnection, TcpStream>,
    id: u64,
}

impl Client {
    fn next_request(&mut self, request: RemoteRequest) -> Result<Bytes> {
        self.id = self.id.checked_add(1).ok_or(SandboxError::Overflow)?;
        RemoteFrame::Request {
            id: self.id,
            request,
        }
        .encode()
    }

    fn exchange(&mut self, wire: Bytes) -> Result<RemoteResponse> {
        self.stream.write_all(&wire)?;
        self.stream.flush()?;
        match read_frame(&mut self.stream)? {
            Some(RemoteFrame::Response { id, response }) if id == self.id => Ok(response),
            _ => Err(SandboxError::Invalid(
                "missing or mismatched RemoteExec response",
            )),
        }
    }
}

fn sandbox_error(error: RemoteError) -> SandboxError {
    match error {
        RemoteError::Io { message, .. } => SandboxError::Io(io::Error::other(message)),
        RemoteError::Denied(path) => SandboxError::Denied(path),
        RemoteError::Invalid(message) => node_error(io::ErrorKind::InvalidInput, message),
        RemoteError::Unsupported(message) => node_error(io::ErrorKind::Unsupported, message),
        RemoteError::ProcessChanged => SandboxError::ProcessChanged,
        RemoteError::Overflow => SandboxError::Overflow,
    }
}

fn node_error(kind: io::ErrorKind, error: impl Display) -> SandboxError {
    SandboxError::Io(io::Error::new(kind, error.to_string()))
}

/// An authenticated remote workspace that implements Siphon's Executor API.
#[derive(Clone)]
pub struct RemoteExecutor {
    client: Arc<Mutex<Option<Client>>>,
}

impl RemoteExecutor {
    /// Whether the transport still has a live stream to attempt a request on.
    pub fn is_connected(&self) -> bool {
        match self.client.try_lock() {
            Ok(client) => client.is_some(),
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(std::sync::TryLockError::Poisoned(_)) => false,
        }
    }

    pub async fn connect(
        address: SocketAddr,
        server_name: ServerName<'static>,
        tls: Arc<ClientConfig>,
    ) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let mut socket = TcpStream::connect_timeout(&address, IO_TIMEOUT)?;
            configure(&socket)?;
            let mut tls = ClientConnection::new(tls, server_name).map_err(io::Error::other)?;
            while tls.is_handshaking() {
                tls.complete_io(&mut socket)?;
            }
            let mut stream = StreamOwned::new(tls, socket);
            let mut ready = [0; READY.len()];
            stream.read_exact(&mut ready)?;
            if ready != READY {
                return Err(SandboxError::Invalid(
                    "invalid RemoteExec protocol greeting",
                ));
            }
            Ok(Self {
                client: Arc::new(Mutex::new(Some(Client { stream, id: 0 }))),
            })
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn request(&self, request: RemoteRequest) -> Result<RemoteResponse> {
        let executor = self.clone();
        tokio::task::spawn_blocking(move || executor.request_blocking(request))
            .await
            .map_err(io::Error::other)?
    }

    async fn start_process(&self, request: RemoteRequest) -> Result<RemoteChild> {
        let executor = self.clone();
        tokio::task::spawn_blocking(move || match executor.request_blocking(request)? {
            // An abandoned caller drops the task's owned process handle.
            RemoteResponse::Started(process) => Ok(RemoteChild::new(executor, process)),
            _ => expected(None),
        })
        .await
        .map_err(io::Error::other)?
    }

    fn request_blocking(&self, request: RemoteRequest) -> Result<RemoteResponse> {
        let mut client = self
            .client
            .lock()
            .map_err(|_| io::Error::other("RemoteExec connection lock poisoned"))?;
        let connection = client
            .as_mut()
            .ok_or(SandboxError::Invalid("RemoteExec connection closed"))?;
        let wire = connection.next_request(request)?;
        match connection.exchange(wire) {
            // A failed frame exchange leaves the stream unsynchronized. The
            // server may have executed the request, so never replay it.
            Err(error) => {
                *client = None;
                Err(error)
            }
            Ok(RemoteResponse::Error(error)) => Err(sandbox_error(error)),
            Ok(response) => Ok(response),
        }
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
        let executor = self.executor.clone();
        let id = self.id;
        let terminate = move || {
            let _ = executor.request_blocking(RemoteRequest::Terminate(id));
        };
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn_blocking(terminate);
        } else {
            terminate();
        }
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
            std::thread::sleep(Duration::from_millis(10));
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

#[cfg(all(test, feature = "host", any(target_os = "macos", target_os = "linux")))]
mod tests {
    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair,
    };
    use rustls::RootCertStore;
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use rustls::server::WebPkiClientVerifier;
    use siphon_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox};

    use super::*;

    fn issue(
        issuer: &Issuer<'_, KeyPair>,
        usage: ExtendedKeyUsagePurpose,
    ) -> (Certificate, KeyPair) {
        let mut params = CertificateParams::new(vec!["localhost".into()]).unwrap();
        params.extended_key_usages = vec![usage];
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, issuer).unwrap();
        (cert, key)
    }

    fn configurations() -> (ServerConfig, ClientConfig, ClientConfig) {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = KeyPair::generate().unwrap();
        let cert = params.self_signed(&ca).unwrap();
        let issuer = Issuer::new(params, ca);
        let (server, server_key) = issue(&issuer, ExtendedKeyUsagePurpose::ServerAuth);
        let (client, client_key) = issue(&issuer, ExtendedKeyUsagePurpose::ClientAuth);
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots.clone()),
            Arc::clone(&provider),
        )
        .build()
        .unwrap();
        let versions = &[&rustls::version::TLS13];
        let server = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(versions)
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![server.der().clone()],
                PrivatePkcs8KeyDer::from(server_key.serialize_der()).into(),
            )
            .unwrap();
        let builder = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .unwrap()
            .with_root_certificates(roots);
        let anonymous = builder.clone().with_no_client_auth();
        let client = builder
            .with_client_auth_cert(
                vec![client.der().clone()],
                PrivatePkcs8KeyDer::from(client_key.serialize_der()).into(),
            )
            .unwrap();
        (server, client, anonymous)
    }

    #[tokio::test]
    async fn authenticated_workspace_loopback() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let paths = PathPolicy::new([root.clone()]).unwrap();
        let executor = LocalExecutor::new(paths, PlatformSandbox::None);
        let (tls, client, anonymous) = configurations();
        let server = RemoteExecServer::new(executor, tls);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let exercise = async {
            let name = ServerName::try_from("localhost").unwrap();
            assert!(
                RemoteExecutor::connect(address, name.clone(), Arc::new(anonymous))
                    .await
                    .is_err()
            );
            let client = RemoteExecutor::connect(address, name, Arc::new(client))
                .await
                .unwrap();
            let path = root.join("status.txt");
            client.write_file(&path, b"ready\n").await.unwrap();
            assert_eq!(
                client.read_file(&path).await.unwrap(),
                b"ready\n".as_slice()
            );
            assert_eq!(client.glob(&root, "*.txt").await.unwrap(), [path]);
            assert_eq!(client.grep(&root, b"ready").await.unwrap()[0].line, 1);
            assert!(matches!(
                client.read_file(Path::new("/etc/passwd")).await,
                Err(SandboxError::Denied(_))
            ));
            let command = CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "test -f status.txt".into()],
                env: Default::default(),
                cwd: Some(root.clone()),
            };
            let mut child = client.spawn_cmd(command).await.unwrap();
            assert_eq!(child.wait().unwrap().code, Some(0));
            let command = CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "printf hello".into()],
                env: Default::default(),
                cwd: Some(root),
            };
            let pty = client
                .open_pty(command, PtySize { rows: 20, cols: 80 })
                .await
                .unwrap();
            let mut output = [0; 5];
            let (mut reader, mut control) = pty.into_parts();
            let mut offset = 0;
            while offset < output.len() {
                offset += reader
                    .read_timeout(&mut output[offset..], Duration::from_secs(2))
                    .unwrap();
            }
            assert_eq!(&output, b"hello");
            assert_eq!(control.wait().unwrap().code, Some(0));
        };
        tokio::select! {
            result = server.serve(listener) => panic!("RemoteExec server stopped: {result:?}"),
            _ = exercise => {},
        }
    }
}
