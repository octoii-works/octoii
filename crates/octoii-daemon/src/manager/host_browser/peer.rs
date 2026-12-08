//! One authenticated PQC stream per peer-owned Host Browser.

use std::{io, time::Duration};

use bytes::Bytes;
use octoii_core::{AccessMode, WorkspaceRegistration};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{MissedTickBehavior, interval},
};

use super::*;
use crate::{
    exec_peer::{ExecConnection, ExecEndpoint, ExecPeerError},
    manager::{browser_auth::confined_uploads, browser_port::published_browser_ports, pty},
    state::host_error,
};

pub(crate) const HOST_BROWSER_TAG: &[u8] = b"octoii/exec/v1/host-browser\0";
const OPEN_BYTES: usize = 8 * 1024;
const COMMAND_BYTES: usize = 32 * 1024;
const REPLY_BYTES: usize = 384 * 1024;
const GRANT_INTERVAL: Duration = Duration::from_secs(1);
const DIAL_LIMIT: Duration = Duration::from_secs(12);
const MAX_PUBLISHED_PORTS: usize = 16;

#[derive(Serialize, Deserialize)]
struct Open {
    scope: Scope,
    target: BrowserTarget,
    viewport: Option<BrowserViewport>,
}

#[derive(Serialize, Deserialize)]
struct Request {
    sequence: u64,
    command: Command,
}

#[derive(Serialize, Deserialize)]
enum Command {
    Observe(ObserveOptions),
    Act(BrowserOp),
    Close,
}

#[derive(Serialize, Deserialize)]
struct Response {
    sequence: u64,
    reply: Reply,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Opened,
    Observed {
        view: Box<PageView>,
        capture: Option<Capture>,
    },
    Acted(PageState),
    Closed,
    Denied,
    Error(BrowserError),
}

pub(super) struct RemoteChrome {
    commands: mpsc::Sender<Call>,
    task: JoinHandle<()>,
}

struct Call {
    command: Command,
    result: oneshot::Sender<Result<Reply>>,
}

impl RemoteChrome {
    pub(super) async fn open(
        endpoint: &ExecEndpoint,
        scope: Scope,
        target: BrowserTarget,
        viewport: Option<BrowserViewport>,
    ) -> Result<Self> {
        peer_port(scope, &target)?;
        let mut connection = timeout(DIAL_LIMIT, endpoint.dial(scope.executor))
            .await
            .map_err(|_| unavailable())?
            .map_err(peer_error)?;
        let mut opening = HOST_BROWSER_TAG.to_vec();
        opening.extend(serialize(
            &Open {
                scope,
                target,
                viewport,
            },
            OPEN_BYTES,
        )?);
        match timeout(OPEN_LIMIT, async {
            connection.send(opening.into()).await.map_err(peer_error)?;
            receive_reply(&mut connection, 0).await
        })
        .await
        .map_err(|_| unavailable())??
        {
            Reply::Opened => (),
            _ => return Err(unavailable()),
        }
        let (commands, incoming) = mpsc::channel(1);
        let task = tokio::task::spawn_local(drive(connection, incoming));
        Ok(Self { commands, task })
    }

    async fn call(&mut self, command: Command) -> Result<Reply> {
        let (result, received) = oneshot::channel();
        self.commands
            .send(Call { command, result })
            .await
            .map_err(|_| unknown())?;
        received.await.map_err(|_| unknown())?
    }

    pub(super) fn live(&self) -> bool {
        !self.commands.is_closed() && !self.task.is_finished()
    }

    pub(super) async fn act(&mut self, op: BrowserOp) -> Result<PageState> {
        if matches!(op, BrowserOp::Eval { .. }) {
            return Err(GateError::Unauthorized.into());
        }
        match self.call(Command::Act(op)).await? {
            Reply::Acted(state) => Ok(state),
            _ => Err(unavailable()),
        }
    }

    pub(super) async fn observe(
        &mut self,
        opts: ObserveOptions,
    ) -> Result<(Box<PageView>, Option<Capture>)> {
        match self.call(Command::Observe(opts)).await? {
            Reply::Observed { view, capture } => Ok((view, capture)),
            _ => Err(unavailable()),
        }
    }

    pub(super) async fn close(&mut self) -> Result<()> {
        match self.call(Command::Close).await? {
            Reply::Closed => Ok(()),
            _ => Err(unavailable()),
        }
    }
}

