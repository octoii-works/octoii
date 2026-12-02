use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::io::{self, Write as _};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use octoii_core::{permissions::Mode, schema::Audience};
use octoii_runtime::remote_exec::{
    ExecFrame, ExecTarget, HANDSHAKE_ID, MAX_PTY_DATA, MAX_TARGET_LEN, WorkspaceRequest,
    WorkspaceResponse, frame_error, framed, io_timeout, read_frame,
};
use octoii_tunnel::{FramedStream, ProtocolHandler, RecvStream, SendStream, Session};
use rand::{RngCore as _, rngs::OsRng};
use siphon_sandbox::remote::{
    RemoteError, RemoteFrame, RemoteOutputEvent, RemoteRequest, RemoteResponse,
};
use siphon_store::DeviceId;

mod managed;
pub(crate) use managed::LeaseGrant;
use managed::{ManagedExecutions, OutputConnection};
use siphon_sandbox::{
    ChildProcess, Executor, LocalExecutor, LocalPtyControl, LocalPtyReader, ProcessExit,
    ProcessIdentity, PtyControl, PtyReader, Result, SandboxError,
};
use tokio::io::AsyncReadExt as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::{runtime::Handle, task::JoinSet};

const MAX_PROCESSES: usize = 64;
const MAX_WORKSPACE_STREAMS: usize = 64;

/// Resolves a registered workspace ID into its local, sandboxed executor.
pub(crate) trait WorkspaceResolver: Send + Sync + 'static {
    fn resolve<'a>(
        &'a self,
        peer: DeviceId,
        target: &'a ExecTarget,
    ) -> BoxFuture<'a, Result<AvailableWorkspace>>;
}

pub(crate) enum Checkout {
    Registered(octoii_runtime::ExecutionCheckout),
    #[cfg(test)]
    Fixture([u8; 32]),
}

impl Checkout {
    fn generation(&self) -> [u8; 32] {
        match self {
            Self::Registered(checkout) => checkout.generation,
            #[cfg(test)]
            Self::Fixture(generation) => *generation,
        }
    }
}

pub(crate) struct AvailableWorkspace {
    pub(crate) checkout: Checkout,
    pub(crate) executor: LocalExecutor,
    pub(crate) mode: Mode,
    pub(crate) audience: Audience,
    pub(crate) lease: Option<LeaseGrant>,
}

impl AvailableWorkspace {
    fn permits(&self, request: &WorkspaceRequest) -> bool {
        if matches!(
            request,
            WorkspaceRequest::ReadFile(_)
                | WorkspaceRequest::Grep { .. }
                | WorkspaceRequest::Glob { .. }
        ) {
            return true;
        }
        if self.audience == Audience::Explorer || self.mode == Mode::Plan {
            return false;
        }
        match request {
            WorkspaceRequest::Managed(_) => self.lease.is_some(),
            _ => self.lease.is_some() && self.mode == Mode::FullAccess,
        }
    }
}

/// Serves RemoteExec workspace streams admitted by the tunnel's authorizer.
///
/// A stream binds an authenticated caller to a verified scope and local workspace.
pub(crate) struct RemoteExecHandler {
    resolver: Arc<dyn WorkspaceResolver>,
    capacity: Arc<Semaphore>,
    managed: Arc<ManagedExecutions>,
}

impl RemoteExecHandler {
    pub(crate) fn new(resolver: impl WorkspaceResolver) -> Self {
        Self {
            resolver: Arc::new(resolver),
            capacity: Arc::new(Semaphore::new(MAX_WORKSPACE_STREAMS)),
            managed: Arc::default(),
        }
    }
}

impl ProtocolHandler for RemoteExecHandler {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let resolver = Arc::clone(&self.resolver);
        let peer = DeviceId(session.peer().to_bytes());
        let capacity = Arc::clone(&self.capacity);
        let managed = Arc::clone(&self.managed);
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
                        let managed = Arc::clone(&managed);
                        streams.spawn(async move {
                            let _ = serve_workspace(send, recv, peer, resolver.as_ref(), managed.as_ref(), permit).await;
                        });
                    }
                    Some(_) = streams.join_next() => {}
                }
            }
        })
    }
}

async fn receive_target(recv: &mut RecvStream) -> Result<ExecTarget> {
    let len = recv.read_u32().await? as usize;
    if len > MAX_TARGET_LEN {
        return Err(SandboxError::Overflow);
    }
    let mut target = vec![0; len];
    recv.read_exact(&mut target).await?;
    ExecTarget::decode(target.into())
}

