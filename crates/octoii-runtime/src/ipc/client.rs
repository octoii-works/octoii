//! Daemon commands and the client-owned read-side projection.

use std::{
    collections::BTreeMap,
    io::ErrorKind,
    num::NonZeroUsize,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
    rc::Rc,
    time::Duration,
};

use octoii_core::{
    catalog::{ThreadSummary, WorkspaceSpec},
    stream::{LiveEventBus, LiveSubscription},
};
use siphon_store::{DeviceId, ScopeId};
use tokio::{
    net::UnixStream,
    sync::{Mutex, mpsc},
    task::JoinSet,
    time::{Instant, sleep, timeout},
};

use super::{
    DAEMON_PROTOCOL_VERSION, DaemonStatus, Event, Reply, Request, Response, SOCKET_NAME,
    TurnReceipt, read_frame, write_frame,
};
use crate::{
    Error, ReadProfile, Result, TurnOutcome,
    facade::{Command, Reply as CommandReply, reply},
    reactive::{CatalogProjection, ReactiveStore, Source},
    reader::ProjectedScope,
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_RETRY: Duration = Duration::from_millis(25);
const LIVE_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();

pub(crate) async fn serve(
    directory: PathBuf,
    executable: Option<PathBuf>,
    mut commands: mpsc::Receiver<Command>,
    store: ReactiveStore,
    ready: CommandReply<DeviceId>,
) {
    let (client, events, device) =
        match Client::connect(&directory, executable.as_deref(), store).await {
            Ok(connected) => connected,
            Err(error) => return reply(ready, Err(error)),
        };
    let client = Rc::new(client);
    reply(ready, Ok(device));

    let mut tasks = JoinSet::new();
    tasks.spawn_local(Rc::clone(&client).watch_changes(events));
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Shutdown) | None => break,
                Some(command) => {
                    let client = Rc::clone(&client);
                    tasks.spawn_local(async move {
                        client.dispatch(command).await;
                        Ok(())
                    });
                }
            },
            result = tasks.join_next() => match result {
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(error))) => {
                    tracing::warn!(%error, "daemon change subscription stopped");
                    break;
                }
                Some(Err(error)) => tracing::warn!(%error, "daemon client task stopped"),
                None => break,
            },
        }
    }
    tasks.shutdown().await;
}

struct Client {
    socket: PathBuf,
    status: DaemonStatus,
    store: ReactiveStore,
    state: Mutex<ReadState>,
    binding: Mutex<()>,
}

struct ReadState {
    profile: ReadProfile,
    catalog: ProjectedScope,
    threads: BTreeMap<ScopeId, BoundThread>,
}

struct BoundThread {
    thread: String,
    snapshot: ProjectedScope,
}

impl Client {
    async fn connect(
        directory: &Path,
        executable: Option<&Path>,
        store: ReactiveStore,
    ) -> Result<(Self, UnixStream, DeviceId)> {
        let socket = directory.join(SOCKET_NAME);
        let connection = match connect_socket(&socket).await {
            Ok(connection) => connection,
            Err(Error::DaemonUnavailable(_)) if let Some(executable) = executable => {
                spawn_daemon(executable, directory)?;
                wait_for_socket(&socket).await?
            }
            Err(error) => return Err(error),
        };
        let status = handshake(connection).await?;
        let device = status.device;
        let events = timeout(STARTUP_TIMEOUT, watch(&socket, Request::WatchChanges))
            .await
            .map_err(|_| startup_timeout())??;
        let profile = ReadProfile::open(directory).await?;
        if status.device != profile.device_id() {
            return Err(Error::DaemonProtocol(
                "socket belongs to a different profile",
            ));
        }
        let mut state = ReadState {
            profile,
            catalog: ProjectedScope::default(),
            threads: BTreeMap::new(),
        };
        state.update_catalog(&store).await?;
        Ok((
            Self {
                socket,
                status,
                store,
                state: Mutex::new(state),
                binding: Mutex::default(),
            },
            events,
            device,
        ))
    }