impl Drop for RemoteChrome {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn drive(mut connection: ExecConnection, mut incoming: mpsc::Receiver<Call>) {
    let mut sequence = 1;
    loop {
        let call = tokio::select! {
            call = incoming.recv() => call,
            _ = connection.recv() => return,
        };
        let Some(Call { command, result }) = call else {
            return;
        };
        let closing = matches!(command, Command::Close);
        let (response, ended) = match timeout(ACTION_LIMIT, async {
            let wire = serialize(&Request { sequence, command }, COMMAND_BYTES)?;
            connection.send(wire.into()).await.map_err(peer_error)?;
            read_response(&mut connection, sequence).await
        })
        .await
        {
            Ok(Ok(reply)) => {
                let ended = matches!(reply, Reply::Denied);
                (checked_reply(reply), ended)
            }
            Ok(Err(error)) => (Err(error), true),
            Err(_) => (Err(unavailable()), true),
        };
        if result.send(response).is_err() || closing || ended {
            return;
        }
        sequence += 1;
    }
}

struct IncomingLease {
    keys: Rc<RefCell<BTreeSet<(HostId, BrowserHandle)>>>,
    key: (HostId, BrowserHandle),
    _permit: OwnedSemaphorePermit,
}

impl Drop for IncomingLease {
    fn drop(&mut self) {
        self.keys.borrow_mut().remove(&self.key);
    }
}

impl ProcManager {
    pub(crate) async fn serve_host_browser(
        &self,
        mut connection: ExecConnection,
        bytes: &[u8],
    ) -> io::Result<()> {
        let opening: Open = decode(bytes, OPEN_BYTES)?;
        let scope = opening.scope;
        let port = match peer_port(scope, &opening.target) {
            Ok(port) => port,
            Err(_) => return reply_and_drain(&mut connection, 0, Reply::Denied).await,
        };
        let peer = connection.peer();
        let url = target_url(scope.executor, &opening.target).map_err(io::Error::other)?;
        if let Some(viewport) = opening.viewport {
            viewport.validate().map_err(io::Error::other)?;
        }
        if connection
            .authorize(scope.workspace, scope.generation, AccessMode::Full)
            .is_err()
        {
            return reply_and_drain(&mut connection, 0, Reply::Denied).await;
        }
        let Some((_, ports)) = self
            .registered_browser_ports(peer, scope)
            .await
            .filter(|(_, ports)| ports.contains(&port) && ports.len() <= MAX_PUBLISHED_PORTS)
        else {
            return reply_and_drain(&mut connection, 0, Reply::Denied).await;
        };
        let binding = PeerBinding {
            scope,
            peer,
            primary: port,
            ports,
        };
        let key = (peer, scope.handle);
        let Ok(permit) = self.host_browsers.permit() else {
            return reply_and_drain(
                &mut connection,
                0,
                Reply::Error(BrowserError::HostUnsupported),
            )
            .await;
        };
        if !self.host_browsers.inbound.borrow_mut().insert(key) {
            return reply_and_drain(&mut connection, 0, Reply::Denied).await;
        }
        let _lease = IncomingLease {
            keys: self.host_browsers.inbound.clone(),
            key,
            _permit: permit,
        };
        let deadline = self.now().saturating_add(LEASE_LIMIT_MS);
        let chrome = tokio::select! {
            result = timeout(OPEN_LIMIT, Chrome::open_scoped(&url, opening.viewport, binding.ports.clone())) => result,
            _ = connection.recv() => return Ok(()),
            _ = self.wait_browser_policy(&binding) => return Ok(()),
        };
        let mut chrome = match chrome {
            Ok(Ok(chrome)) => chrome,
            Ok(Err(error)) => {
                return reply_and_drain(
                    &mut connection,
                    0,
                    Reply::Error(public_browser_error(error)),
                )
                .await;
            }
            Err(_) => {
                return reply_and_drain(
                    &mut connection,
                    0,
                    Reply::Error(BrowserError::HostUnsupported),
                )
                .await;
            }
        };
        if self
            .incoming_browser_workspace(&connection, &binding)
            .await
            .is_none()
        {
            return reply_and_drain(&mut connection, 0, Reply::Denied).await;
        }
        send_reply(&mut connection, 0, Reply::Opened).await?;
        let mut target = opening.target;
        let mut sequence = 1;
        loop {
            let idle = self.now().saturating_add(IDLE_LIMIT_MS).min(deadline);
            let bytes = tokio::select! {
                bytes = connection.recv() => bytes.map_err(io::Error::other)?,
                _ = self.clock.sleep_until(idle) => return Ok(()),
                _ = self.wait_browser_policy(&binding) => return Ok(()),
            };
            let Some(bytes) = bytes else { return Ok(()) };
            if self.now() >= idle {
                return Ok(());
            }

            let Request {
                sequence: received,
                command,
            } = decode(&bytes, COMMAND_BYTES)?;
            if received != sequence {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unexpected Host Browser sequence",
                ));
            }
            let Some(workspace) = self.incoming_browser_workspace(&connection, &binding).await
            else {
                return reply_and_drain(&mut connection, sequence, Reply::Denied).await;
            };
            if matches!(command, Command::Close) {
                let reply = match timeout(ACTION_LIMIT, chrome.close()).await {
                    Ok(Ok(())) => Reply::Closed,
                    Ok(Err(error)) => Reply::Error(public_browser_error(error)),
                    Err(_) => return Ok(()),
                };
                return reply_and_drain(&mut connection, sequence, reply).await;
            }

