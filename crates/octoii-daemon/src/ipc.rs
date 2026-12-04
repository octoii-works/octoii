//! Local control requests and transient events on the resident daemon socket.
use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use nix::unistd::geteuid;
use octoii_client::{
    RuntimeEvent, RuntimeOp, RuntimeReply,
    ipc::{
        ApprovalPresenceError, DAEMON_PROTOCOL_VERSION, DaemonStatus, SOCKET_NAME, VaultInput,
        VaultOp, WireReply, read_frame, write_frame,
    },
    reactive::ReactiveStore,
};
use octoii_core::{
    agent::{ApprovalKind, SecretRequestMode},
    stream::{LiveRecvError, LiveSubscription},
};
use octoii_runtime::hosting::{Node, execute_resident_op, execute_resident_vault};
use siphon_store::{RefWatch, RefWatchUpdate};
use tokio::{
    io::{AsyncReadExt, AsyncWrite},
    net::{UnixListener, UnixStream},
    sync::watch,
    task::JoinSet,
    time::timeout,
};

use crate::{Result, approval_presence::ApprovalPresence, codemode::CodemodeTokens};

const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct LocalListener {
    listener: UnixListener,
    socket: SocketFile,
}

impl LocalListener {
    pub(crate) async fn bind(path: PathBuf) -> io::Result<Self> {
        let uid = geteuid().as_raw();
        remove_stale_socket(&path, uid).await?;
        let listener = UnixListener::bind(&path)?;
        let socket = SocketFile {
            identity: SocketIdentity::read(&path, uid)?,
            path,
        };
        fs::set_permissions(&socket.path, fs::Permissions::from_mode(0o600))?;
        Ok(Self { listener, socket })
    }

    pub(crate) async fn accept(&self) -> io::Result<UnixStream> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            match verify_peer(&stream, self.socket.identity.uid) {
                Ok(()) => return Ok(stream),
                Err(error) => tracing::debug!(%error, "rejected IPC peer"),
            }
        }
    }
}

pub(crate) struct IpcServer(LocalListener);

impl IpcServer {
    pub(crate) async fn bind(directory: &Path) -> io::Result<Self> {
        Ok(Self(
            LocalListener::bind(directory.join(SOCKET_NAME)).await?,
        ))
    }

    pub(crate) async fn serve(
        self,
        node: Rc<Node>,
        peer_paths: ReactiveStore,
        approval_presence: Rc<ApprovalPresence>,
        code_mode: Rc<CodemodeTokens>,
        mut shutdown: watch::Receiver<()>,
    ) -> Result<()> {
        let (close, closing) = watch::channel(());
        let mut peers = JoinSet::new();
        let result = loop {
            tokio::select! {
                _ = shutdown.changed() => break Ok(()),
                accepted = self.0.accept() => {
                    let stream = match accepted {
                        Ok(accepted) => accepted,
                        Err(error) => break Err(error),
                    };
                    peers.spawn_local(connection(
                        stream,
                        Rc::clone(&node),
                        peer_paths.clone(),
                        Rc::clone(&approval_presence),
                        Rc::clone(&code_mode),
                        closing.clone(),
                    ));
                }
                Some(result) = peers.join_next() => log_connection(result),
            }
        };

        // The close signal interrupts handshakes, presence checks and event streams.
        // An admitted RPC owns its execution independently of the client socket.
        drop(close);
        drop(self);
        while let Some(result) = peers.join_next().await {
            log_connection(result);
        }
        result?;
        Ok(())
    }
}

fn verify_peer(stream: &UnixStream, uid: u32) -> io::Result<()> {
    if stream.peer_cred()?.uid() != uid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "daemon IPC requires the same user ID",
        ));
    }
    Ok(())
}

fn log_connection(result: std::result::Result<io::Result<()>, tokio::task::JoinError>) {
    match result {
        Ok(Err(error))
            if !matches!(
                error.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
            ) =>
        {
            tracing::debug!(%error, "IPC connection stopped");
        }
        Err(error) => tracing::warn!(%error, "IPC connection task failed"),
        _ => {}
    }
}

struct SocketFile {
    path: PathBuf,
    identity: SocketIdentity,
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Err(error) = self.identity.remove(&self.path) {
            tracing::warn!(path = %self.path.display(), %error, "cannot remove daemon socket");
        }
    }
}

struct SocketIdentity {
    uid: u32,
    device: u64,
    inode: u64,
}

