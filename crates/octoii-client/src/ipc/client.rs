//! Unix transport for the application runtime contract.

use std::{
    io::ErrorKind,
    num::NonZeroUsize,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    time::Duration,
};

use futures_util::stream;
use octoii_core::{
    secrets::Redacted,
    stream::{LiveEventBus, LiveSubscription},
};
use tokio::{
    net::UnixStream,
    time::{Instant, sleep, timeout},
};

use super::{
    DAEMON_PROTOCOL_VERSION, DaemonStatus, RuntimeEvent, RuntimeOp, RuntimeReply, SOCKET_NAME,
    VaultInput, VaultOp, WireReply, read_frame, write_frame,
};
use crate::{Backend, BackendConnection, Error, Result, profile::Identity};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_RETRY: Duration = Duration::from_millis(25);
const LIVE_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();

pub async fn execute_code_mode(
    directory: &Path,
    request: super::CodeModeRequest,
) -> Result<octoii_core::agent::CodeModeReceipt> {
    execute_code_mode_with_progress(directory, request, |_| {}).await
}

pub async fn execute_code_mode_with_progress(
    directory: &Path,
    request: super::CodeModeRequest,
    mut progress: impl FnMut(super::CodeModeProgress),
) -> Result<octoii_core::agent::CodeModeReceipt> {
    let socket = directory.join(SOCKET_NAME);
    handshake(connect_socket(&socket).await?).await?;
    let mut stream = connect_socket(&socket).await?;
    write_frame(&mut stream, &RuntimeOp::CodeMode(request)).await?;
    loop {
        match read_frame::<WireReply>(&mut stream)
            .await?
            .map_err(Error::from)?
        {
            RuntimeReply::CodeMode(receipt) => return Ok(receipt),
            RuntimeReply::CodeModeProgress(update) => progress(update),
            _ => return Err(Error::DaemonProtocol("expected a CodeMode frame")),
        }
    }
}

pub(crate) async fn connect(
    directory: &Path,
    executable: Option<&Path>,
    hub: Option<&str>,
) -> Result<BackendConnection> {
    let socket = directory.join(SOCKET_NAME);
    let connection = match connect_socket(&socket).await {
        Ok(connection) => connection,
        Err(Error::DaemonUnavailable(_)) if let Some(executable) = executable => {
            if let Some(hub) = hub {
                hub.parse::<crate::SyncEndpoint>()?;
            }
            Identity::load(directory)?;
            if !directory
                .join(crate::profile::MEMBERSHIP_FILE)
                .try_exists()?
            {
                return Err(Error::Uninitialized);
            }
            spawn_daemon(executable, directory, hub)?;
            wait_for_socket(&socket).await?
        }
        Err(error) => return Err(error),
    };
    let status = handshake(connection).await?;
    let changes = timeout(STARTUP_TIMEOUT, watch(&socket, RuntimeOp::WatchChanges))
        .await
        .map_err(|_| startup_timeout())??;
    Ok(BackendConnection {
        backend: Rc::new(SocketBackend(socket)),
        events: Box::pin(stream::unfold(changes, |mut socket| async move {
            let event = read_frame(&mut socket).await.map_err(Error::from);
            Some((event, socket))
        })),
        device: status.device,
        status: Some(status),
        cache: None,
    })
}

struct SocketBackend(PathBuf);

#[async_trait::async_trait(?Send)]
impl Backend for SocketBackend {
    async fn execute(&self, op: RuntimeOp) -> Result<RuntimeReply> {
        exchange(connect_socket(&self.0).await?, op).await
    }

    async fn write_vault(&self, op: VaultOp, value: Redacted<String>) -> Result<RuntimeReply> {
        let mut stream = connect_socket(&self.0).await?;
        write_frame(&mut stream, &RuntimeOp::Vault(op)).await?;
        let reply = read_frame::<WireReply>(&mut stream).await??;
        if !matches!(reply, RuntimeReply::VaultReady) {
            return Err(Error::DaemonProtocol("expected vault admission"));
        }
        write_frame(&mut stream, &VaultInput(value)).await?;
        Ok(read_frame::<WireReply>(&mut stream).await??)
    }