            let result = tokio::select! {
                result = timeout(ACTION_LIMIT, self.peer_browser_action(&mut chrome, &mut target, &binding, &workspace, command)) => result,
                _ = self.clock.sleep_until(deadline) => return Ok(()),
                _ = connection.recv() => return Ok(()),
                _ = self.wait_browser_policy(&binding) => return Ok(()),
            };
            if self
                .incoming_browser_workspace(&connection, &binding)
                .await
                .is_none()
            {
                return reply_and_drain(&mut connection, sequence, Reply::Denied).await;
            }
            let reply = match result {
                Ok(Ok(reply)) => reply,
                Ok(Err(octoii_client::rpc::RpcError::Gate(GateError::Browser(error)))) => {
                    Reply::Error(public_browser_error(error))
                }
                Ok(Err(_)) => {
                    return reply_and_drain(&mut connection, sequence, Reply::Denied).await;
                }
                Err(_) => return Ok(()),
            };
            send_reply(&mut connection, sequence, reply).await?;
            sequence += 1;
        }
    }

    async fn peer_browser_action(
        &self,
        chrome: &mut Chrome,
        target: &mut BrowserTarget,
        binding: &PeerBinding,
        workspace: &WorkspaceRegistration,
        command: Command,
    ) -> Result<Reply> {
        let PeerBinding { scope, peer, .. } = binding;
        let scope = *scope;
        let peer = *peer;
        match command {
            Command::Observe(opts) => {
                let mut view = Box::new(
                    chrome
                        .observe(opts.after)
                        .await
                        .map_err(BrowserFailure::into_gate)?,
                );
                let observed = sanitize_host_view(&mut view, target);
                let capture = if opts.screenshot {
                    if observed.is_none() {
                        return Err(BrowserError::CaptureUnavailable.into_gate());
                    }
                    let png = chrome
                        .screenshot()
                        .await
                        .map_err(BrowserFailure::into_gate)?;
                    let pointer = self
                        .cache_host_browser_capture(
                            scope.handle.session,
                            scope.workspace,
                            scope.generation,
                            peer,
                            &png,
                        )
                        .await?;
                    Some(Capture {
                        pointer,
                        width: png.width,
                        height: png.height,
                    })
                } else {
                    None
                };
                Ok(Reply::Observed { view, capture })
            }
            Command::Act(op) => {
                let next = peer_action_target(binding, &op)?.cloned();
                let state = match op {
                    BrowserOp::Upload { target, paths } => {
                        let workspace = workspace.clone();
                        let files = tokio::task::spawn_blocking(move || {
                            confined_uploads(&workspace, &paths)
                        })
                        .await
                        .map_err(host_error)??;
                        if self.browser_port_workspace(binding).await.is_none() {
                            return Err(GateError::Unauthorized.into());
                        }
                        chrome
                            .upload(&target, files)
                            .await
                            .map_err(BrowserFailure::into_gate)?
                    }
                    op => chrome
                        .act(engine_action(scope.executor, op)?)
                        .await
                        .map_err(BrowserFailure::into_gate)?,
                };
                if let Some(next) = next {
                    *target = next;
                }
                Ok(Reply::Acted(project_host_state(state, target)))
            }
            Command::Close => unreachable!("close handled by the stream owner"),
        }
    }

    async fn incoming_browser_workspace(
        &self,
        connection: &ExecConnection,
        binding: &PeerBinding,
    ) -> Option<WorkspaceRegistration> {
        let scope = binding.scope;
        connection
            .authorize(scope.workspace, scope.generation, AccessMode::Full)
            .ok()?;
        self.browser_port_workspace(binding).await
    }

    async fn registered_browser_ports(
        &self,
        peer: HostId,
        scope: Scope,
    ) -> Option<(WorkspaceRegistration, BTreeSet<u16>)> {
        let state = self.state.lock().await;
        let workspace = state.kernel.workspace(scope.workspace)?;
        if scope.executor != state.kernel.host()
            || peer == scope.executor
            || scope.handle.session.0 == [0; 16]
            || scope.handle.id == [0; 16]
            || scope.generation == 0
            || workspace.generation != scope.generation
            || pty::workspace_identity(&workspace.root).ok() != Some(workspace.identity)
        {
            return None;
        }
        let ports =
            published_browser_ports(&state.profile_root, peer, scope.workspace, scope.generation)?;
        Some((workspace.clone(), ports))
    }

    async fn browser_port_workspace(&self, binding: &PeerBinding) -> Option<WorkspaceRegistration> {
        let (workspace, current) = self
            .registered_browser_ports(binding.peer, binding.scope)
            .await?;
        binding.ports.is_subset(&current).then_some(workspace)
    }

    async fn wait_browser_policy(&self, binding: &PeerBinding) {
        let mut ticks = interval(GRANT_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ticks.tick().await;
        loop {
            ticks.tick().await;
            if self.browser_port_workspace(binding).await.is_none() {
                return;
            }
        }
    }
}