impl SocketIdentity {
    fn read(path: &Path, uid: u32) -> io::Result<Self> {
        let info = fs::symlink_metadata(path)?;
        if !info.file_type().is_socket() || info.uid() != uid {
            return Err(io::Error::new(
                ErrorKind::AddrInUse,
                format!(
                    "{} is not a socket owned by the daemon user",
                    path.display()
                ),
            ));
        }
        Ok(Self {
            uid,
            device: info.dev(),
            inode: info.ino(),
        })
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        match fs::symlink_metadata(path) {
            Ok(info)
                if info.file_type().is_socket()
                    && info.uid() == self.uid
                    && info.dev() == self.device
                    && info.ino() == self.inode =>
            {
                match fs::remove_file(path) {
                    Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                    result => result,
                }
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

async fn remove_stale_socket(path: &Path, uid: u32) -> io::Result<()> {
    let identity = match SocketIdentity::read(path, uid) {
        Ok(identity) => identity,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    match timeout(IO_TIMEOUT, UnixStream::connect(path)).await? {
        Ok(_) => Err(io::Error::new(
            ErrorKind::AddrInUse,
            format!("an active daemon is listening on {}", path.display()),
        )),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => identity.remove(path),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

async fn connection(
    mut stream: UnixStream,
    node: Rc<Node>,
    paths: ReactiveStore,
    approval_presence: Rc<ApprovalPresence>,
    code_mode: Rc<CodemodeTokens>,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    let request = tokio::select! {
        biased;
        _ = closing.changed() => return Ok(()),
        frame = timeout(IO_TIMEOUT, read_frame(&mut stream)) => frame??,
    };
    let request = match request {
        RuntimeOp::Vault(op) => {
            return serve_vault(&mut stream, &node, &approval_presence, op, &mut closing).await;
        }
        RuntimeOp::CodeMode(request) => {
            let (send_progress, mut progress) = tokio::sync::mpsc::channel(32);
            let task = code_mode.execute(&node, request, Some(send_progress));
            tokio::pin!(task);
            let reply = loop {
                tokio::select! {
                    biased;
                    Some(update) = progress.recv() => {
                        let frame: WireReply = Ok(RuntimeReply::CodeModeProgress(update));
                        send(&mut stream, &frame).await?;
                    }
                    result = &mut task => break result.map(RuntimeReply::CodeMode),
                }
            };
            while let Ok(update) = progress.try_recv() {
                let frame: WireReply = Ok(RuntimeReply::CodeModeProgress(update));
                send(&mut stream, &frame).await?;
            }
            return send(&mut stream, &reply).await;
        }
        #[cfg(not(feature = "harnesses"))]
        RuntimeOp::CreateHarnessThread(_) => {
            let reply: WireReply = Err(octoii_client::ipc::OperationError::Rejected(
                "this daemon does not enable external Harnesses".into(),
            ));
            return send(&mut stream, &reply).await;
        }
        request => request,
    };
    if let RuntimeOp::ResolveApproval { thread, intent, .. }
    | RuntimeOp::QueueApproval { thread, intent } = &request
        && intent.approves()
    {
        let (connected, connection) = watch::channel(());
        let result = tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            done = wait_for_approval_disconnect(&mut stream) => return done,
            result = approval_presence.authorize(&node, thread, intent, connection) => result,
        };
        match result {
            Ok(Some(approval)) => {
                let reply = tokio::select! {
                    biased;
                    _ = closing.changed() => return Ok(()),
                    done = wait_for_approval_disconnect(&mut stream) => return done,
                    reply = execute_resident_op(&node, request, Some(approval)) => reply,
                };
                drop(connected);
                return send(&mut stream, &reply).await;
            }
            Ok(None) => {}
            Err(error) => return send(&mut stream, &WireReply::Err(error)).await,
        }
    }
    let watch = match request {
        RuntimeOp::Status => {
            let reply: WireReply = Ok(RuntimeReply::Status(status(&node)));
            return send(&mut stream, &reply).await;
        }
        RuntimeOp::WatchChanges => Watch::Changes(node.watch_refs(), paths),
        RuntimeOp::WatchThread(thread) => Watch::Thread(thread),
        op => {
            let reply = execute_resident_op(&node, op, None).await;
            return send(&mut stream, &reply).await;
        }
    };
    let (mut reader, writer) = stream.split();
    let mut byte = [0];
    tokio::select! {
        _ = closing.changed() => Ok(()),
        read = reader.read(&mut byte) => match read? {
            0 => Ok(()),
            _ => Err(io::Error::new(ErrorKind::InvalidData, "unexpected input after watch request")),
        },
        result = watch.serve(&node, writer) => result,
    }
}

async fn serve_vault(
    stream: &mut UnixStream,
    node: &Rc<Node>,
    presence: &ApprovalPresence,
    op: VaultOp,
    closing: &mut watch::Receiver<()>,
) -> io::Result<()> {
    let (connected, connection) = watch::channel(());
    let approval = if let VaultOp::Collect { thread, intent, .. } = &op {
        let authorize = async {
            let (_, request) = node.current_approval(thread, intent).await?;
            if !intent.approves()
                || !matches!(
                    request.kind,
                    ApprovalKind::SecretRequest {
                        mode: SecretRequestMode::CollectNew,
                        ..
                    }
                )
            {
                return Err(ApprovalPresenceError::Rejected.into());
            }
            presence
                .authorize(node, thread, intent, connection)
                .await?
                .ok_or_else(|| ApprovalPresenceError::Rejected.into())
        };
        let result = tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            done = wait_for_approval_disconnect(stream) => return done,
            result = authorize => result,
        };
        match result {
            Ok(approval) => Some(approval),
            Err(error) => return send(stream, &WireReply::Err(error)).await,
        }
    } else {
        None
    };
    send(stream, &WireReply::Ok(RuntimeReply::VaultReady)).await?;
    let VaultInput(value) = tokio::select! {
        biased;
        _ = closing.changed() => return Ok(()),
        frame = timeout(IO_TIMEOUT, read_frame(stream)) => {
            // A decoder error could contain material supplied in the vault frame.
            frame?.map_err(|error| io::Error::new(error.kind(), "invalid vault input"))?
        }
    };
    let reply = tokio::select! {
        biased;
        _ = closing.changed() => return Ok(()),
        done = wait_for_approval_disconnect(stream) => return done,
        reply = execute_resident_vault(node, op, value, approval) => reply,
    };
    drop(connected);
    send(stream, &reply).await
}

async fn wait_for_approval_disconnect(stream: &mut UnixStream) -> io::Result<()> {
    if stream.read(&mut [0]).await? == 0 {
        return Ok(());
    }
    Err(io::Error::new(
        ErrorKind::InvalidData,
        "unexpected input during approval",
    ))
}

async fn send(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &impl serde::Serialize,
) -> io::Result<()> {
    timeout(IO_TIMEOUT, write_frame(writer, value)).await?
}

enum Watch {
    Changes(RefWatch, ReactiveStore),
    Thread(String),
}

impl Watch {
    async fn serve(self, node: &Node, mut writer: impl AsyncWrite + Unpin) -> io::Result<()> {
        match self {
            Self::Changes(scopes, paths) => watch_changes(&mut writer, scopes, paths).await,
            Self::Thread(thread) => {
                if let Err(error) = node.profile().thread(&thread).await {
                    let reply: WireReply = Err(error.into());
                    return send(&mut writer, &reply).await;
                }
                let LiveSubscription {
                    snapshot,
                    mut receiver,
                } = node.live(&thread).subscribe_with_snapshot();
                let sequence = snapshot.sequence;
                send(&mut writer, &WireReply::Ok(RuntimeReply::Ack)).await?;
                send(&mut writer, &RuntimeEvent::LiveSnapshot(snapshot)).await?;
                loop {
                    match receiver.recv_envelope().await {
                        Ok(envelope) if envelope.sequence > sequence => {
                            send(&mut writer, &RuntimeEvent::Live(envelope)).await?;
                        }
                        Ok(_) => {}
                        Err(LiveRecvError::Lagged(_) | LiveRecvError::Closed) => return Ok(()),
                        Err(LiveRecvError::Empty) => unreachable!("waiting receiver is empty"),
                    }
                }
            }
        }
    }
}

async fn watch_changes(
    writer: &mut (impl AsyncWrite + Unpin),
    mut refs: RefWatch,
    paths: ReactiveStore,
) -> io::Result<()> {
    let mut paths = paths.subscribe();
    let mut published = paths.borrow_and_update().catalog.clone();
    send(writer, &WireReply::Ok(RuntimeReply::Ack)).await?;
    for (peer, path) in &published.peer_paths {
        send(
            writer,
            &RuntimeEvent::PeerPath {
                peer: peer.clone(),
                path: Some(*path),
            },
        )
        .await?;
    }
    loop {
        tokio::select! {
            update = refs.recv() => {
                let event = match update {
                    Some(RefWatchUpdate::Head(head)) => RuntimeEvent::ScopeChanged(head.scope_id),
                    Some(RefWatchUpdate::Resync { scope: Some(scope) }) => RuntimeEvent::ScopeChanged(scope),
                    Some(RefWatchUpdate::Resync { scope: None }) => RuntimeEvent::ScopesReset,
                    None => return Ok(()),
                };
                send(writer, &event).await?;
            }
            changed = paths.changed() => {
                changed.map_err(io::Error::other)?;
                let current = paths.borrow_and_update().catalog.clone();
                for (peer, path) in &current.peer_paths {
                    if published.peer_paths.get(peer) != Some(path) {
                        send(writer, &RuntimeEvent::PeerPath { peer: peer.clone(), path: Some(*path) }).await?;
                    }
                }
                for peer in published.peer_paths.keys() {
                    if !current.peer_paths.contains_key(peer) {
                        send(writer, &RuntimeEvent::PeerPath { peer: peer.clone(), path: None }).await?;
                    }
                }
                published = current;
            }
        }
    }
}

fn status(node: &Node) -> DaemonStatus {
    DaemonStatus {
        pid: std::process::id(),
        device: node.profile().device_id(),
        protocol_version: DAEMON_PROTOCOL_VERSION,
        build: format!(
            "{} {}",
            env!("CARGO_PKG_VERSION"),
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::symlink,
        sync::{Arc, Mutex},
    };

    use bytes::Bytes;
    use futures_util::{StreamExt, future::BoxFuture, stream};
    use octoii_ai::{
        drivers,
        models::{Host, Models, Provider},
    };
    use octoii_client::{
        NewThread, ReadProfile, RuntimeHandle, TurnOutcome,
        ipc::{ApprovalPresenceError, OperationError},
    };
    use octoii_core::{
        agent::{
            AgentPhase, AgentState, ApprovalDecision, ApprovalIntent, ApprovalKind,
            ApprovalRequest, INBOX_TOPIC, InboxItem, InboxSignal, Invocation, MessagePart,
            SignedApprovalResolution, ThreadEvent, ToolEffectInput, UserMessage,
        },
        catalog::ThreadSummary,
        declarations::ToolCaller,
        llm::{
            Body, Credential, CredentialStore, Credentials, InputContent, MockTransport, ToolCall,
            Transport, TransportError,
        },
        permissions::{Mode, Writes},
        routing::DeviceSelector,
        schema::{Audience, STATE, encode},
        stream::LiveEvent,
    };
    use octoii_runtime::NodeConfig;
    use serde_json::json;
    use tokio::{
        sync::{mpsc, oneshot},
        task::{JoinHandle, LocalSet},
    };

    use crate::{Daemon, HostExecution, LocalProfile, TunnelServeConfig};

    use super::*;

    #[tokio::test]
    async fn client_reuses_bound_threads_across_catalog_updates_and_watch_lag() {
        use octoii_client::{
            ipc::TurnReceipt,
            reactive::{PeerPath, PeerRoute},
        };
        use octoii_core::catalog::{PREFS, Preferences};

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Cached thread".into(),
                model: "fixture/model".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let id = &thread.id;
        let device = profile.device_id();
        let listener = UnixListener::bind(directory.path().join(SOCKET_NAME)).unwrap();
        let (changes, events) = oneshot::channel();
        let serve = async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(matches!(
                read_frame(&mut socket).await.unwrap(),
                RuntimeOp::Status
            ));
            write_frame(
                &mut socket,
                &WireReply::Ok(RuntimeReply::Status(DaemonStatus {
                    pid: std::process::id(),
                    device,
                    protocol_version: DAEMON_PROTOCOL_VERSION,
                    build: "fixture".into(),
                })),
            )
            .await
            .unwrap();

            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(matches!(
                read_frame(&mut socket).await.unwrap(),
                RuntimeOp::WatchChanges
            ));
            write_frame(&mut socket, &WireReply::Ok(RuntimeReply::Ack))
                .await
                .unwrap();
            changes.send(socket).unwrap();

            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(
                matches!(read_frame(&mut socket).await.unwrap(), RuntimeOp::OpenThread(thread) if &thread == id)
            );
            write_frame(
                &mut socket,
                &WireReply::Ok(RuntimeReply::Thread(id.clone())),
            )
            .await
            .unwrap();

            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(
                matches!(read_frame(&mut socket).await.unwrap(), RuntimeOp::Turn { thread, item: InboxItem::Cancel, .. } if &thread == id)
            );
            write_frame(
                &mut socket,
                &WireReply::Ok(RuntimeReply::Turn(TurnReceipt::Queued)),
            )
            .await
            .unwrap();
        };
        let exercise = async {
            let client = RuntimeHandle::connect_daemon(directory.path())
                .await
                .unwrap();
            let mut events = events.await.unwrap();
            let store = client.reactive();
            let mut updates = store.subscribe();
            let open = || client.open_thread(id);
            let (opened, focused) = tokio::join!(open(), client.focus_thread(Some(id.clone())));
            assert_eq!(opened.unwrap(), thread);
            focused.unwrap();

            client.focus_view(id, "local-tab".into()).await.unwrap();
            let path = PeerPath {
                via: PeerRoute::Direct,
                rtt_ms: 5,
            };
            write_frame(
                &mut events,
                &RuntimeEvent::PeerPath {
                    peer: "test-peer".into(),
                    path: Some(path),
                },
            )
            .await
            .unwrap();

            let preferences = Preferences {
                default_model: Some("fixture/batched".into()),
                ..Preferences::default()
            };
            profile
                .set_catalog(PREFS.into(), &preferences)
                .await
                .unwrap();
            profile.set_archived(id, true).await.unwrap();
            assert!(!open().await.unwrap().archived);
            let changed = RuntimeEvent::ScopeChanged(profile.catalog().id());
            write_frame(&mut events, &changed).await.unwrap();
            updates
                .wait_for(|projection| {
                    projection.catalog.threads[id].archived
                        && projection.catalog.preferences == preferences
                })
                .await
                .unwrap();
            assert!(open().await.unwrap().archived);
            assert!(matches!(
                client.cancel(id).await.unwrap(),
                TurnOutcome::Queued
            ));

            // The client refreshes all of these writes at once. Its local ref
            // cursor must reset after overflowing Siphon's bounded history.
            for index in 0..65 {
                let preferences = Preferences {
                    default_model: Some(format!("fixture/model-{index}")),
                    ..Preferences::default()
                };
                profile
                    .set_catalog(PREFS.into(), &preferences)
                    .await
                    .unwrap();
            }
            profile.delete_thread(id).await.unwrap();
            write_frame(&mut events, &RuntimeEvent::ScopesReset)
                .await
                .unwrap();
            updates
                .wait_for(|projection| {
                    !projection.catalog.threads.contains_key(id)
                        && projection.catalog.preferences.model() == "fixture/model-64"
                })
                .await
                .unwrap();
            let snapshot = store.snapshot();
            assert!(snapshot.window(store.window_id()).thread.is_none());
            assert!(
                !snapshot
                    .window(store.window_id())
                    .focused_views
                    .contains_key(id)
            );
            assert_eq!(snapshot.catalog.peer_paths["test-peer"], path);
            assert!(client.search("Cached thread").await.unwrap().is_empty());
            client.shutdown().await.unwrap();
        };
        timeout(Duration::from_secs(10), async {
            tokio::join!(serve, exercise)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn recovers_only_stale_socket_and_cleans_up_its_own_inode() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_NAME);
        let stale = UnixListener::bind(&socket).unwrap();
        drop(stale);
        let server = IpcServer::bind(directory.path()).await.unwrap();
        assert_eq!(fs::metadata(&socket).unwrap().mode() & 0o777, 0o600);
        assert!(
            matches!(IpcServer::bind(directory.path()).await, Err(error) if error.kind() == ErrorKind::AddrInUse)
        );
        assert!(UnixStream::connect(&socket).await.is_ok());

        let original = directory.path().join("original.sock");
        fs::rename(&socket, &original).unwrap();
        let _replacement = UnixListener::bind(&socket).unwrap();
        drop(server);
        assert!(UnixStream::connect(&socket).await.is_ok());
        assert!(original.exists());
    }

    #[tokio::test]
    async fn refuses_regular_files_and_symlinks_at_the_socket_path() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_NAME);
        fs::write(&socket, b"unrelated").unwrap();
        assert!(IpcServer::bind(directory.path()).await.is_err());
        assert_eq!(fs::read(&socket).unwrap(), b"unrelated");
        fs::remove_file(&socket).unwrap();
        let target = directory.path().join("stale.sock");
        drop(UnixListener::bind(&target).unwrap());
        symlink(&target, &socket).unwrap();
        assert!(IpcServer::bind(directory.path()).await.is_err());
        assert_eq!(fs::read_link(&socket).unwrap(), target);
        assert!(target.exists());
    }

    #[tokio::test]
    async fn peer_uid_must_match_the_daemon_uid() {
        let (_client, server) = UnixStream::pair().unwrap();
        let uid = geteuid().as_raw();
        verify_peer(&server, uid).unwrap();
        assert_eq!(
            verify_peer(&server, uid ^ 1).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }

    #[tokio::test]
    async fn lagged_watch_closes_and_a_new_watch_snapshots_missed_events() {
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Lagged watch".into(),
                model: "fixture/not-configured".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let node = Rc::new(Node::new(
            profile,
            NodeConfig::default(),
            Rc::new(HostExecution::default()),
        ));
        let bus = node.live(&thread.id);
        let (_close, closing) = watch::channel(());
        let attach = async || {
            let (mut client, server) = UnixStream::pair().unwrap();
            let task = tokio::task::spawn_local(connection(
                server,
                Rc::clone(&node),
                ReactiveStore::default(),
                Rc::default(),
                Rc::new(CodemodeTokens::new()),
                closing.clone(),
            ));
            write_frame(&mut client, &RuntimeOp::WatchThread(thread.id.clone()))
                .await
                .unwrap();
            assert!(matches!(
                read_frame::<WireReply>(&mut client).await.unwrap(),
                Ok(RuntimeReply::Ack)
            ));
            let RuntimeEvent::LiveSnapshot(snapshot) = read_frame(&mut client).await.unwrap()
            else {
                panic!("expected live snapshot");
            };
            (client, task, snapshot)
        };
        timeout(
            Duration::from_secs(3),
            LocalSet::new().run_until(async {
                let (mut client, task, snapshot) = attach().await;
                assert!(snapshot.text.is_empty());
                let count = 300;
                for _ in 0..count {
                    bus.publish(LiveEvent::TokenDelta("x".into()));
                }
                assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
                task.await.unwrap().unwrap();

                let (client, task, snapshot) = attach().await;
                assert_eq!(snapshot.sequence, bus.watermark());
                assert_eq!(snapshot.text, "x".repeat(count));
                drop(client);
                task.await.unwrap().unwrap();
            }),
        )
        .await
        .unwrap();
    }

    struct ApprovalFixture {
        _directory: tempfile::TempDir,
        node: Rc<Node>,
        thread: ThreadSummary,
        request: ApprovalRequest,
        presence: Rc<ApprovalPresence>,
        _close: watch::Sender<()>,
        closing: watch::Receiver<()>,
    }

    type NativeDecision = oneshot::Sender<std::result::Result<(), ApprovalPresenceError>>;

    impl ApprovalFixture {
        async fn new() -> (Self, mpsc::UnboundedReceiver<(String, NativeDecision)>) {
            let directory = tempfile::tempdir().unwrap();
            let profile = LocalProfile::init(directory.path()).await.unwrap();
            let thread = profile
                .create_thread(NewThread {
                    title: "Approval presence".into(),
                    model: "fixture/not-configured".into(),
                    workspace: None,
                    mode: Mode::Default,
                })
                .await
                .unwrap();
            let request = ApprovalRequest {
                id: "approval-1".into(),
                kind: ApprovalKind::ToolCalls(vec![ToolEffectInput {
                    call: ToolCall {
                        id: "call-1".into(),
                        name: "shell.process".into(),
                        arguments: json!({"action": "run", "command": "pwd"}),
                    },
                    selector: DeviceSelector::Local,
                    caller: ToolCaller::OctoiiNative,
                    invocation: Invocation::Direct,
                    writes: Writes::Workspace,
                    mode: Mode::Default,
                    approval_requirement: Some(
                        octoii_core::agent::ToolApprovalRequirement::new(
                            &octoii_core::permissions::Effect::Runs {
                                line: "pwd".into(),
                                cwd: None,
                            },
                            Some("fixture"),
                        )
                        .unwrap(),
                    ),
                    managed_approval: None,
                    approval: None,
                    idempotency: None,
                    audience: Audience::Root,
                    workspace_id: Some("fixture".into()),
                }]),
                review_reason: None,
            };
            let (prompt, prompts) = mpsc::unbounded_channel();
            let presence = ApprovalPresence::with_verifier(move |reason| {
                let (reply, decision) = oneshot::channel();
                prompt.send((reason, reply)).unwrap();
                async move { decision.await.unwrap() }
            });
            let (close, closing) = watch::channel(());
            let fixture = Self {
                _directory: directory,
                node: Rc::new(Node::new(
                    profile,
                    NodeConfig::default(),
                    Rc::new(HostExecution::default()),
                )),
                thread,
                request,
                presence: Rc::new(presence),
                _close: close,
                closing,
            };
            fixture.set_pending(&fixture.request).await;
            (fixture, prompts)
        }

        async fn set_pending(&self, pending: &ApprovalRequest) {
            let profile = self.node.profile();
            let scope = profile.scope(self.thread.scope_id).unwrap();
            let mut state = AgentState::default();
            state.phase = AgentPhase::WaitingApproval;
            state.pending_approval = Some(pending.clone());
            let mut tx = scope.begin().await.unwrap();
            tx.put(STATE, encode(&state).unwrap()).unwrap();
            let at = profile.commit_time(tx.snapshot()).unwrap();
            scope
                .commit(tx, at, siphon_store::Durability::FullSync)
                .await
                .unwrap();
        }

        fn intent(&self, decision: ApprovalDecision) -> ApprovalIntent {
            ApprovalIntent::respond(&self.request, decision, None).unwrap()
        }

        fn resolve(&self, decision: ApprovalDecision) -> RuntimeOp {
            RuntimeOp::ResolveApproval {
                thread: self.thread.id.clone(),
                intent: self.intent(decision),
                options: Default::default(),
            }
        }

        async fn open(&self, operation: RuntimeOp) -> (UnixStream, JoinHandle<io::Result<()>>) {
            let (mut client, server) = UnixStream::pair().unwrap();
            let task = tokio::task::spawn_local(connection(
                server,
                Rc::clone(&self.node),
                ReactiveStore::default(),
                Rc::clone(&self.presence),
                Rc::new(CodemodeTokens::new()),
                self.closing.clone(),
            ));
            write_frame(&mut client, &operation).await.unwrap();
            (client, task)
        }
    }

    #[tokio::test]
    async fn collect_new_socket_admits_values_only_after_exact_presence() {
        LocalSet::new().run_until(async {
            let (fixture, mut prompts) = ApprovalFixture::new().await;
            let ApprovalKind::ToolCalls(calls) = &fixture.request.kind else { unreachable!() };
            let mut call = calls[0].clone();
            call.call.name = "secret.request".into();
            call.call.arguments = json!({
                "label": "new", "purpose": "Publish", "consumer": "fixture.publish @ https://example.test/mcp",
                "mode": "collect_new"
            });
            call.approval_requirement = Some(
                octoii_core::agent::ToolApprovalRequirement::new(
                    &octoii_core::permissions::Effect::RequestSecret, None,
                ).unwrap()
            );
            let request = ApprovalRequest {
                id: fixture.request.id.clone(),
                kind: ApprovalKind::SecretRequest {
                    call: Box::new(call), label: "new".into(), purpose: "Publish".into(),
                    consumer: "fixture.publish @ https://example.test/mcp".into(),
                    mode: SecretRequestMode::CollectNew,
                },
                review_reason: None,
            };
            let operation = |request: &ApprovalRequest| RuntimeOp::Vault(VaultOp::Collect {
                thread: fixture.thread.id.clone(),
                intent: ApprovalIntent::respond(request, ApprovalDecision::Approve, None).unwrap(),
                options: Default::default(),
            });
            let profile = fixture.node.profile();
            fixture.set_pending(&request).await;
            let (mut stale, task) = fixture.open(operation(&fixture.request)).await;
            assert!(matches!(read_frame::<WireReply>(&mut stale).await.unwrap(), Err(OperationError::Rejected(_))));
            task.await.unwrap().unwrap();
            assert!(prompts.try_recv().is_err());

            let (mut unauthenticated, task) = fixture.open(operation(&request)).await;
            let (_, decide) = prompts.recv().await.unwrap();
            write_frame(&mut unauthenticated, &VaultInput("premature-sentinel".into())).await.unwrap();
            assert_eq!(task.await.unwrap().unwrap_err().kind(), ErrorKind::InvalidData);
            assert!(decide.send(Ok(())).is_err());

            let (mut rejected, task) = fixture.open(operation(&request)).await;
            let (reason, decide) = prompts.recv().await.unwrap();
            assert!(reason.contains("new") && reason.contains("Publish") && reason.contains("https://example.test/mcp"));
            decide.send(Err(ApprovalPresenceError::Cancelled)).unwrap();
            assert!(matches!(read_frame::<WireReply>(&mut rejected).await.unwrap(),
                Err(OperationError::ApprovalPresence(ApprovalPresenceError::Cancelled))));
            task.await.unwrap().unwrap();

            let (mut abandoned, task) = fixture.open(operation(&request)).await;
            let (_, decide) = prompts.recv().await.unwrap();
            decide.send(Ok(())).unwrap();
            assert!(matches!(read_frame::<WireReply>(&mut abandoned).await.unwrap(), Ok(RuntimeReply::VaultReady)));
            drop(abandoned);
            assert_eq!(task.await.unwrap().unwrap_err().kind(), ErrorKind::UnexpectedEof);
            assert!(profile.secret_names().await.unwrap().is_empty());
            assert!(profile.secret("new").await.unwrap().is_none());

            profile.set_secret("new", "existing-sentinel".into()).await.unwrap();
            let (mut collision, task) = fixture.open(operation(&request)).await;
            let (_, decide) = prompts.recv().await.unwrap();
            decide.send(Ok(())).unwrap();
            assert!(matches!(read_frame::<WireReply>(&mut collision).await.unwrap(), Ok(RuntimeReply::VaultReady)));
            write_frame(&mut collision, &VaultInput("collision-sentinel".into())).await.unwrap();
            assert!(matches!(read_frame::<WireReply>(&mut collision).await.unwrap(), Err(OperationError::SecretLabelTaken)));
            task.await.unwrap().unwrap();
            assert_eq!(profile.secret("new").await.unwrap().unwrap().value, "existing-sentinel".into());
        }).await;
    }

    #[tokio::test]
    async fn approval_socket_rejects_client_attestation_and_raw_signed_inbox_items() {
        LocalSet::new().run_until(async {
            let (fixture, mut prompts) = ApprovalFixture::new().await;
            let (mut client, server) = fixture.open(RuntimeOp::QueueApproval {
                thread: fixture.thread.id.clone(),
                intent: fixture.intent(ApprovalDecision::Always),
            }).await;
            let (reason, decide) = prompts.recv().await.unwrap();
            assert!(reason.contains("Always allow"));
            let (mut competing, competing_server) =
                fixture.open(fixture.resolve(ApprovalDecision::Approve)).await;
            assert!(matches!(
                read_frame::<WireReply>(&mut competing).await.unwrap(),
                Err(OperationError::ApprovalPresence(ApprovalPresenceError::Busy))
            ));
            competing_server.await.unwrap().unwrap();
            write_frame(&mut client, &true).await.unwrap();
            assert_eq!(server.await.unwrap().unwrap_err().kind(), ErrorKind::InvalidData);
            assert!(decide.send(Ok(())).is_err());

            let raw = SignedApprovalResolution::issue(
                fixture.intent(ApprovalDecision::Approve), &fixture.request, fixture.thread.scope_id,
                1, 100, &ed25519_dalek::SigningKey::from_bytes(&[1; 32]),
            ).unwrap();
            for op in [
                RuntimeOp::Turn {
                    thread: fixture.thread.id.clone(), item: InboxItem::ResolveApproval(raw.clone()),
                    options: Default::default(),
                },
                RuntimeOp::Queue {
                    thread: fixture.thread.id.clone(), item: InboxItem::ResolveApproval(raw.clone()),
                },
                RuntimeOp::Queue {
                    thread: fixture.thread.id.clone(), item: InboxItem::Signal(InboxSignal {
                        id: [1; 16],
                        topic: std::str::from_utf8(INBOX_TOPIC).unwrap().into(),
                        payload: serde_json::to_value(InboxItem::ResolveApproval(raw)).unwrap(),
                    }),
                },
            ] {
                let (mut client, server) = fixture.open(op).await;
                assert!(matches!(read_frame::<WireReply>(&mut client).await.unwrap(),
                    Err(OperationError::Rejected(message)) if message.contains("use the approval decision operation")));
                server.await.unwrap().unwrap();
            }

            let (mut client, server) = fixture.open(fixture.resolve(ApprovalDecision::Approve)).await;
            let (_, decide) = prompts.recv().await.unwrap();
            decide.send(Err(ApprovalPresenceError::Rejected)).unwrap();
            assert!(matches!(read_frame::<WireReply>(&mut client).await.unwrap(),
                Err(OperationError::ApprovalPresence(ApprovalPresenceError::Rejected))));
            server.await.unwrap().unwrap();
            assert!(fixture.node.current_approval(&fixture.thread.id, &fixture.intent(ApprovalDecision::Approve)).await.is_ok());
        }).await;
    }

    #[tokio::test]
    async fn approval_socket_rejects_stale_intents_and_late_platform_results() {
        LocalSet::new()
            .run_until(async {
                let (fixture, mut prompts) = ApprovalFixture::new().await;
                let (client, server) = fixture
                    .open(fixture.resolve(ApprovalDecision::Approve))
                    .await;
                let (_, decide) = prompts.recv().await.unwrap();
                drop(client);
                server.await.unwrap().unwrap();
                assert!(decide.send(Ok(())).is_err());

                tokio::time::pause();
                let (mut client, server) = fixture
                    .open(fixture.resolve(ApprovalDecision::Approve))
                    .await;
                let (_, decide) = prompts.recv().await.unwrap();
                tokio::time::advance(Duration::from_secs(61)).await;
                assert!(matches!(
                    read_frame::<WireReply>(&mut client).await.unwrap(),
                    Err(OperationError::ApprovalPresence(
                        ApprovalPresenceError::Expired
                    ))
                ));
                server.await.unwrap().unwrap();
                assert!(decide.send(Ok(())).is_err());
                tokio::time::resume();

                let (mut client, server) = fixture
                    .open(fixture.resolve(ApprovalDecision::Approve))
                    .await;
                let (_, decide) = prompts.recv().await.unwrap();
                let changed = ApprovalRequest {
                    review_reason: Some("changed while authenticating".into()),
                    ..fixture.request.clone()
                };
                fixture.set_pending(&changed).await;
                decide.send(Ok(())).unwrap();
                assert!(
                    matches!(read_frame::<WireReply>(&mut client).await.unwrap(),
                Err(OperationError::Rejected(message)) if message == "the pending approval changed")
                );
                server.await.unwrap().unwrap();

                let (mut client, server) = fixture
                    .open(fixture.resolve(ApprovalDecision::Approve))
                    .await;
                assert!(
                    matches!(read_frame::<WireReply>(&mut client).await.unwrap(),
                Err(OperationError::Rejected(message)) if message == "the pending approval changed")
                );
                server.await.unwrap().unwrap();
                assert!(prompts.try_recv().is_err());
            })
            .await;
    }

    #[tokio::test]
    async fn disconnected_turn_keeps_running_and_reconnected_runtime_reads_the_result() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("profile");
        let workspace = directory.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let profile = LocalProfile::init(&data).await.unwrap();
        let device = profile.device_id();
        let (send_suffix, suffix) = oneshot::channel();
        let (release, finish) = oneshot::channel();
        let (models, model) = fixture_models(suffix, finish);
        let daemon = Daemon::new(profile, None).with_models(models);
        let (shutdown, stopped) = oneshot::channel();
        let run = daemon.run_until(test_tunnel(), None, async {
            let _ = stopped.await;
        });

        let clients = async {
            let socket = data.join(SOCKET_NAME);
            let mut status = open_request(&socket, RuntimeOp::Status).await;
            assert!(
                matches!(read_frame::<WireReply>(&mut status).await.unwrap(), Ok(RuntimeReply::Status(status)) if status.pid == std::process::id() && status.device == device)
            );
            let runtime = RuntimeHandle::connect_daemon(&data).await.unwrap();
            let other = runtime
                .create_thread(NewThread {
                    title: "Idle history".into(),
                    model: model.clone(),
                    workspace: None,
                    mode: Mode::Default,
                })
                .await
                .unwrap();
            runtime.open_thread(&other.id).await.unwrap();
            let thread = runtime
                .create_thread(NewThread {
                    title: "Disconnected turn".into(),
                    model,
                    workspace: Some(workspace),
                    mode: Mode::FullAccess,
                })
                .await
                .unwrap();
            runtime.open_thread(&thread.id).await.unwrap();
            let mut live = runtime.subscribe_live(&thread.id).await.unwrap().receiver;
            let store = runtime.reactive();
            let idle = store.snapshot().threads[&other.id].clone();
            let command = open_request(
                &socket,
                RuntimeOp::Turn {
                    thread: thread.id.clone(),
                    item: InboxItem::SubmitMessage(UserMessage {
                        sender_device: device,
                        parts: vec![MessagePart::Content(InputContent::text("run the fixture"))],
                        active_view: None,
                    }),
                    options: Default::default(),
                },
            )
            .await;

            let expected_terminal = b"terminal-data";
            let mut terminal = Vec::new();
            let mut prefix = None;
            while terminal.len() < expected_terminal.len() || prefix.is_none() {
                let envelope = live.recv_envelope().await.unwrap();
                match envelope.event {
                    LiveEvent::TerminalChunk { data, .. } => terminal.extend(data),
                    LiveEvent::TokenDelta(text) if text == "still " => {
                        prefix = Some((envelope.sequence, envelope.generation));
                    }
                    _ => {}
                }
            }
            assert_eq!(terminal, expected_terminal);
            let (prefix_sequence, generation) = prefix.unwrap();
            assert!(generation.is_some());
            assert!(Arc::ptr_eq(&idle, &store.snapshot().threads[&other.id]));
            drop(live);
            drop(command);
            runtime.shutdown().await.unwrap();

            let resumed = RuntimeHandle::connect_daemon(&data).await.unwrap();
            let store = resumed.reactive();
            let unopened = store.snapshot();
            let LiveSubscription {
                snapshot,
                mut receiver,
            } = resumed.subscribe_live(&thread.id).await.unwrap();
            assert!(Arc::ptr_eq(&unopened, &store.snapshot()));
            assert!(!unopened.threads.contains_key(&thread.id));
            assert_eq!(snapshot.text, "still ");
            assert_eq!(snapshot.generation, generation);
            assert!(snapshot.sequence >= prefix_sequence);
            assert!(
                snapshot
                    .terminals
                    .values()
                    .any(|tail| tail.bytes == expected_terminal)
            );

            resumed.open_thread(&thread.id).await.unwrap();
            let mut resumed_projection = store.subscribe();
            let before_suffix = resumed_projection.borrow_and_update().clone();
            send_suffix.send(()).unwrap();
            let suffix = receiver.recv_envelope().await.unwrap();
            assert_eq!(suffix.sequence, snapshot.sequence + 1);
            assert_eq!(suffix.generation, generation);
            assert_eq!(suffix.event, LiveEvent::TokenDelta("running".into()));
            assert!(Arc::ptr_eq(&before_suffix, &store.snapshot()));
            assert!(!resumed_projection.has_changed().unwrap());
            drop(receiver);

            release.send(()).unwrap();
            let artifact_id = {
                let persisted = resumed_projection
                    .wait_for(|snapshot| {
                        snapshot.threads[&thread.id]
                            .events
                            .values()
                            .any(|event| has_finished(event))
                    })
                    .await
                    .unwrap();
                assert_eq!(
                    persisted.threads[&thread.id].committed_generation,
                    generation
                );
                let artifacts = &persisted.threads[&thread.id].artifacts;
                let report = artifacts
                    .values()
                    .find(|artifact| artifact.title == "IPC report")
                    .unwrap();
                report.id.clone()
            };
            let reader = ReadProfile::open(&data).await.unwrap();
            let history = reader.history(&thread.id).await.unwrap();
            assert!(history.iter().any(|(_, event)| has_finished(event)));
            assert!(!reader.views(&thread.id).await.unwrap().is_empty());
            let contents = reader
                .read_artifact_file(&thread.id, &artifact_id, "report.txt", (0, 1024))
                .await
                .unwrap();
            assert_eq!(contents.as_ref(), b"persisted from daemon");
            assert_eq!(reader.thread(&other.id).await.unwrap(), other);
            resumed.shutdown().await.unwrap();
            shutdown.send(()).unwrap();
        };

        timeout(Duration::from_secs(15), async {
            let (result, ()) = tokio::join!(run, clients);
            result.unwrap();
        })
        .await
        .unwrap();
        assert!(!data.join(SOCKET_NAME).exists());
    }

    #[tokio::test]
    async fn consecutive_ipc_turns_complete_and_pick_up_thread_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path();
        let profile = LocalProfile::init(data).await.unwrap();
        let device = profile.device_id();
        let transport = Arc::new(MockTransport::default());
        let publish = json!({"type":"function_call","call_id":"publish","name":"execute",
            "arguments":json!({"code":"return await tools.artifact.create({title:'Plan mode check',files:{'note.txt':'draft'}});"}).to_string(),
            "status":"completed"});
        transport.responses.lock().unwrap().extend([
            vec![fixture_message("First answer")],
            vec![fixture_message("Second answer")],
            vec![fixture_response(publish)],
            vec![fixture_message("Plan finished")],
        ]);
        let (models, [initial_model, plan_model]) = model_fixture(transport.clone());
        let daemon = Daemon::new(profile, None).with_models(models);
        let (shutdown, stopped) = oneshot::channel();
        let run = daemon.run_until(test_tunnel(), None, async {
            let _ = stopped.await;
        });

        let clients = async {
            let mut status = open_request(&data.join(SOCKET_NAME), RuntimeOp::Status).await;
            assert!(matches!(
                read_frame::<WireReply>(&mut status).await.unwrap(),
                Ok(RuntimeReply::Status(_))
            ));
            let runtime = RuntimeHandle::connect_daemon(data).await.unwrap();
            let thread = runtime
                .create_thread(NewThread {
                    title: "Consecutive turns".into(),
                    model: initial_model.clone(),
                    workspace: None,
                    mode: Mode::Default,
                })
                .await
                .unwrap();
            let turn = async |prompt: &str, answer: &str| {
                let outcome = runtime
                    .submit(
                        &thread.id,
                        UserMessage {
                            sender_device: device,
                            parts: vec![MessagePart::Content(InputContent::text(prompt))],
                            active_view: None,
                        },
                    )
                    .await
                    .unwrap();
                let TurnOutcome::Complete(events) = outcome else {
                    panic!("turn was queued");
                };
                assert!(
                    events.iter().any(|(_, event)| {
                        matches!(event, ThreadEvent::AssistantTurn(reply) if reply.text == answer)
                    }),
                    "missing assistant reply {answer:?} in {events:?}"
                );
                events
            };

            let first_started = std::time::Instant::now();
            turn("First question", "First answer").await;
            println!(
                "First cold IPC turn completed in {:?}",
                first_started.elapsed()
            );
            let second_started = std::time::Instant::now();
            timeout(
                Duration::from_secs(1),
                turn("Second question", "Second answer"),
            )
            .await
            .expect("second turn took more than one second");
            println!(
                "Second warm IPC turn completed in {:?}",
                second_started.elapsed()
            );

            let configure_started = std::time::Instant::now();
            let events = timeout(Duration::from_secs(1), async {
                runtime
                    .configure_thread(&thread.id, plan_model.clone(), Mode::Plan)
                    .await
                    .unwrap();
                turn("Publish the draft", "Plan finished").await
            })
            .await
            .expect(
                "updating configuration and submitting the next turn took more than one second",
            );
            println!(
                "Configuration change and next IPC turn completed in {:?}",
                configure_started.elapsed()
            );
            assert!(
                events.iter().any(|(_, event)| {
                    matches!(event, ThreadEvent::ScriptToolResult { outer_call_id, is_error: true, output, .. }
                        if outer_call_id == "publish" && output["error"] == "effect denied for this audience")
                }),
                "Plan mode did not deny publishing the artifact: {events:?}"
            );

            let actual_models = transport
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| {
                    let body: serde_json::Value = serde_json::from_slice(request.body()).unwrap();
                    body["model"].as_str().unwrap().to_owned()
                })
                .collect::<Vec<_>>();
            let (_, initial_id) = octoii_ai::catalogue::split_reference(&initial_model).unwrap();
            let (_, plan_id) = octoii_ai::catalogue::split_reference(&plan_model).unwrap();
            assert_eq!(actual_models, [initial_id, initial_id, plan_id, plan_id]);
            runtime.shutdown().await.unwrap();
            shutdown.send(()).unwrap();
        };

        timeout(Duration::from_secs(15), async {
            let (result, ()) = tokio::join!(run, clients);
            result.unwrap();
        })
        .await
        .unwrap();
    }

    fn has_finished(event: &ThreadEvent) -> bool {
        matches!(event, ThreadEvent::AssistantTurn(reply) if reply.text == "still running")
    }

    async fn open_request(socket: &Path, request: RuntimeOp) -> UnixStream {
        let mut stream = loop {
            match UnixStream::connect(socket).await {
                Ok(stream) => break stream,
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) =>
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(error) => panic!("daemon socket: {error}"),
            }
        };
        write_frame(&mut stream, &request).await.unwrap();
        stream
    }

    fn test_tunnel() -> TunnelServeConfig {
        TunnelServeConfig {
            relays: vec![],
            stun: vec![],
        }
    }

    struct GatedTransport {
        transport: MockTransport,
        gates: Mutex<Option<ReplyGates>>,
    }

    struct ReplyGates {
        suffix: oneshot::Receiver<()>,
        finish: oneshot::Receiver<()>,
    }

    impl Transport for GatedTransport {
        fn send(
            &self,
            request: http::Request<Bytes>,
        ) -> BoxFuture<'static, std::result::Result<http::Response<Body>, TransportError>> {
            let response = self.transport.send(request);
            let gates = if self.transport.requests.lock().unwrap().len() == 2 {
                self.gates.lock().unwrap().take()
            } else {
                None
            };
            Box::pin(async move {
                let response = response.await?;
                let Some(ReplyGates { suffix, finish }) = gates else {
                    return Ok(response);
                };
                let (parts, body) = response.into_parts();
                let prefix = Bytes::from_static(b"data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"still \"}\n\n");
                let body = stream::iter([Ok(prefix)])
                    .chain(stream::once(async move {
                        suffix.await.unwrap();
                        Ok(Bytes::from_static(b"data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"running\"}\n\n"))
                    }))
                    .chain(
                        stream::once(async move {
                            finish.await.unwrap();
                            body
                        })
                        .flatten(),
                    );
                Ok(http::Response::from_parts(parts, Box::pin(body) as Body))
            })
        }
    }