async fn serve_workspace(
    send: SendStream,
    mut recv: RecvStream,
    peer: DeviceId,
    resolver: &dyn WorkspaceResolver,
    managed: &ManagedExecutions,
    permit: OwnedSemaphorePermit,
) -> Result<()> {
    let admission = io_timeout(async {
        let target = receive_target(&mut recv).await?;
        let workspace = resolver.resolve(peer, &target).await?;
        Ok((target, workspace.checkout.generation()))
    })
    .await;
    let mut stream = framed(send, recv)?;
    let mut challenge = [0; 32];
    OsRng.fill_bytes(&mut challenge);
    let (target, generation) = match admission {
        Ok((target, generation)) => {
            send_response(
                &mut stream,
                HANDSHAKE_ID,
                WorkspaceResponse::Ready {
                    challenge,
                    generation,
                },
            )
            .await?;
            (target, generation)
        }
        Err(error) => {
            return send_response(
                &mut stream,
                HANDSHAKE_ID,
                WorkspaceResponse::Error(RemoteError::from(&error)),
            )
            .await;
        }
    };

    let mut processes = PtySession::new(permit);
    let mut output = None;
    let mut last_id = HANDSHAKE_ID;
    loop {
        let frame = tokio::select! {
            biased;
            frame = read_frame(&mut stream) => {
                let Some(frame) = frame? else { return Ok(()); };
                frame
            }
            (key, mut push) = poll_fn(|cx| output.as_mut().map_or(
                std::task::Poll::Pending, |connection: &mut OutputConnection| connection.poll_output(cx)
            )) => {
                let workspace = io_timeout(resolver.resolve(peer, &target)).await?;
                if workspace.checkout.generation() != generation {
                    return Err(SandboxError::Invalid("workspace checkout changed"));
                }
                let Some(lease) = workspace.lease.filter(|_| {
                    workspace.mode == target.mode()
                        && workspace.mode != Mode::Plan
                        && workspace.audience != Audience::Explorer
                }) else {
                    return Err(SandboxError::Invalid("managed lease unavailable"));
                };
                let connection = output.as_mut().expect("output requires a managed connection");
                let checkpoint = managed.dispatch(
                    connection,
                    target.workspace(),
                    generation,
                    workspace.executor,
                    lease,
                    RemoteFrame::Request { id: 0, request: RemoteRequest::Poll { key } },
                ).await?;
                if let RemoteFrame::Response { response: RemoteResponse::Error(error), .. } = checkpoint
                    && let RemoteFrame::Push { event, .. } = &mut push
                {
                    *event = RemoteOutputEvent::Error(error);
                }
                drop(workspace.checkout);
                send_frame(&mut stream, ExecFrame::ManagedOutput(push.encode()?)).await?;
                continue;
            }
        };
        let authenticated = frame.authenticate(peer, &target, challenge)?;
        let ExecFrame::Request { id, request, .. } = frame else {
            return Err(SandboxError::Invalid("expected RemoteExec request"));
        };
        if id <= last_id {
            return Err(SandboxError::Invalid(
                "RemoteExec request IDs must increase",
            ));
        }
        last_id = id;

        // Re-resolve the local registration and scope on every effect boundary.
        let workspace = match io_timeout(resolver.resolve(peer, &target)).await {
            Ok(workspace) => workspace,
            Err(error) => {
                send_response(
                    &mut stream,
                    id,
                    WorkspaceResponse::Error(RemoteError::from(&error)),
                )
                .await?;
                return Ok(());
            }
        };
        if workspace.checkout.generation() != generation
            || !authenticated
            || target.mode() != workspace.mode
            || !workspace.permits(&request)
        {
            drop(workspace);
            send_response(
                &mut stream,
                id,
                WorkspaceResponse::Error(RemoteError::Unauthorized),
            )
            .await?;
            return Ok(());
        }
        if let WorkspaceRequest::Managed(wire) = request {
            // Managed dispatch owns the process independently of the transport.
            let lease = workspace
                .lease
                .ok_or(SandboxError::Invalid("managed lease unavailable"))?;
            let connection =
                output.get_or_insert_with(|| OutputConnection::new(target.scope(), lease.epoch));
            let response = managed
                .dispatch(
                    connection,
                    target.workspace(),
                    generation,
                    workspace.executor,
                    lease,
                    RemoteFrame::decode(wire)?,
                )
                .await
                .and_then(|frame| frame.encode())
                .map(WorkspaceResponse::Managed)
                .unwrap_or_else(|error| WorkspaceResponse::Error(RemoteError::from(&error)));
            drop(workspace.checkout);
            send_response(&mut stream, id, response).await?;
            continue;
        }
        let (next, response) = tokio::select! {
            biased;
            incoming = stream.recv() => {
                // A lost stream releases its processes even during a request.
                if incoming.map_err(frame_error)?.is_some() {
                    return Err(SandboxError::Invalid("RemoteExec requests must await a response"));
                }
                return Ok(());
            }
            result = processes.dispatch_on_worker(workspace, request) => result?,
        };
        processes = next;
        send_response(&mut stream, id, response).await?;
    }
}