struct PeerBinding {
    scope: Scope,
    peer: HostId,
    primary: u16,
    ports: BTreeSet<u16>,
}

fn peer_port(scope: Scope, target: &BrowserTarget) -> Result<u16> {
    target.validate().map_err(BrowserFailure::into_gate)?;
    match target {
        BrowserTarget::HostPort { host, port, .. } if *host == scope.executor => Ok(*port),
        _ => Err(GateError::Unauthorized.into()),
    }
}

fn peer_action_target<'a>(
    binding: &PeerBinding,
    op: &'a BrowserOp,
) -> Result<Option<&'a BrowserTarget>> {
    op.validate().map_err(BrowserFailure::into_gate)?;
    match op {
        BrowserOp::Navigate { target } if peer_port(binding.scope, target)? == binding.primary => {
            Ok(Some(target))
        }
        BrowserOp::Navigate { .. } | BrowserOp::Eval { .. } => Err(GateError::Unauthorized.into()),
        BrowserOp::Upload { .. } if binding.scope.owner != BrowserOwner::Human => {
            Err(GateError::Unauthorized.into())
        }
        _ => Ok(None),
    }
}

fn public_browser_error(error: BrowserError) -> BrowserError {
    match error {
        BrowserError::Driver(_) | BrowserError::InvalidRequest(_) => {
            BrowserError::Driver("peer Host browser could not perform the request".into())
        }
        error => error,
    }
}

async fn reply_and_drain(
    connection: &mut ExecConnection,
    sequence: u64,
    reply: Reply,
) -> io::Result<()> {
    send_reply(connection, sequence, reply).await?;
    let _ = timeout(Duration::from_secs(2), connection.recv()).await;
    Ok(())
}

async fn send_reply(
    connection: &mut ExecConnection,
    sequence: u64,
    reply: Reply,
) -> io::Result<()> {
    let wire = serialize(&Response { sequence, reply }, REPLY_BYTES).map_err(io::Error::other)?;
    timeout(ACTION_LIMIT, connection.send(wire.into()))
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)
}

async fn read_response(connection: &mut ExecConnection, sequence: u64) -> Result<Reply> {
    let bytes: Bytes = connection
        .recv()
        .await
        .map_err(peer_error)?
        .ok_or_else(unknown)?;
    let response: Response = decode(&bytes, REPLY_BYTES).map_err(host_error)?;
    if response.sequence != sequence {
        return Err(unavailable());
    }
    Ok(response.reply)
}

async fn receive_reply(connection: &mut ExecConnection, sequence: u64) -> Result<Reply> {
    checked_reply(read_response(connection, sequence).await?)
}

fn checked_reply(reply: Reply) -> Result<Reply> {
    match reply {
        Reply::Denied => Err(GateError::Unauthorized.into()),
        Reply::Error(error) => Err(error.into_gate()),
        reply => Ok(reply),
    }
}

fn peer_error(error: ExecPeerError) -> octoii_client::rpc::RpcError {
    match error {
        ExecPeerError::Unauthorized | ExecPeerError::WrongPeer => GateError::Unauthorized.into(),
        _ => unavailable(),
    }
}

