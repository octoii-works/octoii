//! Agent-OS process service hosted by the resident daemon.

mod builtin;
#[cfg(feature = "harnesses")]
mod direct;
mod files;
mod profiles;
mod pty;
mod pty_snapshots;
mod runtime;
mod search;
mod store;
mod structured;
mod terminal;
#[cfg(test)]
mod test_hub;
mod transcript;
mod transcript_socket;
mod ui;
mod ui_output;

use std::{io, rc::Rc, time::Duration};

use octoii_client::{
    ipc::{read_frame, write_frame},
    proc_os::{Frame, PROTOCOL_VERSION, ProcRpcError, Request, SOCKET_NAME},
};
use octoii_core::proc_kernel::{SyscallReply, TerminalFrame};
use octoii_term::{AttachFrame, TermState};
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    sync::watch,
    task::JoinSet,
    time::{self, timeout},
};

use crate::{exec_peer::ExecEndpoint, ipc::LocalListener};
use runtime::{Attached, Dispatch, Runtime};
use store::service_error;

pub use pty::run_term_holder_entry;

const IO_DEADLINE: Duration = Duration::from_secs(5);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(1);
const ATTACH_CHECK: Duration = Duration::from_millis(100);
const MAX_CONNECTIONS: usize = 128;

pub(crate) struct ProcServer {
    listener: LocalListener,
    runtime: Rc<Runtime>,
    ui: ui::UiServer,
    exec: ExecEndpoint,
}

impl ProcServer {
    pub(crate) async fn open(
        profile: &crate::LocalProfile,
        relays: Vec<octoii_tunnel::RelayEndpoint>,
    ) -> crate::Result<Self> {
        let directory = profile.directory().canonicalize()?;
        let socket = directory.join(SOCKET_NAME);
        let listener = LocalListener::bind(socket.clone()).await?;
        let mut runtime = Runtime::open(profile, socket, None)
            .await
            .map_err(service_error)?;
        let exec = ExecEndpoint::bind(profile, relays)
            .await
            .map_err(io::Error::other)?;
        exec.publish_address(&exec.address())?;
        runtime.install_exec_endpoint(exec.clone());
        let runtime = Rc::new(runtime);
        let ui = ui::UiServer::bind(directory, runtime.clone()).await?;
        Ok(Self {
            listener,
            runtime,
            ui,
            exec,
        })
    }

    pub(crate) async fn serve(self, stopping: watch::Receiver<()>) -> crate::Result<()> {
        let Self {
            listener,
            runtime,
            ui,
            exec,
        } = self;
        let result = tokio::try_join!(
            Self::serve_proc(listener, runtime.clone(), stopping.clone()),
            ui.serve(stopping.clone()),
            Self::serve_exec(&exec, runtime, stopping),
        );
        exec.close().await;
        result.map(|_| ())
    }

    async fn serve_exec(
        endpoint: &ExecEndpoint,
        runtime: Rc<Runtime>,
        mut stopping: watch::Receiver<()>,
    ) -> crate::Result<()> {
        let mut sessions = JoinSet::new();
        let mut published = None;
        let mut addresses = time::interval(RECONCILE_INTERVAL);
        addresses.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = stopping.changed() => break,
                Some(joined) = sessions.join_next() => log_connection(joined),
                _ = addresses.tick() => {
                    let address = endpoint.address();
                    if published.as_ref() != Some(&address) {
                        match endpoint.publish_address(&address) {
                            Ok(()) => published = Some(address),
                            Err(error) => tracing::warn!(%error, "could not update exec contact"),
                        }
                    }
                }
                connection = endpoint.accept() => {
                    let connection = connection.map_err(io::Error::other)?;
                    let runtime = runtime.clone();
                    sessions.spawn_local(async move { runtime.receive_exec(connection).await });
                }
            }
        }
        sessions.shutdown().await;
        Ok(())
    }

    async fn serve_proc(
        listener: LocalListener,
        runtime: Rc<Runtime>,
        mut stopping: watch::Receiver<()>,
    ) -> crate::Result<()> {
        let mut clients = JoinSet::new();
        let (close, closing) = watch::channel(());
        let maintenance_runtime = runtime.clone();
        let mut tick_closing = closing.clone();
        let worker = tokio::task::spawn_local(async move {
            let mut tick = time::interval(RECONCILE_INTERVAL);
            tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = tick_closing.changed() => break,
                    _ = tick.tick() => maintenance_runtime.tick().await,
                }
            }
        });
        let result = loop {
            tokio::select! {
                _ = stopping.changed() => break Ok(()),
                stream = listener.accept() => match stream {
                    Ok(stream) if clients.len() < MAX_CONNECTIONS => {
                        clients.spawn_local(connection(stream, runtime.clone(), closing.clone()));
                    }
                    Ok(_) => {}
                    Err(error) => break Err(error),
                },
                Some(joined) = clients.join_next() => log_connection(joined),
            }
        };
        drop(close);
        drop(listener);
        while let Some(joined) = clients.join_next().await {
            log_connection(joined);
        }
        worker.await.map_err(io::Error::other)?;
        result
    }
}

fn log_connection(result: Result<io::Result<()>, tokio::task::JoinError>) {
    if let Ok(Err(error)) = result
        && !matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
        )
    {
        tracing::debug!(%error, "Agent-OS connection ended");
    }
}

