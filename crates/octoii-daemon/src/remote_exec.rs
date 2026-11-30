use std::collections::{HashMap, VecDeque};
use std::io::{self, Write as _};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use octoii_runtime::remote_exec::{
    HANDSHAKE_ID, MAX_WORKSPACE_ID_LEN, frame_error, framed, io_timeout, read_frame,
    validate_workspace_id,
};
use octoii_tunnel::{FramedStream, ProtocolHandler, RecvStream, SendStream, Session};
use siphon_sandbox::remote::{
    RemoteError, RemoteFrame, RemoteOutput, RemoteRequest, RemoteResponse,
};
use siphon_sandbox::{
    ChildProcess, Executor, LocalExecutor, LocalProcess, LocalPtyControl, LocalPtyReader,
    ProcessExit, ProcessIdentity, PtyControl, PtyReader, Result, SandboxError,
};
use tokio::io::AsyncReadExt as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::{runtime::Handle, task::JoinSet};

const MAX_PROCESSES: usize = 64;
const MAX_WORKSPACE_STREAMS: usize = 64;
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Resolves a registered workspace ID into its local, sandboxed executor.
pub(crate) trait WorkspaceResolver: Send + Sync + 'static {
    fn resolve<'a>(&'a self, workspace_id: &'a str) -> BoxFuture<'a, Result<LocalExecutor>>;
}

/// Serves RemoteExec workspace streams admitted by the tunnel's authorizer.
///
/// A stream starts with a framed UTF-8 workspace ID. The host acknowledges it
/// with response ID zero, then handles one execution request at a time.
pub(crate) struct RemoteExecHandler {
    resolver: Arc<dyn WorkspaceResolver>,
    capacity: Arc<Semaphore>,
}

impl RemoteExecHandler {
    pub(crate) fn new(resolver: impl WorkspaceResolver) -> Self {
        Self {
            resolver: Arc::new(resolver),
            capacity: Arc::new(Semaphore::new(MAX_WORKSPACE_STREAMS)),
        }
    }
}

impl ProtocolHandler for RemoteExecHandler {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let resolver = Arc::clone(&self.resolver);
        let capacity = Arc::clone(&self.capacity);
        Box::pin(async move {
            let mut streams = JoinSet::new();
            loop {
                tokio::select! {
                    halves = session.accept_bi() => {
                        let Ok((send, recv)) = halves else {
                            return;
                        };
                        let Ok(permit) = Arc::clone(&capacity).try_acquire_owned() else {
                            continue;
                        };
                        let resolver = Arc::clone(&resolver);
                        streams.spawn(async move {
                            let _ = serve_workspace(send, recv, resolver.as_ref(), permit).await;
                        });
                    }
                    Some(_) = streams.join_next() => {}
                }
            }
        })
    }
}

async fn resolve_workspace(
    recv: &mut RecvStream,
    resolver: &dyn WorkspaceResolver,
) -> Result<LocalExecutor> {
    // Read the first FramedStream message with the workspace limit before
    // wrapping the halves in a FramedStream sized for execution frames.
    let len = recv.read_u32().await? as usize;
    if len > MAX_WORKSPACE_ID_LEN {
        return Err(SandboxError::Overflow);
    }
    let mut id = [0; MAX_WORKSPACE_ID_LEN];
    recv.read_exact(&mut id[..len]).await?;
    resolver.resolve(validate_workspace_id(&id[..len])?).await
}

async fn serve_workspace(
    send: SendStream,
    mut recv: RecvStream,
    resolver: &dyn WorkspaceResolver,
    permit: OwnedSemaphorePermit,
) -> Result<()> {
    let executor = io_timeout(resolve_workspace(&mut recv, resolver)).await;
    let mut stream = framed(send, recv)?;
    let executor = match executor {
        Ok(executor) => {
            send_response(&mut stream, HANDSHAKE_ID, RemoteResponse::Ack).await?;
            Arc::new(executor)
        }
        Err(error) => {
            return send_response(
                &mut stream,
                HANDSHAKE_ID,
                RemoteResponse::Error(RemoteError::from(&error)),
            )
            .await;
        }
    };

    let mut processes = ProcessSession::new(permit);
    let mut last_id = HANDSHAKE_ID;
    while let Some(frame) = read_frame(&mut stream).await? {
        let RemoteFrame::Request { id, request } = frame else {
            return Err(SandboxError::Invalid("expected RemoteExec request"));
        };
        if id <= last_id {
            return Err(SandboxError::Invalid(
                "RemoteExec request IDs must increase",
            ));
        }
        last_id = id;

        let (next, response) = tokio::select! {
            biased;
            incoming = stream.recv() => {
                // A lost stream releases its processes even during a request.
                if incoming.map_err(frame_error)?.is_some() {
                    return Err(SandboxError::Invalid("RemoteExec requests must await a response"));
                }
                return Ok(());
            }
            result = processes.execute(Arc::clone(&executor), request) => result?,
        };
        processes = next;
        send_response(&mut stream, id, response).await?;
    }
    Ok(())
}