    async fn subscribe_live(&self, thread: &str) -> Result<LiveSubscription> {
        subscribe_live(&self.0, thread).await
    }
}

async fn handshake(stream: UnixStream) -> Result<DaemonStatus> {
    let response = timeout(STARTUP_TIMEOUT, exchange(stream, RuntimeOp::Status))
        .await
        .map_err(|_| startup_timeout())?
        .map_err(|error| match error {
            Error::Io(error) if error.kind() == ErrorKind::InvalidData => Error::DaemonProtocol(
                "incompatible daemon status response. Restart the daemon with the matching build",
            ),
            error => error,
        })?;
    let RuntimeReply::Status(status) = response else {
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

async fn subscribe_live(path: &Path, thread: &str) -> Result<LiveSubscription> {
    let (stream, snapshot) = timeout(STARTUP_TIMEOUT, async {
        let mut stream = watch(path, RuntimeOp::WatchThread(thread.into())).await?;
        let RuntimeEvent::LiveSnapshot(snapshot) = read_frame(&mut stream).await? else {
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
        let RuntimeEvent::Live(envelope) = event else {
            return Err(Error::DaemonProtocol("expected a live envelope"));
        };
        if envelope.sequence <= sequence {
            return Err(Error::DaemonProtocol("live sequence did not advance"));
        }
        sequence = envelope.sequence;
        bus.forward(envelope);
    }
}

fn ack(response: RuntimeReply) -> Result<()> {
    match response {
        RuntimeReply::Ack => Ok(()),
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

async fn exchange(mut stream: UnixStream, request: RuntimeOp) -> Result<RuntimeReply> {
    write_frame(&mut stream, &request).await?;
    read_frame::<WireReply>(&mut stream)
        .await?
        .map_err(Error::from)
}

async fn watch(path: &Path, request: RuntimeOp) -> Result<UnixStream> {
    let mut stream = connect_socket(path).await?;
    write_frame(&mut stream, &request).await?;
    ack(read_frame::<WireReply>(&mut stream)
        .await?
        .map_err(Error::from)?)?;
    Ok(stream)
}

fn spawn_daemon(executable: &Path, directory: &Path, hub: Option<&str>) -> Result<()> {
    let mut command = Command::new(executable);
    command.arg("--data-dir").arg(directory).arg("daemon");
    if let Some(hub) = hub {
        command.arg("--sync").arg(hub);
    }
    let mut child = command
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
    use super::*;
    use crate::DeviceId;
    use octoii_core::stream::{LiveEnvelope, LiveEvent, LiveSnapshot};
    use tokio::{io::AsyncReadExt, net::UnixListener, task::LocalSet};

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
                read_frame::<RuntimeOp>(&mut stream).await.unwrap(),
                RuntimeOp::WatchThread(thread) if thread == "thread"
            ));
            write_frame(&mut stream, &WireReply::Ok(RuntimeReply::Ack))
                .await
                .unwrap();
            write_frame(&mut stream, &RuntimeEvent::LiveSnapshot(snapshot.clone()))
                .await
                .unwrap();
            write_frame(&mut stream, &RuntimeEvent::Live(envelope.clone()))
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
    #[tokio::test]
    async fn rejects_an_incompatible_daemon_during_handshake() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        let actual = DAEMON_PROTOCOL_VERSION + 1;
        let serve = async {
            assert!(matches!(
                read_frame::<RuntimeOp>(&mut daemon).await.unwrap(),
                RuntimeOp::Status
            ));
            write_frame(
                &mut daemon,
                &WireReply::Ok(RuntimeReply::Status(DaemonStatus {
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
}