    fn fixture_models(
        suffix: oneshot::Receiver<()>,
        finish: oneshot::Receiver<()>,
    ) -> (Arc<Models>, String) {
        let terminal = json!({"type":"function_call","call_id":"terminal","name":"execute",
            "arguments":json!({"code": r#"
                const terminal = await tools.shell.terminal({action:'open',command:'printf terminal-data; exec /bin/sleep 1'});
                const report = await tools.artifact.create({title:'IPC report',files:{'report.txt':'persisted from daemon'}});
                return {terminal, report};
            "#}).to_string(),"status":"completed"});
        let transport = MockTransport::default();
        transport.responses.lock().unwrap().extend([
            vec![fixture_response(terminal)],
            vec![fixture_message("still running")],
        ]);
        let transport = Arc::new(GatedTransport {
            transport,
            gates: Mutex::new(Some(ReplyGates { suffix, finish })),
        });
        let (models, [model, _]) = model_fixture(transport);
        (models, model)
    }

    fn model_fixture(transport: Arc<dyn Transport>) -> (Arc<Models>, [String; 2]) {
        let catalogue = octoii_ai::catalogue::bundled();
        let mut references = catalogue
            .iter()
            .filter(|model| {
                model.provider == "openai"
                    && model
                        .context_length
                        .is_some_and(|length| length > 32 * 1024)
            })
            .map(|model| model.reference());
        let models_used = [references.next().unwrap(), references.next().unwrap()];
        let credentials = Arc::new(CredentialStore::default());
        credentials
            .keep(
                "openai",
                &Credential::ApiKey {
                    api_key: "fixture".into(),
                },
            )
            .unwrap();
        let models = Models::new(
            Host {
                credentials,
                transport,
                new_id: Arc::new(|| "fixture".into()),
                clock: Arc::new(|| 1000),
            },
            vec![Provider::of(Arc::new(drivers::OPENAI))],
            catalogue,
        );
        (Arc::new(models), models_used)
    }

    fn fixture_message(text: &str) -> Bytes {
        fixture_response(
            json!({"type":"message","id":"message","role":"assistant","content":[{"type":"output_text","text":text}]}),
        )
    }

    fn fixture_response(item: serde_json::Value) -> Bytes {
        let events = [
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"reply","status":"completed","output":[item],"usage":{"input_tokens":100,"output_tokens":10}}}),
        ];
        events
            .into_iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>()
            .into()
    }
}