async fn send_response(
    stream: &mut FramedStream,
    id: u64,
    response: WorkspaceResponse,
) -> Result<()> {
    let frame = ExecFrame::Response { id, response };
    let wire = frame.encode().or_else(|error| {
        ExecFrame::Response {
            id,
            response: WorkspaceResponse::Error(RemoteError::from(&error)),
        }
        .encode()
    })?;
    io_timeout(async { stream.send(wire).await.map_err(frame_error) }).await
}

async fn send_frame(stream: &mut FramedStream, frame: ExecFrame) -> Result<()> {
    let wire = frame.encode()?;
    io_timeout(async { stream.send(wire).await.map_err(frame_error) }).await
}

type ProcessKey = (u32, u64);

fn process_key(process: ProcessIdentity) -> ProcessKey {
    (process.pid, process.start_time)
}

struct Pty {
    reader: LocalPtyReader,
    control: LocalPtyControl,
}

struct PtySession {
    children: HashMap<ProcessKey, Pty>,
    terminated: VecDeque<(ProcessKey, ProcessExit)>,
    runtime: Handle,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for PtySession {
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

impl PtySession {
    fn new(permit: OwnedSemaphorePermit) -> Self {
        Self {
            children: HashMap::new(),
            terminated: VecDeque::new(),
            runtime: Handle::current(),
            permit: Some(permit),
        }
    }

    async fn dispatch_on_worker(
        mut self,
        workspace: AvailableWorkspace,
        request: WorkspaceRequest,
    ) -> Result<(Self, WorkspaceResponse)> {
        let runtime = self.runtime.clone();
        let (send, recv) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            // A queued job may start after the peer has closed its stream.
            if send.is_closed() {
                return;
            }
            let response = runtime
                .block_on(self.dispatch(&workspace.executor, request))
                .unwrap_or_else(|error| WorkspaceResponse::Error(RemoteError::from(&error)));
            drop(workspace.checkout);
            let _ = send.send((self, response));
        });
        recv.await.map_err(|error| io::Error::other(error).into())
    }