    async fn dispatch(&self, command: Command) {
        match command {
            Command::Create(thread, done) => {
                reply(done, self.thread_reply(Request::CreateThread(thread)).await);
            }
            Command::CreateInWorkspace {
                title,
                model,
                workspace,
                mode,
                done,
            } => reply(
                done,
                self.thread_reply(Request::CreateThreadInWorkspace {
                    title,
                    model,
                    workspace,
                    mode,
                })
                .await,
            ),
            Command::Open(thread, done) => reply(
                done,
                self.ensure_thread_bound(&thread, |summary| Ok(summary.clone()))
                    .await,
            ),
            Command::Delete(thread, done) => reply(done, self.delete_thread(&thread).await),
            Command::Configure(thread, model, mode, done) => reply(
                done,
                self.ack(Request::ConfigureThread {
                    thread,
                    model,
                    mode,
                })
                .await,
            ),
            Command::Archive(thread, archived, done) => reply(
                done,
                self.ack(Request::ArchiveThread { thread, archived }).await,
            ),
            Command::Workspace(thread, action, done) => {
                let result = match self
                    .request(Request::WorkspaceAction { thread, action })
                    .await
                {
                    Ok(Response::WorkspaceData(data)) => Ok(data),
                    Ok(_) => Err(Error::DaemonProtocol("expected workspace data")),
                    Err(error) => Err(error),
                };
                reply(done, result);
            }
            Command::Artifact(thread, artifact, path, done) => {
                let state = self.state.lock().await;
                reply(
                    done,
                    state
                        .profile
                        .read_artifact_file(
                            &thread,
                            &artifact,
                            &path,
                            (0, crate::workspace::ARTIFACT_LIMIT),
                            None,
                        )
                        .await
                        .map(|bytes| bytes.to_vec()),
                );
            }
            Command::Attachment(thread, attachment, done) => {
                let result = match self.request(Request::Attach { thread, attachment }).await {
                    Ok(Response::Attachment(data)) => Ok(data),
                    Ok(_) => Err(Error::DaemonProtocol("expected attachment response")),
                    Err(error) => Err(error),
                };
                reply(done, result);
            }
            Command::Turn(thread, item, options, done) => {
                reply(
                    done,
                    self.turn(
                        Request::Turn {
                            thread: thread.clone(),
                            item,
                            options,
                        },
                        &thread,
                    )
                    .await,
                );
            }
            Command::Queue(thread, item, done) => {
                reply(done, self.ack(Request::Queue { thread, item }).await);
            }
            Command::FocusThread(thread, done) => reply(done, self.focus_thread(thread).await),
            Command::FocusView(thread, view, done) => reply(
                done,
                self.ensure_thread_bound(&thread, |_| self.store.focus_view(thread.clone(), view))
                    .await,
            ),
            Command::Search(query, done) => {
                reply(done, self.store.search(&query));
            }
            Command::Live(thread, mut done) => {
                let subscription = tokio::select! {
                    _ = done.closed() => return,
                    result = subscribe_live(&self.socket, &thread) => result,
                };
                reply(done, subscription);
            }
            Command::Sync(endpoint, done) => {
                reply(done, self.ack(Request::SyncNow { endpoint }).await)
            }
            Command::SyncPeer(device, config, done) => {
                reply(done, self.ack(Request::SyncPeer { device, config }).await);
            }
            Command::DaemonStatus(done) => reply(done, Ok(self.status.clone())),
            Command::SetSecret(name, value, done) => {
                reply(done, self.ack(Request::SetSecret { name, value }).await);
            }
            Command::SetModelDefaults(model, reasoning, done) => {
                reply(
                    done,
                    self.ack(Request::SetModelDefaults { model, reasoning })
                        .await,
                );
            }
            Command::SetMcp(name, config, done) => {
                reply(done, self.ack(Request::SetMcp { name, config }).await);
            }
            Command::RemoveMcp(name, done) => reply(done, self.ack(Request::RemoveMcp(name)).await),
            Command::McpTools(name, done) => {
                let result = match self.request(Request::McpTools(name)).await {
                    Ok(Response::ToolNames(names)) => Ok(names),
                    Ok(_) => Err(Error::DaemonProtocol("expected MCP tool names")),
                    Err(error) => Err(error),
                };
                reply(done, result);
            }
            Command::Skills(done) => {
                let state = self.state.lock().await;
                let result = async {
                    state.profile.refresh().await?;
                    state.profile.skills().await
                }
                .await;
                reply(done, result);
            }
            Command::SaveSkill(title, body, done) => {
                reply(done, self.ack(Request::SaveSkill { title, body }).await)
            }
            Command::RegisterWorkspace(path, done) => {
                reply(done, self.register_workspace(path).await);
            }
            Command::SetRemoteWorkspace(workspace, config, done) => {
                reply(
                    done,
                    self.ack(Request::SetRemoteWorkspace { workspace, config })
                        .await,
                );
            }
            Command::AddDevice(request, done) => {
                let result = self
                    .request(Request::AddDevice(request))
                    .await
                    .and_then(|response| match response {
                        Response::Grant(grant) => Ok(grant),
                        _ => Err(Error::DaemonProtocol("expected device grant")),
                    });
                reply(done, result);
            }
            Command::RevokeDevice(device, done) => {
                reply(done, self.ack(Request::RevokeDevice(device)).await);
            }
            Command::Shutdown => unreachable!("shutdown is handled by the client worker"),
        }
    }