async fn send_response(stream: &mut FramedStream, id: u64, response: RemoteResponse) -> Result<()> {
    let frame = RemoteFrame::Response { id, response };
    let wire = frame.encode().or_else(|error| {
        RemoteFrame::Response {
            id,
            response: RemoteResponse::Error(RemoteError::from(&error)),
        }
        .encode()
    })?;
    io_timeout(async { stream.send(wire).await.map_err(frame_error) }).await
}

type ProcessKey = (u32, u64);

fn process_key(process: ProcessIdentity) -> ProcessKey {
    (process.pid, process.start_time)
}

enum Process {
    Command(LocalProcess),
    Pty(LocalPtyReader, LocalPtyControl),
}

impl Process {
    fn child(&mut self) -> &mut dyn ChildProcess {
        match self {
            Self::Command(child) => child,
            Self::Pty(_, child) => child,
        }
    }

    fn pty(&mut self) -> Result<&mut LocalPtyControl> {
        match self {
            Self::Pty(_, pty) => Ok(pty),
            Self::Command(_) => Err(SandboxError::Unsupported(
                "piped command I/O is unavailable",
            )),
        }
    }
}

struct ProcessSession {
    children: HashMap<ProcessKey, Process>,
    terminated: VecDeque<(ProcessKey, ProcessExit)>,
    runtime: Handle,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for ProcessSession {
    fn drop(&mut self) {
        if !self.children.is_empty() {
            let children = std::mem::take(&mut self.children);
            let permit = self.permit.take();
            self.runtime.spawn_blocking(move || {
                // Siphon's process handles terminate and reap their process groups on drop.
                drop(children);
                drop(permit);
            });
        }
    }
}

impl ProcessSession {
    fn new(permit: OwnedSemaphorePermit) -> Self {
        Self {
            children: HashMap::new(),
            terminated: VecDeque::new(),
            runtime: Handle::current(),
            permit: Some(permit),
        }
    }

    async fn execute(
        self,
        executor: Arc<LocalExecutor>,
        request: RemoteRequest,
    ) -> Result<(Self, RemoteResponse)> {
        let RemoteRequest::Wait(id) = request else {
            return self.dispatch_on_worker(executor, request).await;
        };
        // Poll wait status so a disconnected peer cannot strand a worker
        // waiting for a child that it no longer has a way to terminate.
        let mut processes = self;
        loop {
            let (next, response) = processes
                .dispatch_on_worker(Arc::clone(&executor), RemoteRequest::TryWait(id))
                .await?;
            if !matches!(response, RemoteResponse::Running) {
                return Ok((next, response));
            }
            processes = next;
            tokio::time::sleep(PROCESS_POLL_INTERVAL).await;
        }
    }

