//! Daemon commands and the client-owned read-side projection.

use std::{
    cell::RefCell,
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
    stream::{LiveEventBus, LiveReceiver},
};
use siphon_store::{DeviceId, ScopeId};
use tokio::{
    net::UnixStream,
    sync::{Mutex, mpsc},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep, timeout},
};

use super::{
    DaemonStatus, Event, Reply, Request, Response, SOCKET_NAME, TurnReceipt, read_frame,
    write_frame,
};
use crate::{
    Error, ReadProfile, Result, TurnOutcome,
    facade::{Command, Reply as CommandReply, reply},
    reactive::{ReactiveStore, Source},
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
    store: ReactiveStore,
    state: Mutex<ReadState>,
}

struct ReadState {
    profile: ReadProfile,
    catalog: ProjectedScope,
    threads: BTreeMap<ScopeId, BoundThread>,
}

struct BoundThread {
    thread: String,
    snapshot: ProjectedScope,
    feed: ThreadFeed,
}

type FeedBus = Rc<RefCell<Option<LiveEventBus>>>;

struct ThreadFeed {
    bus: FeedBus,
    task: JoinHandle<()>,
}

impl Drop for ThreadFeed {
    fn drop(&mut self) {
        self.task.abort();
        self.bus.borrow_mut().take();
    }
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
        let status = timeout(STARTUP_TIMEOUT, exchange(connection, Request::Status))
            .await
            .map_err(|_| startup_timeout())??;
        let Response::Status(status) = status else {
            return Err(Error::DaemonProtocol("expected daemon status"));
        };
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
                store,
                state: Mutex::new(state),
            },
            events,
            status.device,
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
            Command::Open(thread, done) => reply(done, self.open_thread(&thread).await),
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
            Command::FocusView(thread, view, done) => {
                let result = self.open_thread(&thread).await;
                reply(
                    done,
                    result.and_then(|_| self.store.focus_view(thread, view)),
                );
            }
            Command::Search(query, done) => {
                reply(done, self.store.search(&query));
            }
            Command::Live(thread, done) => reply(done, self.subscribe_live(&thread).await),
            Command::Sync(endpoint, done) => {
                reply(done, self.ack(Request::SyncNow { endpoint }).await)
            }
            Command::SyncPeer(device, config, done) => {
                reply(done, self.ack(Request::SyncPeer { device, config }).await);
            }
            Command::DaemonStatus(done) => reply(done, self.status().await),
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

    async fn status(&self) -> Result<DaemonStatus> {
        match self.request(Request::Status).await? {
            Response::Status(status) => Ok(status),
            _ => Err(Error::DaemonProtocol("expected daemon status")),
        }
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

    async fn open_thread(&self, thread: &str) -> Result<ThreadSummary> {
        let response = self.request(Request::OpenThread(thread.into())).await?;
        if thread_id(response)? != thread {
            return Err(Error::DaemonProtocol("unexpected thread id"));
        }
        let mut state = self.state.lock().await;
        state.update_catalog(&self.store).await?;
        let summary = self
            .store
            .snapshot()
            .catalog
            .threads
            .get(thread)
            .cloned()
            .ok_or_else(|| Error::UnknownThread(thread.into()))?;
        let id = summary.scope_id;
        let ReadState {
            profile, threads, ..
        } = &mut *state;
        if let Some(bound) = threads.get_mut(&id) {
            let stream = if bound.feed.task.is_finished() {
                let stream = self.watch_thread(thread).await?;
                profile.refresh().await?;
                Some(stream)
            } else {
                None
            };
            profile
                .project_scope(
                    id,
                    &Source::Thread(thread.into()),
                    &mut bound.snapshot,
                    &self.store,
                )
                .await?;
            if let Some(stream) = stream {
                bound.feed = ThreadFeed::start(stream, thread, &self.store);
            }
        } else {
            let stream = self.watch_thread(thread).await?;
            profile.refresh().await?;
            let mut snapshot = ProjectedScope::default();
            profile
                .project_scope(
                    id,
                    &Source::Thread(thread.into()),
                    &mut snapshot,
                    &self.store,
                )
                .await?;
            threads.insert(
                id,
                BoundThread {
                    thread: thread.into(),
                    snapshot,
                    feed: ThreadFeed::start(stream, thread, &self.store),
                },
            );
        }
        Ok(summary)
    }

    async fn delete_thread(&self, thread: &str) -> Result<()> {
        self.ack(Request::DeleteThread(thread.into())).await?;
        self.state
            .lock()
            .await
            .threads
            .retain(|_, bound| bound.thread != thread);
        self.store.remove_thread(thread)
    }

    async fn focus_thread(&self, thread: Option<String>) -> Result<()> {
        if let Some(thread) = &thread {
            self.open_thread(thread).await?;
        }
        self.store.focus_thread(thread)
    }

    async fn turn(&self, request: Request, thread: &str) -> Result<TurnOutcome> {
        let scope = self.open_thread(thread).await?.scope_id;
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

    async fn subscribe_live(&self, thread: &str) -> Result<LiveReceiver> {
        let summary = self.open_thread(thread).await?;
        let state = self.state.lock().await;
        state
            .threads
            .get(&summary.scope_id)
            .and_then(|bound| {
                bound
                    .feed
                    .bus
                    .borrow()
                    .as_ref()
                    .map(LiveEventBus::subscribe)
            })
            .ok_or(Error::RuntimeStopped)
    }

    async fn watch_thread(&self, thread: &str) -> Result<UnixStream> {
        timeout(
            STARTUP_TIMEOUT,
            watch(&self.socket, Request::WatchThread(thread.into())),
        )
        .await
        .map_err(|_| startup_timeout())?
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
                Event::Live(_) => return Err(Error::DaemonProtocol("live event on change stream")),
            }
        }
    }
}

impl ThreadFeed {
    fn start(stream: UnixStream, thread: &str, store: &ReactiveStore) -> Self {
        let thread = thread.to_owned();
        let store = store.clone();
        let bus = Rc::new(RefCell::new(Some(LiveEventBus::new(LIVE_CAPACITY))));
        let feed = Rc::clone(&bus);
        let task = tokio::task::spawn_local(async move {
            let result = relay_thread(stream, &thread, &store, &feed).await;
            feed.borrow_mut().take();
            if let Err(error) = result {
                tracing::debug!(%thread, %error, "daemon thread subscription stopped");
            }
        });
        Self { bus, task }
    }
}

impl ReadState {
    async fn update_catalog(&mut self, store: &ReactiveStore) -> Result<()> {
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

async fn relay_thread(
    mut stream: UnixStream,
    thread: &str,
    store: &ReactiveStore,
    feed: &FeedBus,
) -> Result<()> {
    loop {
        let Event::Live(envelope) = read_frame(&mut stream).await? else {
            return Err(Error::DaemonProtocol("non-live event on thread stream"));
        };
        let borrow = feed.borrow();
        let Some(bus) = borrow.as_ref() else {
            return Ok(());
        };
        if envelope.sequence <= bus.watermark() {
            continue;
        }
        store.envelope(thread, envelope.clone())?;
        bus.advance_watermark(envelope.sequence - 1);
        let bus = match envelope.generation {
            Some(generation) => bus.for_generation(generation),
            None => bus.clone(),
        };
        bus.publish(envelope.event);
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