    async fn request(&self, request: Request) -> Result<Response> {
        exchange(connect_socket(&self.socket).await?, request).await
    }

    async fn ack(&self, request: Request) -> Result<()> {
        ack(self.request(request).await?)
    }

    async fn register_workspace(&self, path: PathBuf) -> Result<WorkspaceSpec> {
        let Response::Workspace(id) = self.request(Request::RegisterWorkspace(path)).await? else {
            return Err(Error::DaemonProtocol("expected workspace id"));
        };
        self.state.lock().await.profile.workspace(&id).await
    }

    async fn thread_reply(&self, request: Request) -> Result<ThreadSummary> {
        let id = thread_id(self.request(request).await?)?;
        let mut state = self.state.lock().await;
        state.update_catalog(&self.store).await?;
        self.store
            .snapshot()
            .catalog
            .threads
            .get(&id)
            .cloned()
            .ok_or(Error::UnknownThread(id))
    }

    async fn ensure_thread_bound<T>(
        &self,
        thread: &str,
        apply: impl FnOnce(&ThreadSummary) -> Result<T>,
    ) -> Result<T> {
        {
            let state = self.state.lock().await;
            if let Some(summary) = state.bound_summary(thread, &self.store.snapshot().catalog) {
                return apply(summary);
            }
        }
        // Serialize first opens while allowing the change watcher to advance during IPC.
        let _binding = self.binding.lock().await;
        {
            let state = self.state.lock().await;
            if let Some(summary) = state.bound_summary(thread, &self.store.snapshot().catalog) {
                return apply(summary);
            }
        }
        let response = self.request(Request::OpenThread(thread.into())).await?;
        if thread_id(response)? != thread {
            return Err(Error::DaemonProtocol("unexpected thread id"));
        }
        let mut state = self.state.lock().await;
        state.update_catalog(&self.store).await?;
        let summary = state.bind_thread(thread, &self.store).await?;
        apply(&summary)
    }

    async fn delete_thread(&self, thread: &str) -> Result<()> {
        self.ack(Request::DeleteThread(thread.into())).await?;
        let mut state = self.state.lock().await;
        state.threads.retain(|_, bound| bound.thread != thread);
        self.store.remove_thread(thread)
    }

    async fn focus_thread(&self, thread: Option<String>) -> Result<()> {
        match thread {
            Some(thread) => {
                self.ensure_thread_bound(&thread, |_| self.store.focus_thread(Some(thread.clone())))
                    .await
            }
            None => self.store.focus_thread(None),
        }
    }

    async fn turn(&self, request: Request, thread: &str) -> Result<TurnOutcome> {
        let scope = self
            .ensure_thread_bound(thread, |summary| Ok(summary.scope_id))
            .await?;
        match self.request(request).await? {
            Response::Turn(TurnReceipt::Queued) => Ok(TurnOutcome::Queued),
            Response::Turn(TurnReceipt::Complete(None)) => Ok(TurnOutcome::Complete(Vec::new())),
            Response::Turn(TurnReceipt::Complete(Some(range))) => {
                let state = self.state.lock().await;
                Ok(TurnOutcome::Complete(
                    state.profile.history_range(scope, range).await?,
                ))
            }
            _ => Err(Error::DaemonProtocol("expected turn receipt")),
        }
    }