    async fn dispatch(
        &mut self,
        executor: &LocalExecutor,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse> {
        match request {
            WorkspaceRequest::OpenPty { command, size } => {
                self.reserve_process()?;
                let (reader, control) = executor.open_pty(command, size).await?.into_parts();
                let id = control.identity();
                self.children
                    .insert(process_key(id), Pty { reader, control });
                Ok(WorkspaceResponse::Started(id))
            }
            WorkspaceRequest::ReadFile(path) => match executor.read_file(&path).await {
                Ok(bytes) => Ok(WorkspaceResponse::File(bytes)),
                Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    Ok(WorkspaceResponse::FileMissing)
                }
                Err(error) => Err(error),
            },
            WorkspaceRequest::WriteFile { path, bytes } => {
                executor.write_file(&path, &bytes).await?;
                Ok(WorkspaceResponse::Ack)
            }
            WorkspaceRequest::Glob { root, pattern } => executor
                .glob(&root, &pattern)
                .await
                .map(WorkspaceResponse::Paths),
            WorkspaceRequest::Grep { root, needle } => executor
                .grep(&root, &needle)
                .await
                .map(WorkspaceResponse::Matches),
            WorkspaceRequest::ReadOutput { process, max_bytes } => {
                let reader = &mut self.process(process)?.reader;
                if max_bytes == 0 || max_bytes as usize > MAX_PTY_DATA {
                    return Err(SandboxError::Overflow);
                }
                let mut output = vec![0; max_bytes as usize];
                let count = match reader.read_timeout(&mut output, Duration::from_millis(25)) {
                    Ok(count) => count,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) =>
                    {
                        return Ok(WorkspaceResponse::Running);
                    }
                    Err(error) => return Err(error.into()),
                };
                output.truncate(count);
                Ok(WorkspaceResponse::Output(output.into()))
            }
            WorkspaceRequest::WriteInput { process, bytes } => {
                let count = self.process(process)?.control.write(&bytes)?;
                Ok(WorkspaceResponse::InputWritten(
                    count.try_into().map_err(|_| SandboxError::Overflow)?,
                ))
            }
            WorkspaceRequest::FlushInput(process) => {
                self.process(process)?.control.flush()?;
                Ok(WorkspaceResponse::Ack)
            }
            WorkspaceRequest::TryWait(id) => {
                if let Some(exit) = self.terminated(id) {
                    return Ok(WorkspaceResponse::Exit(exit));
                }
                let exit = self.process(id)?.control.try_wait()?;
                Ok(exit.map_or(WorkspaceResponse::Running, WorkspaceResponse::Exit))
            }
            WorkspaceRequest::Terminate(id) => {
                if self.terminated(id).is_none() {
                    let key = process_key(id);
                    let child = &mut self.process(id)?.control;
                    child.terminate()?;
                    let exit = child.wait()?;
                    self.children.remove(&key);
                    if self.terminated.len() == MAX_PROCESSES {
                        self.terminated.pop_front();
                    }
                    self.terminated.push_back((key, exit));
                }
                Ok(WorkspaceResponse::Ack)
            }
            WorkspaceRequest::Resize { process, size } => {
                self.process(process)?.control.resize(size)?;
                Ok(WorkspaceResponse::Ack)
            }
            WorkspaceRequest::Managed(_) => Err(SandboxError::Unsupported(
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

    fn process(&mut self, id: ProcessIdentity) -> Result<&mut Pty> {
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

    const SCOPE: ScopeId = ScopeId([1; 16]);
    const WORKSPACE: &str = "registered-workspace";
    const SIZE: PtySize = PtySize { rows: 20, cols: 80 };

    fn target(workspace: &str) -> ExecTarget {
        ExecTarget::new(SCOPE, "thread".into(), workspace.into(), Mode::FullAccess).unwrap()
    }

    #[derive(Clone)]
    struct Workspace {
        checkout: Arc<std::sync::RwLock<(String, PathBuf, [u8; 32])>>,
        approver: DeviceId,
        journal: PathBuf,
    }

    impl WorkspaceResolver for Workspace {
        fn resolve<'a>(
            &'a self,
            _peer: DeviceId,
            target: &'a ExecTarget,
        ) -> BoxFuture<'a, Result<AvailableWorkspace>> {
            Box::pin(async move {
                let (id, root, generation) = self.checkout.read().unwrap().clone();
                if target.thread() != "thread"
                    || target.workspace() != id
                    || target.scope() != SCOPE
                {
                    return Err(SandboxError::Invalid("workspace is not registered"));
                }
                let paths = PathPolicy::new([root])?;
                Ok(AvailableWorkspace {
                    checkout: Checkout::Fixture(generation),
                    executor: LocalExecutor::new(paths, PlatformSandbox::None),
                    mode: Mode::FullAccess,
                    audience: Audience::Root,
                    lease: Some(LeaseGrant {
                        host: DeviceId(SigningKey::from_bytes(&[3; 32]).verifying_key().to_bytes()),
                        epoch: 1,
                        now_ms: 1,
                        approvers: [self.approver].into(),
                        journal: self.journal.clone(),
                    }),
                })
            })
        }
    }

    struct Fixture {
        _directory: TempDir,
        root: PathBuf,
        resolver: Workspace,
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
            let base = directory.path().canonicalize().unwrap();
            let root = base.join("project");
            std::fs::create_dir(&root).unwrap();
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
            let resolver = Workspace {
                checkout: Arc::new(std::sync::RwLock::new((
                    WORKSPACE.into(),
                    root.clone(),
                    [1; 32],
                ))),
                approver: DeviceId(authority.verifying_key().to_bytes()),
                journal: base.join("receipts"),
            };
            let router = Router::builder()
                .admission_policy(authorizer.clone())
                .route(EXEC_ALPN, RemoteExecHandler::new(resolver.clone()))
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
                resolver,
                host,
                client,
                authority,
                roster_history,
                authorizer,
                server,
            }
        }

        async fn executor(&self) -> RemoteExecutor {
            RemoteExecutor::connect_tunnel(
                &self.client,
                self.host.addr(),
                target(WORKSPACE),
                SigningKey::from_bytes(&[4; 32]),
            )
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

        async fn restart(&mut self) {
            self.host.close().await;
            self.server.abort();
            let router = Router::builder()
                .admission_policy(self.authorizer.clone())
                .route(EXEC_ALPN, RemoteExecHandler::new(self.resolver.clone()))
                .build();
            self.host = Tunnel::builder(Keypair::from_bytes([3; 32]))
                .without_ice()
                .router(&router)
                .bind()
                .await
                .unwrap();
            let serving = self.host.clone();
            self.server = tokio::spawn(async move { serving.serve(router).await });
        }

        async fn close(self) {
            self.client.close().await;
            self.host.close().await;
            self.server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn signed_roster_workspace_runs_files_and_split_pty() {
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

        assert!(matches!(
            executor.read_file(&fixture.root.join("AGENTS.md")).await,
            Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::NotFound
        ));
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

    fn managed_key(fixture: &Fixture, effect: u8) -> siphon_sandbox::remote::RemoteEffectKey {
        let effect_id = [effect; 16];
        siphon_sandbox::remote::RemoteEffectKey {
            scope_id: SCOPE.0,
            effect_id,
            idempotency_key: octoii_runtime::managed_idempotency_key(
                DeviceId(fixture.host.peer_id().to_bytes()),
                effect_id,
            ),
            fencing_epoch: 1,
        }
    }

    fn sign_launch(
        fixture: &Fixture,
        key: siphon_sandbox::remote::RemoteEffectKey,
        launch: &siphon_sandbox::remote::ManagedLaunch,
    ) -> Bytes {
        use siphon_sandbox::remote::managed_action_digest;
        use siphon_store::SignedApproval;

        let mut approval = SignedApproval {
            version: SignedApproval::VERSION,
            scope_id: SCOPE,
            epoch: key.fencing_epoch,
            effect_id: key.effect_id,
            action_digest: octoii_runtime::remote_exec::checkout_action_digest(
                fixture.resolver.checkout.read().unwrap().2,
                managed_action_digest(&key, launch).unwrap(),
            ),
            expires_at: 1_000,
            writer: DeviceId(fixture.authority.verifying_key().to_bytes()),
            signature: [0; 64],
        };
        approval.sign(&fixture.authority).unwrap();
        approval.encode().unwrap().into()
    }

    async fn wait_for_exit(
        client: &mut impl siphon_sandbox::remote::ManagedExecutor,
        key: siphon_sandbox::remote::RemoteEffectKey,
    ) -> siphon_sandbox::remote::ManagedStatus {
        timeout(Duration::from_secs(5), async {
            loop {
                let status = client.poll(key).await.unwrap();
                if !matches!(
                    status.state,
                    siphon_sandbox::remote::ManagedState::Running(_)
                ) {
                    return status;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn signed_pipes_push_before_exit_and_restore_independent_offsets() {
        use siphon_sandbox::remote::{
            ManagedExecError, ManagedExecutor, ManagedLaunch, ManagedState, OutputStream,
        };

        let mut fixture = Fixture::new().await;
        let executor = fixture.executor().await;
        let mut client = executor.managed().await.unwrap();
        let key = managed_key(&fixture, 7);
        let launch = ManagedLaunch::pipes(fixture.shell(
            "printf before; printf err >&2; while ! test -e go; do /bin/sleep 0.05; done; printf x >> managed.txt; printf after; printf second >&2",
        ));
        let approval = sign_launch(&fixture, key, &launch);
        let unrelated = ManagedLaunch::pipes(fixture.shell("printf unrelated"));
        assert!(matches!(
            client.start(key, unrelated, approval.clone()).await,
            Err(ManagedExecError::Remote(RemoteError::Unauthorized))
        ));
        let running = client
            .start(key, launch.clone(), approval.clone())
            .await
            .unwrap();
        assert!(matches!(running.state, ManagedState::Running(_)));

        client
            .subscribe_output(key, OutputStream::Stdout, 0, 1, 6)
            .await
            .unwrap();
        client
            .subscribe_output(key, OutputStream::Stderr, 0, 2, 3)
            .await
            .unwrap();
        let mut output = [Vec::new(), Vec::new()];
        timeout(Duration::from_secs(3), async {
            while output[0].len() < 6 || output[1].len() < 3 {
                let push = poll_fn(|cx| client.poll_output(cx)).await.unwrap();
                let RemoteOutputEvent::Chunk(chunk) = push.event else {
                    panic!("expected output, got {:?}", push.event);
                };
                assert!(!chunk.eof);
                let index = (push.subscription - 1) as usize;
                assert_eq!(chunk.offset, output[index].len() as u64);
                output[index].extend_from_slice(&chunk.data);
            }
        })
        .await
        .unwrap();
        assert_eq!(output, [b"before".to_vec(), b"err".to_vec()]);
        assert!(!fixture.root.join("managed.txt").exists());
        assert_eq!(client.poll(key).await.unwrap().state, running.state);

        std::fs::write(fixture.root.join("go"), []).unwrap();
        let finished = wait_for_exit(&mut client, key).await;
        assert!(matches!(
            finished.state,
            ManagedState::Exited {
                exit: ProcessExit { code: Some(0), .. },
                ..
            }
        ));
        assert_eq!(
            client
                .read_output(key, OutputStream::Stdout, 6, 16)
                .await
                .unwrap()
                .data,
            "after"
        );
        assert_eq!(
            client
                .read_output(key, OutputStream::Stderr, 3, 16)
                .await
                .unwrap()
                .data,
            "second"
        );
        assert_eq!(
            std::fs::read(fixture.root.join("managed.txt")).unwrap(),
            b"x"
        );

        fixture.restart().await;
        let reconnected = fixture.executor().await;
        let mut recovered = reconnected.managed().await.unwrap();
        assert_eq!(recovered.attach(key).await.unwrap(), finished);
        assert_eq!(
            recovered.start(key, launch, approval).await.unwrap(),
            finished
        );
        for (stream, consumed, watermark) in
            [(OutputStream::Stdout, 6, 11), (OutputStream::Stderr, 3, 9)]
        {
            let chunk = recovered
                .read_output(key, stream, consumed, 16)
                .await
                .unwrap();
            assert_eq!(
                (chunk.base_offset, chunk.offset, chunk.next_offset),
                (watermark, watermark, watermark)
            );
            assert!(chunk.eof);
            assert!(chunk.data.is_empty());
        }
        assert_eq!(
            std::fs::read(fixture.root.join("managed.txt")).unwrap(),
            b"x"
        );
        fixture.close().await;
    }

    #[tokio::test]
    async fn relocation_fences_the_old_stream_and_preserves_receipt_ownership_across_restart() {
        use siphon_sandbox::remote::{ManagedExecutor, ManagedLaunch};

        let mut fixture = Fixture::new().await;
        let previous = fixture.root.clone();
        let mut old = fixture.executor().await.managed().await.unwrap();
        let first = managed_key(&fixture, 51);
        let launch = ManagedLaunch::pipes(fixture.shell("printf x >> runs"));
        let proof = sign_launch(&fixture, first, &launch);
        old.start(first, launch.clone(), proof.clone())
            .await
            .unwrap();
        let receipt = wait_for_exit(&mut old, first).await;
        let unused = managed_key(&fixture, 54);
        let unused_launch = ManagedLaunch::pipes(fixture.shell("printf stale >> runs"));
        let stale_proof = sign_launch(&fixture, unused, &unused_launch);

        // A replacement at the same path needs a new approval even on a fresh stream.
        fixture.resolver.checkout.write().unwrap().2 = [2; 32];
        let mut replacement = fixture.executor().await.managed().await.unwrap();
        assert!(
            replacement
                .start(unused, unused_launch, stale_proof)
                .await
                .is_err()
        );
        assert_eq!(replacement.attach(first).await.unwrap(), receipt);

        fixture.root = previous.with_file_name("moved");
        std::fs::create_dir(&fixture.root).unwrap();
        *fixture.resolver.checkout.write().unwrap() =
            (WORKSPACE.into(), fixture.root.clone(), [3; 32]);
        let second = managed_key(&fixture, 52);
        let moved_launch = ManagedLaunch::pipes(fixture.shell("printf y >> runs"));
        let moved_proof = sign_launch(&fixture, second, &moved_launch);
        assert!(
            old.start(second, moved_launch.clone(), moved_proof.clone())
                .await
                .is_err()
        );
        let mut moved = fixture.executor().await.managed().await.unwrap();
        assert_eq!(moved.attach(first).await.unwrap(), receipt);
        assert!(moved.start(first, launch, proof).await.is_err());
        moved
            .start(second, moved_launch, moved_proof)
            .await
            .unwrap();
        wait_for_exit(&mut moved, second).await;
        assert_eq!(std::fs::read(previous.join("runs")).unwrap(), b"x");
        assert_eq!(std::fs::read(fixture.root.join("runs")).unwrap(), b"y");

        fixture.restart().await;
        let mut moved = fixture.executor().await.managed().await.unwrap();
        assert_eq!(moved.attach(first).await.unwrap(), receipt);
        let stdout = moved
            .read_output(first, siphon_sandbox::remote::OutputStream::Stdout, 0, 16)
            .await
            .unwrap();
        assert!(stdout.eof);
        assert_eq!(stdout.total_bytes, receipt.output.stdout_bytes);

        *fixture.resolver.checkout.write().unwrap() =
            ("another".into(), fixture.root.clone(), [4; 32]);
        let other = RemoteExecutor::connect_tunnel(
            &fixture.client,
            fixture.host.addr(),
            target("another"),
            SigningKey::from_bytes(&[4; 32]),
        )
        .await
        .unwrap();
        let mut other = other.managed().await.unwrap();
        assert!(other.attach(first).await.is_err());
        let third = managed_key(&fixture, 53);
        let launch = ManagedLaunch::pipes(fixture.shell("printf z >> runs"));
        let proof = sign_launch(&fixture, third, &launch);
        other.start(third, launch, proof).await.unwrap();
        wait_for_exit(&mut other, third).await;
        assert_eq!(std::fs::read(fixture.root.join("runs")).unwrap(), b"yz");
        fixture.close().await;
    }

    #[tokio::test]
    async fn signed_pty_binds_size_and_reaps_only_the_recorded_identity() {
        use siphon_sandbox::remote::{
            ManagedExecError, ManagedExecutor, ManagedLaunch, ManagedState, OutputStream,
        };

        let mut fixture = Fixture::new().await;
        let executor = fixture.executor().await;
        let mut client = executor.managed().await.unwrap();
        let key = managed_key(&fixture, 8);
        let command = fixture
            .shell(r#"printf ready; IFS= read -r line; printf '<%s>' "$line"; exec /bin/sleep 60"#);
        let launch = ManagedLaunch::pty(command.clone(), SIZE);
        let approval = sign_launch(&fixture, key, &launch);
        for changed in [
            ManagedLaunch::pty(
                command.clone(),
                PtySize {
                    cols: SIZE.cols + 1,
                    ..SIZE
                },
            ),
            ManagedLaunch::pipes(command),
        ] {
            assert!(matches!(
                client.start(key, changed, approval.clone()).await,
                Err(ManagedExecError::Remote(RemoteError::Unauthorized))
            ));
        }
        let started = client.start(key, launch, approval).await.unwrap();
        let ManagedState::Running(identity) = started.state else {
            panic!("PTY did not start");
        };
        client
            .subscribe_output(key, OutputStream::Terminal, 0, 1, 1024)
            .await
            .unwrap();
        let mut terminal = Vec::new();
        timeout(Duration::from_secs(3), async {
            while !terminal.ends_with(b"ready") {
                let push = poll_fn(|cx| client.poll_output(cx)).await.unwrap();
                let RemoteOutputEvent::Chunk(chunk) = push.event else {
                    panic!("expected PTY output");
                };
                terminal.extend_from_slice(&chunk.data);
            }
        })
        .await
        .unwrap();
        client
            .resize(
                key,
                PtySize {
                    rows: 40,
                    cols: 100,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            client
                .write_stdin(key, Bytes::from_static(b"hello\n"))
                .await
                .unwrap(),
            6
        );
        let updated = timeout(Duration::from_secs(3), async {
            loop {
                let push = poll_fn(|cx| client.poll_output(cx)).await.unwrap();
                let RemoteOutputEvent::Chunk(chunk) = push.event else {
                    panic!("expected PTY output");
                };
                terminal.extend_from_slice(&chunk.data);
                if terminal.ends_with(b"<hello>") {
                    return chunk.next_offset;
                }
            }
        })
        .await
        .unwrap();
        assert!(updated > 5);

        let changed = ProcessIdentity {
            start_time: identity.start_time + 1,
            ..identity
        };
        assert!(matches!(
            client.reap(key, changed).await,
            Err(ManagedExecError::Remote(RemoteError::ProcessChanged))
        ));
        let receipt = client.reap(key, identity).await.unwrap();
        assert_eq!(receipt.state, ManagedState::Reaped(identity));
        assert_eq!(receipt.output.terminal_bytes, updated);
        fixture.restart().await;
        let mut recovered = fixture.executor().await.managed().await.unwrap();
        assert_eq!(recovered.attach(key).await.unwrap(), receipt);
        assert_eq!(recovered.reap(key, identity).await.unwrap(), receipt);
        let final_chunk = recovered
            .read_output(key, OutputStream::Terminal, updated, 16)
            .await
            .unwrap();
        assert_eq!(final_chunk.next_offset, updated);
        assert!(final_chunk.eof);
        fixture.close().await;
    }

    #[tokio::test]
    async fn restart_reconciles_a_running_pty_with_its_recorded_identity_and_cursor() {
        use siphon_sandbox::remote::{ManagedExecutor, ManagedLaunch, ManagedState, OutputStream};

        let mut fixture = Fixture::new().await;
        let executor = fixture.executor().await;
        let mut client = executor.managed().await.unwrap();
        let key = managed_key(&fixture, 9);
        let launch = ManagedLaunch::pty(
            fixture.shell("printf x >> launches; printf ready; exec /bin/sleep 60"),
            SIZE,
        );
        let proof = sign_launch(&fixture, key, &launch);
        let started = client
            .start(key, launch.clone(), proof.clone())
            .await
            .unwrap();
        let ManagedState::Running(identity) = started.state else {
            panic!("PTY did not start");
        };
        client
            .subscribe_output(key, OutputStream::Terminal, 0, 1, 1024)
            .await
            .unwrap();
        let cursor = timeout(Duration::from_secs(5), async {
            let mut bytes = Vec::new();
            loop {
                let output = poll_fn(|cx| client.poll_output(cx)).await.unwrap();
                let RemoteOutputEvent::Chunk(chunk) = output.event else {
                    panic!("expected terminal output");
                };
                bytes.extend_from_slice(&chunk.data);
                if bytes.ends_with(b"ready") {
                    return chunk.next_offset;
                }
            }
        })
        .await
        .unwrap();
        // The push itself must checkpoint its watermark before it reaches the client.
        fixture.restart().await;
        let mut recovered = fixture.executor().await.managed().await.unwrap();
        let orphan = recovered.attach(key).await.unwrap();
        assert_eq!(orphan.state, ManagedState::Orphaned(identity));
        assert_eq!(orphan.output.terminal_bytes, cursor);
        let resumed = recovered
            .read_output(key, OutputStream::Terminal, cursor, 16)
            .await
            .unwrap();
        assert_eq!(resumed.next_offset, cursor);
        assert!(resumed.eof);
        assert_eq!(recovered.start(key, launch, proof).await.unwrap(), orphan);
        assert_eq!(std::fs::read(fixture.root.join("launches")).unwrap(), b"x");
        fixture.close().await;
    }

    #[tokio::test]
    async fn rejects_unknown_workspace_and_peers_without_write_permission() {
        let fixture = Fixture::new().await;
        let error = RemoteExecutor::connect_tunnel(
            &fixture.client,
            fixture.host.addr(),
            target(fixture.root.to_str().unwrap()),
            SigningKey::from_bytes(&[4; 32]),
        )
        .await;
        assert!(
            matches!(error, Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput)
        );

        let forged = ExecTarget::new(
            SCOPE,
            "other-thread".into(),
            WORKSPACE.into(),
            Mode::FullAccess,
        )
        .unwrap();
        let error = RemoteExecutor::connect_tunnel(
            &fixture.client,
            fixture.host.addr(),
            forged,
            SigningKey::from_bytes(&[4; 32]),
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
                RemoteExecutor::connect_tunnel(
                    &peer,
                    fixture.host.addr(),
                    target(WORKSPACE),
                    SigningKey::from_bytes(&seed)
                )
                .await
                .is_err()
            );
            peer.close().await;
        }
        fixture.close().await;
    }

    async fn read_response(stream: &mut FramedStream, expected: u64) -> Result<WorkspaceResponse> {
        match read_frame(stream).await? {
            Some(ExecFrame::Response { id, response }) if id == expected => Ok(response),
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
        send.write_all(&((MAX_TARGET_LEN + 1) as u32).to_be_bytes())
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
        assert_eq!(response, WorkspaceResponse::Error(RemoteError::Overflow));

        let (send, recv) = session.open_bi().await.unwrap();
        let mut stream = framed(send, recv).unwrap();
        stream.send(Bytes::from_static(&[0xff])).await.unwrap();
        assert!(matches!(
            read_response(&mut stream, HANDSHAKE_ID).await.unwrap(),
            WorkspaceResponse::Error(RemoteError::Invalid(_))
        ));

        let (send, recv) = session.open_bi().await.unwrap();
        let mut stream = framed(send, recv).unwrap();
        stream
            .send(target(WORKSPACE).encode().unwrap())
            .await
            .unwrap();
        assert!(matches!(
            read_response(&mut stream, HANDSHAKE_ID).await.unwrap(),
            WorkspaceResponse::Ready { .. }
        ));
        let request = ExecFrame::Request {
            origin_fence: None,
            id: 1,
            request: WorkspaceRequest::Glob {
                root: fixture.root.clone(),
                pattern: "*.txt".into(),
            },
        }
        .encode()
        .unwrap();
        stream.send(request.clone()).await.unwrap();
        assert_eq!(
            read_response(&mut stream, 1).await.unwrap(),
            WorkspaceResponse::Paths(Vec::new())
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
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("remote process should be terminated and reaped");
    }

    #[tokio::test]
    async fn revoking_roster_member_disconnects_and_reaps_the_workspace() {
        let mut fixture = Fixture::new().await;
        let executor = fixture.executor().await;
        let child = executor
            .open_pty(fixture.shell("exec /bin/sleep 60"), SIZE)
            .await
            .unwrap()
            .into_parts()
            .1;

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
            RemoteExecutor::connect_tunnel(
                &fixture.client,
                fixture.host.addr(),
                target(WORKSPACE),
                SigningKey::from_bytes(&[4; 32])
            )
            .await
            .is_err()
        );
        fixture.close().await;
    }
}