async fn connection(
    mut stream: UnixStream,
    runtime: Rc<Runtime>,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    let request: Request = tokio::select! {
        biased;
        _ = closing.changed() => return Ok(()),
        frame = timeout(IO_DEADLINE, read_frame(&mut stream)) => frame??,
    };
    if request.protocol_version != PROTOCOL_VERSION {
        return send(
            &mut stream,
            &Frame::reply(Err(ProcRpcError::UnsupportedProtocol)),
        )
        .await;
    }
    let result = tokio::select! {
        biased;
        _ = closing.changed() => return Ok(()),
        result = runtime.dispatch(request.credential, request.syscall) => result,
    };
    match result {
        Ok(Dispatch::Reply(reply)) => send_reply(&mut stream, Ok(reply)).await,
        Err(error) => send_reply(&mut stream, Err(error)).await,
        Ok(Dispatch::Transcript(tail)) => {
            transcript_socket::serve(&mut stream, &runtime, tail, closing).await
        }
        Ok(Dispatch::Attached(mut attached)) => {
            let result = stream_attachment(&mut stream, &runtime, &mut attached, closing).await;
            let _ = runtime
                .detach(
                    &attached.principal,
                    attached.reply.target,
                    attached.reply.viewer,
                    attached.reply.attachment_gen,
                )
                .await;
            result
        }
    }
}

async fn send_reply(
    stream: &mut UnixStream,
    reply: Result<SyscallReply, ProcRpcError>,
) -> io::Result<()> {
    send(stream, &Frame::reply(reply)).await
}

async fn stream_attachment(
    stream: &mut UnixStream,
    runtime: &Runtime,
    attached: &mut Attached,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    send(
        stream,
        &Frame::reply(Ok(SyscallReply::Attached(attached.reply.clone()))),
    )
    .await?;
    let mut check = time::interval(ATTACH_CHECK);
    check.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut inbound = [0; 1];
    loop {
        tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            _ = stream.read(&mut inbound) => return Ok(()),
            frame = attached.terminal.next_frame() => {
                let Some(frame) = frame else { return Ok(()); };
                if !runtime.can_stream(attached).await {
                    return Ok(());
                }
                if frame == AttachFrame::ResyncRequired {
                    let _ = runtime.detach(&attached.principal, attached.reply.target, attached.reply.viewer, attached.reply.attachment_gen).await;
                    return send(stream, &Frame::Terminal(TerminalFrame::ResyncRequired)).await;
                }
                send(stream, &Frame::Terminal(terminal::frame(frame))).await?;
            }
            _ = check.tick() => {
                if attached.handle.info().state != TermState::Running || !runtime.can_stream(attached).await {
                    return Ok(());
                }
            }
        }
    }
}

async fn send(stream: &mut UnixStream, frame: &Frame) -> io::Result<()> {
    timeout(IO_DEADLINE, write_frame(stream, frame)).await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use octoii_client::proc_os::{ProcClient, ProcClientError, ProcCredential};
    use octoii_core::proc_kernel::Syscall;
    use octoii_storage::{
        FenceState, HlcTimestamp, HostId, IntegrityKind, PreconditionKind, StoreError,
    };

    #[tokio::test]
    async fn structured_store_errors_survive_proc_socket_round_trip() {
        let errors = [
            StoreError::EpochFenced(FenceState::Unobserved),
            StoreError::EpochFenced(FenceState::NoLease {
                observed_epoch: None,
            }),
            StoreError::EpochFenced(FenceState::NoLease {
                observed_epoch: Some(u64::MAX),
            }),
            StoreError::EpochFenced(FenceState::Held {
                holder: HostId([0x52; 32]),
                epoch: 435,
                expires_hlc: HlcTimestamp {
                    physical_ms: 921_117,
                    logical: u32::MAX - 2,
                    node_id: 177,
                },
            }),
            StoreError::HeadConflict {
                current_hash: Some([0x97; 32]),
                current_epoch: Some(352),
                current_seq: Some(u64::MAX),
            },
            StoreError::PreconditionFailed {
                key: Bytes::from_static(b"\x00\x2f\x80"),
                kind: PreconditionKind::HashMismatch,
            },
            StoreError::GcPublicationFenced {
                cutoff_ms: u64::MAX - 1,
            },
            StoreError::IntegrityViolation(IntegrityKind::CursorVolumeMismatch),
        ];
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join(SOCKET_NAME);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = ProcClient::new(socket, ProcCredential::Host([0x55; 32]));
        let serve = async {
            for error in &errors {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request: Request = read_frame(&mut socket).await.unwrap();
                assert_eq!(request.protocol_version, PROTOCOL_VERSION);
                assert!(matches!(request.syscall, Syscall::List { session: None }));
                send_reply(&mut socket, Err(ProcRpcError::from(error.clone())))
                    .await
                    .unwrap();
            }
        };
        let check = async {
            for expected in &errors {
                let error = client
                    .call(Syscall::List { session: None })
                    .await
                    .unwrap_err();
                assert!(matches!(error, ProcClientError::Remote(remote)
                        if matches!(remote.as_ref(), ProcRpcError::Store(actual) if actual == expected)));
            }
        };
        tokio::join!(serve, check);
    }
}