    async fn watch_changes(self: Rc<Self>, mut stream: UnixStream) -> Result<()> {
        loop {
            match read_frame::<Event>(&mut stream).await? {
                Event::ScopeChanged(id) => {
                    let mut state = self.state.lock().await;
                    let result = if id == state.profile.catalog_id() {
                        state.update_catalog(&self.store).await
                    } else {
                        state.update_thread(id, &self.store).await
                    };
                    if let Err(error) = result {
                        tracing::warn!(%error, ?id, "could not project daemon scope");
                    }
                }
                Event::PeerPath { peer, path } => self.store.set_peer_path(&peer, path),
                Event::Live(_) | Event::LiveSnapshot(_) => {
                    return Err(Error::DaemonProtocol("live event on change stream"));
                }
            }
        }
    }
}

async fn handshake(stream: UnixStream) -> Result<DaemonStatus> {
    let response = timeout(STARTUP_TIMEOUT, exchange(stream, Request::Status))
        .await
        .map_err(|_| startup_timeout())?
        .map_err(|error| match error {
            Error::Io(error) if error.kind() == ErrorKind::InvalidData => Error::DaemonProtocol(
                "incompatible daemon status response. Restart the daemon with the matching build",
            ),
            error => error,
        })?;
    let Response::Status(status) = response else {
        return Err(Error::DaemonProtocol("expected daemon status"));
    };
    if status.protocol_version != DAEMON_PROTOCOL_VERSION {
        return Err(Error::DaemonProtocolVersion {
            expected: DAEMON_PROTOCOL_VERSION,
            actual: status.protocol_version,
            build: status.build,
        });
    }
    Ok(status)
}

impl ReadState {
    fn bound_summary<'a>(
        &self,
        thread: &str,
        catalog: &'a CatalogProjection,
    ) -> Option<&'a ThreadSummary> {
        if !self.catalog.is_verified() {
            return None;
        }
        let summary = catalog.threads.get(thread)?;
        let bound = self.threads.get(&summary.scope_id)?;
        (bound.thread == thread && bound.snapshot.is_verified()).then_some(summary)
    }

    async fn bind_thread(&mut self, thread: &str, store: &ReactiveStore) -> Result<ThreadSummary> {
        let summary = store
            .snapshot()
            .catalog
            .threads
            .get(thread)
            .cloned()
            .ok_or_else(|| Error::UnknownThread(thread.into()))?;
        let id = summary.scope_id;
        let mut initial = ProjectedScope::default();
        let snapshot = match self.threads.get_mut(&id) {
            Some(bound) if bound.thread == thread => &mut bound.snapshot,
            Some(_) => return Err(Error::DaemonProtocol("thread scope is already bound")),
            None => &mut initial,
        };
        self.profile
            .project_scope(id, &Source::Thread(thread.into()), snapshot, store)
            .await?;
        self.threads.entry(id).or_insert_with(|| BoundThread {
            thread: thread.into(),
            snapshot: initial,
        });
        Ok(summary)
    }

    async fn update_catalog(&mut self, store: &ReactiveStore) -> Result<()> {
        self.catalog.invalidate();
        self.profile.refresh().await?;
        self.profile
            .project_scope(
                self.profile.catalog_id(),
                &Source::Catalog,
                &mut self.catalog,
                store,
            )
            .await?;
        let projection = store.snapshot();
        self.threads.retain(|id, bound| {
            let active = projection
                .catalog
                .threads
                .get(&bound.thread)
                .is_some_and(|summary| summary.scope_id == *id);
            if !active {
                let _ = store.remove_thread(&bound.thread);
            }
            active
        });
        Ok(())
    }

    async fn update_thread(&mut self, id: ScopeId, store: &ReactiveStore) -> Result<()> {
        let Some(bound) = self.threads.get_mut(&id) else {
            return Ok(());
        };
        bound.snapshot.invalidate();
        self.profile.refresh().await?;
        self.profile
            .project_scope(
                id,
                &Source::Thread(bound.thread.clone()),
                &mut bound.snapshot,
                store,
            )
            .await
    }
}

async fn subscribe_live(path: &Path, thread: &str) -> Result<LiveSubscription> {
    let (stream, snapshot) = timeout(STARTUP_TIMEOUT, async {
        let mut stream = watch(path, Request::WatchThread(thread.into())).await?;
        let Event::LiveSnapshot(snapshot) = read_frame(&mut stream).await? else {
            return Err(Error::DaemonProtocol("expected a live snapshot"));
        };
        Ok((stream, snapshot))
    })
    .await
    .map_err(|_| startup_timeout())??;

    let bus = LiveEventBus::new(LIVE_CAPACITY);
    let receiver = bus.subscribe();
    let sequence = snapshot.sequence;
    let thread = thread.to_owned();
    let task = tokio::task::spawn_local(async move {
        if let Err(error) = relay_thread(stream, bus, sequence).await {
            tracing::debug!(%thread, %error, "daemon thread subscription stopped");
        }
    });
    let receiver = receiver.on_drop(move || task.abort());
    Ok(LiveSubscription { snapshot, receiver })
}