fn serialize(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let bytes = postcard::to_stdvec(value).map_err(host_error)?;
    if bytes.len() > limit {
        return Err(
            BrowserError::InvalidRequest("Host browser frame exceeds its limit".into()).into_gate(),
        );
    }
    Ok(bytes)
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8], limit: usize) -> io::Result<T> {
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Host browser frame exceeds its limit",
        ));
    }
    let (value, remaining) = postcard::take_from_bytes(bytes).map_err(io::Error::other)?;
    if !remaining.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing Host browser frame bytes",
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::files;
    use octoii_core::{ProcId, ProcInstance};

    fn binding(owner: BrowserOwner) -> PeerBinding {
        PeerBinding {
            scope: Scope {
                executor: HostId([1; 32]),
                handle: BrowserHandle {
                    session: SessionId([2; 16]),
                    id: [3; 16],
                },
                workspace: WorkspaceId([4; 16]),
                generation: 7,
                owner,
            },
            peer: HostId([5; 32]),
            primary: 3000,
            ports: [3000, 3001].into(),
        }
    }

    #[test]
    fn peer_actions_pin_top_level_and_deny_eval_and_agent_upload() {
        let agent = BrowserOwner::Proc(ProcInstance {
            proc_id: ProcId([6; 16]),
            instance_gen: 1,
        });
        let peer = binding(agent);
        let navigate = |host, port| BrowserOp::Navigate {
            target: BrowserTarget::HostPort {
                host,
                port,
                path: "/settings".into(),
            },
        };
        let host = peer.scope.executor;
        assert!(
            peer_action_target(&peer, &navigate(host, 3000))
                .unwrap()
                .is_some()
        );
        assert!(peer_action_target(&peer, &navigate(host, 3001)).is_err());
        assert!(peer_action_target(&peer, &navigate(peer.peer, 3000)).is_err());
        assert!(
            peer_action_target(
                &peer,
                &BrowserOp::Navigate {
                    target: BrowserTarget::Url("http://127.0.0.1:3000/".into()),
                }
            )
            .is_err()
        );
        assert!(peer_action_target(&peer, &BrowserOp::Eval { expr: "1".into() }).is_err());
        let upload = BrowserOp::Upload {
            target: "input-1".into(),
            paths: vec!["fixture.txt".into()],
        };
        assert!(peer_action_target(&peer, &upload).is_err());
        assert!(peer_action_target(&binding(BrowserOwner::Human), &upload).is_ok());
    }

    #[test]
    fn secondary_ports_match_exact_published_grant_and_revocation() {
        let binding = binding(BrowserOwner::Human);
        let dir = tempfile::tempdir().unwrap();
        let publication = dir.path().join("browser-ports.json");
        let rule = |peer: HostId, workspace: WorkspaceId, generation: u64, port: u16| {
            serde_json::json!({
                "peer": peer.to_string(), "workspace": workspace.to_string(),
                "generation": generation, "port": port
            })
        };
        let scope = binding.scope;
        let primary = rule(binding.peer, scope.workspace, scope.generation, 3000);
        let secondary = rule(binding.peer, scope.workspace, scope.generation, 3001);
        let wrong_peer = rule(HostId([7; 32]), scope.workspace, scope.generation, 3002);
        let wrong_scope = rule(binding.peer, WorkspaceId([8; 16]), scope.generation, 3003);
        let stale = rule(binding.peer, scope.workspace, scope.generation - 1, 3004);
        files::publish(
            &publication,
            &serde_json::to_vec(&[primary.clone(), secondary, wrong_peer, wrong_scope, stale])
                .unwrap(),
        )
        .unwrap();
        let ports = || {
            published_browser_ports(dir.path(), binding.peer, scope.workspace, scope.generation)
                .unwrap()
        };
        assert_eq!(ports(), binding.ports);
        files::publish(&publication, &serde_json::to_vec(&[primary]).unwrap()).unwrap();
        assert!(!binding.ports.is_subset(&ports()));
    }

    #[test]
    fn browser_wire_rejects_trailing_or_oversized_frames() {
        let mut wire = serialize(
            &Request {
                sequence: 7,
                command: Command::Close,
            },
            COMMAND_BYTES,
        )
        .unwrap();
        let request: Request = decode(&wire, COMMAND_BYTES).unwrap();
        assert_eq!(request.sequence, 7);
        wire.push(0);
        assert!(decode::<Request>(&wire, COMMAND_BYTES).is_err());
        assert!(decode::<Request>(&vec![0; COMMAND_BYTES + 1], COMMAND_BYTES).is_err());
    }
}

#[cfg(test)]
mod fixture;