    async fn dispatch_on_worker(
        mut self,
        executor: Arc<LocalExecutor>,
        request: RemoteRequest,
    ) -> Result<(Self, RemoteResponse)> {
        let runtime = self.runtime.clone();
        let (send, recv) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            // A queued job may start after the peer has closed its stream.
            if send.is_closed() {
                return;
            }
            let response = runtime
                .block_on(self.dispatch(&executor, request))
                .unwrap_or_else(|error| RemoteResponse::Error(RemoteError::from(&error)));
            let _ = send.send((self, response));
        });
        recv.await.map_err(|error| io::Error::other(error).into())
    }

    async fn dispatch(
        &mut self,
        executor: &LocalExecutor,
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
                SandboxError::Unsupported("piped command I/O is unavailable"),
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
            RemoteRequest::Wait(id) | RemoteRequest::TryWait(id) => {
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
            RemoteRequest::StartManaged { .. }
            | RemoteRequest::Attach { .. }
            | RemoteRequest::Poll { .. }
            | RemoteRequest::Reap { .. } => Err(SandboxError::Unsupported(
                "managed execution requires a leased scope",
            )),
        }
    }

    fn reserve_process(&self) -> Result<()> {
        if self.children.len() >= MAX_PROCESSES {
            return Err(SandboxError::Overflow);
        }
        Ok(())
    }

    fn process(&mut self, id: ProcessIdentity) -> Result<&mut Process> {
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use bytes::Bytes;
    use ed25519_dalek::SigningKey;
    use octoii_runtime::{
        EXEC_ALPN,
        remote_exec::{RemoteExecutor, RosterAuthorizer},
    };
    use octoii_tunnel::{Keypair, Router, Tunnel, Via};
    use siphon_sandbox::{CommandSpec, PathPolicy, PlatformSandbox, PtySize};
    use siphon_store::{DeviceId, DeviceRoster, Permission, RosterDevice, ScopeId, ScopeKeyMode};
    use tempfile::TempDir;
    use tokio::task::JoinHandle;
    use tokio::time::{sleep, timeout};

    use super::*;

    const WORKSPACE: &str = "registered-workspace";
    const SIZE: PtySize = PtySize { rows: 20, cols: 80 };

    struct Workspace(PathBuf);

    impl WorkspaceResolver for Workspace {
        fn resolve<'a>(&'a self, workspace_id: &'a str) -> BoxFuture<'a, Result<LocalExecutor>> {
            Box::pin(async move {
                if workspace_id != WORKSPACE {
                    return Err(SandboxError::Invalid("workspace is not registered"));
                }
                let paths = PathPolicy::new([self.0.clone()])?;
                Ok(LocalExecutor::new(paths, PlatformSandbox::None))
            })
        }
    }

    struct Fixture {
        _directory: TempDir,
        root: PathBuf,
        host: Tunnel,
        client: Tunnel,
        authority: SigningKey,
        roster_history: Vec<DeviceRoster>,
        authorizer: RosterAuthorizer,
        server: JoinHandle<()>,
    }

    impl Fixture {
        async fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let authority = SigningKey::from_bytes(&[9; 32]);
            let host_key = Keypair::from_bytes([3; 32]);
            let client_key = Keypair::from_bytes([4; 32]);
            let mut roster = DeviceRoster::new(ScopeId([1; 16]), 0, 1, ScopeKeyMode::Enveloped);
            for key in [&host_key, &client_key] {
                roster.devices.insert(
                    DeviceId(key.peer_id().to_bytes()),
                    RosterDevice {
                        agreement_key: [6; 32],
                        permissions: [Permission::Read, Permission::Write].into(),
                    },
                );
            }
            let reader = Keypair::from_bytes([6; 32]);
            roster.devices.insert(
                DeviceId(reader.peer_id().to_bytes()),
                RosterDevice {
                    agreement_key: [7; 32],
                    permissions: [Permission::Read].into(),
                },
            );
            roster.sign(&authority).unwrap();
            let roster_history = vec![roster];
            let authorizer =
                RosterAuthorizer::new(authority.verifying_key(), roster_history.clone()).unwrap();
            let router = Router::builder()
                .admission_policy(authorizer.clone())
                .route(EXEC_ALPN, RemoteExecHandler::new(Workspace(root.clone())))
                .build();
            let host = Tunnel::builder(host_key)
                .without_ice()
                .router(&router)
                .bind()
                .await
                .unwrap();
            let serving = host.clone();
            let server = tokio::spawn(async move { serving.serve(router).await });
            let client = Tunnel::builder(client_key)
                .without_ice()
                .bind()
                .await
                .unwrap();
            Self {
                _directory: directory,
                root,
                host,
                client,
                authority,
                roster_history,
                authorizer,
                server,
            }
        }

        async fn executor(&self) -> RemoteExecutor {
            RemoteExecutor::connect_tunnel(&self.client, self.host.addr(), WORKSPACE)
                .await
                .unwrap()
        }

        fn shell(&self, script: &str) -> CommandSpec {
            CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                env: Default::default(),
                cwd: Some(self.root.clone()),
            }
        }

        fn revoke_client(&mut self) {
            let mut roster = self.roster_history.last().unwrap().clone();
            roster.prev_roster_id = Some(roster.id().unwrap());
            roster.revision += 1;
            roster.key_epoch += 1;
            roster
                .devices
                .remove(&DeviceId(self.client.peer_id().to_bytes()));
            roster.sign(&self.authority).unwrap();
            self.roster_history.push(roster);
            self.authorizer
                .refresh(&self.host, self.roster_history.clone())
                .unwrap();
        }

        async fn close(self) {
            self.client.close().await;
            self.host.close().await;
            self.server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn signed_roster_workspace_runs_files_commands_and_split_pty() {
        let fixture = Fixture::new().await;
        let executor = fixture.executor().await;
        assert!(executor.is_connected());
        assert_eq!(executor.session().peer(), fixture.host.peer_id());
        let mut path = executor.session().watch_path();
        timeout(
            Duration::from_secs(5),
            path.wait_for(|path| path.is_some_and(|path| path.via == Via::Direct)),
        )
        .await
        .unwrap()
        .unwrap();

        let status = fixture.root.join("status.txt");
        executor.write_file(&status, b"ready\n").await.unwrap();
        assert_eq!(
            executor.read_file(&status).await.unwrap(),
            b"ready\n".as_slice()
        );
        assert_eq!(
            executor.glob(&fixture.root, "*.txt").await.unwrap(),
            [status]
        );
        assert_eq!(
            executor.grep(&fixture.root, b"ready").await.unwrap()[0].line,
            1
        );
        assert!(matches!(
            executor.read_file(Path::new("/etc/passwd")).await,
            Err(SandboxError::Denied(_))
        ));

        let mut child = executor
            .spawn_cmd(fixture.shell("test -f status.txt"))
            .await
            .unwrap();
        let exit = tokio::task::spawn_blocking(move || child.wait().unwrap())
            .await
            .unwrap();
        assert_eq!(exit.code, Some(0));

        let pty = executor
            .open_pty(fixture.shell("read -r line; printf '<%s>' \"$line\""), SIZE)
            .await
            .unwrap();
        let (mut reader, mut control) = pty.into_parts();
        let output = tokio::task::spawn_blocking(move || {
            let mut output = Vec::new();
            let mut chunk = [0; 128];
            loop {
                let count = reader
                    .read_timeout(&mut chunk, Duration::from_secs(5))
                    .unwrap();
                if count == 0 {
                    return output;
                }
                output.extend_from_slice(&chunk[..count]);
            }
        });
        let (control, exit) = tokio::task::spawn_blocking(move || {
            control
                .resize(PtySize {
                    rows: 24,
                    cols: 100,
                })
                .unwrap();
            control.write_all(b"hello\n").unwrap();
            control.flush().unwrap();
            let exit = control.wait().unwrap();
            (control, exit)
        })
        .await
        .unwrap();
        assert_eq!(exit.code, Some(0));
        assert!(
            String::from_utf8(output.await.unwrap())
                .unwrap()
                .contains("<hello>")
        );
        drop(control);
        fixture.close().await;
    }

    #[tokio::test]
    async fn rejects_unknown_workspace_and_peers_without_write_permission() {
        let fixture = Fixture::new().await;
        let error = RemoteExecutor::connect_tunnel(
            &fixture.client,
            fixture.host.addr(),
            fixture.root.to_str().unwrap(),
        )
        .await;
        assert!(
            matches!(error, Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput)
        );

        for seed in [[5; 32], [6; 32]] {
            let peer = Tunnel::builder(Keypair::from_bytes(seed))
                .without_ice()
                .bind()
                .await
                .unwrap();
            assert!(
                RemoteExecutor::connect_tunnel(&peer, fixture.host.addr(), WORKSPACE)
                    .await
                    .is_err()
            );
            peer.close().await;
        }
        fixture.close().await;
    }

    async fn read_response(stream: &mut FramedStream, expected: u64) -> Result<RemoteResponse> {
        match read_frame(stream).await? {
            Some(RemoteFrame::Response { id, response }) if id == expected => Ok(response),
            _ => Err(SandboxError::Invalid("missing or mismatched response")),
        }
    }

    #[tokio::test]
    async fn bounds_the_workspace_frame_and_checks_request_ids() {
        let fixture = Fixture::new().await;
        let session = fixture
            .client
            .connect(fixture.host.addr(), EXEC_ALPN)
            .await
            .unwrap();
        let (mut send, recv) = session.open_bi().await.unwrap();
        send.write_all(&((MAX_WORKSPACE_ID_LEN + 1) as u32).to_be_bytes())
            .await
            .unwrap();
        let mut stream = framed(send, recv).unwrap();
        let response = timeout(
            Duration::from_secs(5),
            read_response(&mut stream, HANDSHAKE_ID),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response, RemoteResponse::Error(RemoteError::Overflow));

        let (send, recv) = session.open_bi().await.unwrap();
        let mut stream = framed(send, recv).unwrap();
        stream.send(Bytes::from_static(&[0xff])).await.unwrap();
        assert!(matches!(
            read_response(&mut stream, HANDSHAKE_ID).await.unwrap(),
            RemoteResponse::Error(RemoteError::Invalid(_))
        ));

        let (send, recv) = session.open_bi().await.unwrap();
        let mut stream = framed(send, recv).unwrap();
        stream
            .send(Bytes::from_static(WORKSPACE.as_bytes()))
            .await
            .unwrap();
        assert_eq!(
            read_response(&mut stream, HANDSHAKE_ID).await.unwrap(),
            RemoteResponse::Ack
        );
        let request = RemoteFrame::Request {
            id: 1,
            request: RemoteRequest::Glob {
                root: fixture.root.clone(),
                pattern: "*.txt".into(),
            },
        }
        .encode()
        .unwrap();
        stream.send(request.clone()).await.unwrap();
        assert_eq!(
            read_response(&mut stream, 1).await.unwrap(),
            RemoteResponse::Paths(Vec::new())
        );
        stream.send(request).await.unwrap();
        assert!(io_timeout(read_response(&mut stream, 1)).await.is_err());
        fixture.close().await;
    }

    async fn assert_reaped(pid: u32) {
        timeout(Duration::from_secs(5), async {
            let pid = pid.to_string();
            loop {
                let pid = pid.clone();
                let exists = tokio::task::spawn_blocking(move || {
                    Command::new("/bin/ps")
                        .args(["-p", &pid, "-o", "pid="])
                        .stdout(Stdio::null())
                        .status()
                        .unwrap()
                        .success()
                })
                .await
                .unwrap();
                if !exists {
                    return;
                }
                sleep(PROCESS_POLL_INTERVAL).await;
            }
        })
        .await
        .expect("remote process should be terminated and reaped");
    }

    #[tokio::test]
    async fn cancels_in_flight_wait_and_reaps_the_workspace() {
        let fixture = Fixture::new().await;
        let executor = fixture.executor().await;
        let session = executor.session();
        let (send, recv) = session.open_bi().await.unwrap();
        let mut stream = framed(send, recv).unwrap();
        stream
            .send(Bytes::from_static(WORKSPACE.as_bytes()))
            .await
            .unwrap();
        assert_eq!(
            read_response(&mut stream, HANDSHAKE_ID).await.unwrap(),
            RemoteResponse::Ack
        );
        let request = RemoteFrame::Request {
            id: 1,
            request: RemoteRequest::SpawnCmd(fixture.shell("exec /bin/sleep 60")),
        }
        .encode()
        .unwrap();
        stream.send(request).await.unwrap();
        let RemoteResponse::Started(waited) = read_response(&mut stream, 1).await.unwrap() else {
            panic!("expected a process");
        };
        let request = RemoteFrame::Request {
            id: 2,
            request: RemoteRequest::Wait(waited),
        }
        .encode()
        .unwrap();
        stream.send(request).await.unwrap();
        assert!(
            timeout(Duration::from_millis(50), read_response(&mut stream, 2))
                .await
                .is_err()
        );
        drop(stream);
        assert_reaped(waited.pid).await;
        fixture.close().await;
    }

    #[tokio::test]
    async fn revoking_roster_member_disconnects_and_reaps_the_workspace() {
        let mut fixture = Fixture::new().await;
        let executor = fixture.executor().await;
        let child = executor
            .spawn_cmd(fixture.shell("exec /bin/sleep 60"))
            .await
            .unwrap();

        fixture.revoke_client();
        timeout(Duration::from_secs(5), executor.session().closed())
            .await
            .unwrap();
        assert!(!executor.is_connected());
        assert!(
            executor
                .read_file(&fixture.root.join("missing"))
                .await
                .is_err()
        );
        assert_reaped(child.identity().pid).await;
        assert!(
            RemoteExecutor::connect_tunnel(&fixture.client, fixture.host.addr(), WORKSPACE)
                .await
                .is_err()
        );
        fixture.close().await;
    }
}