async fn relay_thread(mut stream: UnixStream, bus: LiveEventBus, mut sequence: u64) -> Result<()> {
    loop {
        let event = match read_frame(&mut stream).await {
            Ok(event) => event,
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let Event::Live(envelope) = event else {
            return Err(Error::DaemonProtocol("expected a live envelope"));
        };
        if envelope.sequence <= sequence {
            return Err(Error::DaemonProtocol("live sequence did not advance"));
        }
        sequence = envelope.sequence;
        bus.forward(envelope);
    }
}

fn thread_id(response: Response) -> Result<String> {
    match response {
        Response::Thread(id) => Ok(id),
        _ => Err(Error::DaemonProtocol("expected thread id")),
    }
}

fn ack(response: Response) -> Result<()> {
    match response {
        Response::Ack => Ok(()),
        _ => Err(Error::DaemonProtocol("expected acknowledgement")),
    }
}

async fn connect_socket(path: &Path) -> Result<UnixStream> {
    match UnixStream::connect(path).await {
        Ok(stream) => {
            if stream.peer_cred()?.uid() != nix::unistd::geteuid().as_raw() {
                return Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "daemon IPC requires the same user ID",
                )
                .into());
            }
            Ok(stream)
        }
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            Err(Error::DaemonUnavailable(path.to_owned()))
        }
        Err(error) => Err(error.into()),
    }
}

async fn exchange(mut stream: UnixStream, request: Request) -> Result<Response> {
    write_frame(&mut stream, &request).await?;
    read_frame::<Reply>(&mut stream)
        .await?
        .map_err(Error::Daemon)
}

async fn watch(path: &Path, request: Request) -> Result<UnixStream> {
    let mut stream = connect_socket(path).await?;
    write_frame(&mut stream, &request).await?;
    ack(read_frame::<Reply>(&mut stream)
        .await?
        .map_err(Error::Daemon)?)?;
    Ok(stream)
}

fn spawn_daemon(executable: &Path, directory: &Path) -> Result<()> {
    let mut child = Process::new(executable)
        .arg("--data-dir")
        .arg(directory)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

async fn wait_for_socket(path: &Path) -> Result<UnixStream> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        match connect_socket(path).await {
            Err(Error::DaemonUnavailable(_)) if Instant::now() < deadline => {
                sleep(STARTUP_RETRY).await
            }
            result => return result,
        }
    }
}

fn startup_timeout() -> Error {
    std::io::Error::new(ErrorKind::TimedOut, "waiting for the daemon control socket").into()
}

#[cfg(test)]
mod tests {
    use octoii_core::{
        agent::InboxItem,
        permissions::Mode,
        stream::{LiveEnvelope, LiveEvent, LiveSnapshot},
    };
    use tokio::{io::AsyncReadExt, net::UnixListener, task::LocalSet};

    use super::*;
    use crate::{LocalProfile, NewThread};

    #[tokio::test]
    async fn bound_thread_reuses_watch_projection_without_opening_again() {
        let directory = tempfile::tempdir().unwrap();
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
        let socket = directory.path().join(SOCKET_NAME);
        let listener = UnixListener::bind(&socket).unwrap();
        let store = ReactiveStore::default();
        let mut state = ReadState {
            profile: ReadProfile::open(directory.path()).await.unwrap(),
            catalog: ProjectedScope::default(),
            threads: BTreeMap::new(),
        };
        state.update_catalog(&store).await.unwrap();
        let client = Rc::new(Client {
            socket,
            status: DaemonStatus {
                pid: std::process::id(),
                device: profile.device_id(),
                protocol_version: DAEMON_PROTOCOL_VERSION,
                build: "test".into(),
            },
            store,
            state: Mutex::new(state),
            binding: Mutex::default(),
        });
        let (changes, mut events) = UnixStream::pair().unwrap();
        let id = &thread.id;
        let serve_requests = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(matches!(read_frame::<Request>(&mut stream).await.unwrap(),
                Request::OpenThread(thread) if &thread == id));
            write_frame(&mut stream, &Reply::Ok(Response::Thread(id.clone())))
                .await
                .unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(matches!(read_frame::<Request>(&mut stream).await.unwrap(),
                Request::Turn { thread, .. } if &thread == id));
            write_frame(&mut stream, &Reply::Ok(Response::Turn(TurnReceipt::Queued)))
                .await
                .unwrap();
            drop(listener);
        };
        let use_binding = async {
            let open = || client.ensure_thread_bound(id, |summary| Ok(summary.clone()));
            let (opened, focused) = tokio::join!(open(), client.focus_thread(Some(id.clone())));
            assert_eq!(opened.unwrap(), thread);
            focused.unwrap();
            assert_eq!(client.store.snapshot().foreground.as_ref(), Some(id));

            profile.set_archived(id, true).await.unwrap();
            assert!(!open().await.unwrap().archived);
            write_frame(&mut events, &Event::ScopeChanged(profile.catalog().id()))
                .await
                .unwrap();
            let mut updates = client.store.subscribe();
            updates
                .wait_for(|snapshot| snapshot.catalog.threads[id].archived)
                .await
                .unwrap();
            assert!(open().await.unwrap().archived);

            let request = Request::Turn {
                thread: id.clone(),
                item: InboxItem::Cancel,
                options: Default::default(),
            };
            assert!(matches!(
                client.turn(request, id).await.unwrap(),
                TurnOutcome::Queued
            ));

            profile.delete_thread(id).await.unwrap();
            write_frame(&mut events, &Event::ScopeChanged(profile.catalog().id()))
                .await
                .unwrap();
            updates
                .wait_for(|snapshot| !snapshot.catalog.threads.contains_key(id))
                .await
                .unwrap();
            assert!(matches!(open().await, Err(Error::DaemonUnavailable(_))));
            assert!(client.store.snapshot().foreground.is_none());
        };
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = Rc::clone(&client).watch_changes(changes) => panic!("change stream ended: {result:?}"),
                _ = async { tokio::join!(serve_requests, use_binding) } => {}
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dropping_live_receiver_closes_an_idle_socket() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_NAME);
        let listener = UnixListener::bind(&socket).unwrap();
        let snapshot = LiveSnapshot {
            sequence: 50,
            generation: Some(7),
            text: "prefix".into(),
            ..LiveSnapshot::default()
        };
        let envelope = LiveEnvelope {
            sequence: 51,
            generation: Some(7),
            event: LiveEvent::TokenDelta(" suffix".into()),
        };
        let accept = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(matches!(
                read_frame::<Request>(&mut stream).await.unwrap(),
                Request::WatchThread(thread) if thread == "thread"
            ));
            write_frame(&mut stream, &Reply::Ok(Response::Ack))
                .await
                .unwrap();
            write_frame(&mut stream, &Event::LiveSnapshot(snapshot.clone()))
                .await
                .unwrap();
            write_frame(&mut stream, &Event::Live(envelope.clone()))
                .await
                .unwrap();
            stream
        };

        timeout(
            Duration::from_secs(2),
            LocalSet::new().run_until(async {
                let (subscription, mut server) =
                    tokio::join!(subscribe_live(&socket, "thread"), accept);
                let mut subscription = subscription.unwrap();
                assert_eq!(subscription.snapshot, snapshot);
                assert_eq!(
                    subscription.receiver.recv_envelope().await.unwrap(),
                    envelope
                );
                drop(subscription.receiver);
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            }),
        )
        .await
        .unwrap();
    }
}
#[tokio::test]
async fn rejects_an_incompatible_daemon_during_handshake() {
    let (client, mut daemon) = UnixStream::pair().unwrap();
    let actual = DAEMON_PROTOCOL_VERSION + 1;
    let serve = async {
        assert!(matches!(
            read_frame::<Request>(&mut daemon).await.unwrap(),
            Request::Status
        ));
        write_frame(
            &mut daemon,
            &Reply::Ok(Response::Status(DaemonStatus {
                pid: 100,
                device: DeviceId([0; 32]),
                protocol_version: actual,
                build: "test build".into(),
            })),
        )
        .await
        .unwrap();
    };
    let (result, ()) = tokio::join!(handshake(client), serve);
    assert!(
        matches!(result, Err(Error::DaemonProtocolVersion { expected: DAEMON_PROTOCOL_VERSION, actual: received, build })
            if received == actual && build == "test build")
    );
}
