//! Agent-OS process service hosted by the resident daemon.

pub(crate) mod dispatch;
mod stream;
pub(crate) mod window;
mod window_output;

use std::{io, rc::Rc, time::Duration};

use octoii_client::rpc::SOCKET_NAME;
use tokio::{sync::watch, task::JoinSet, time};

use crate::{
    exec_peer::ExecEndpoint, ipc::LocalListener, ledger::service_error, manager::ProcManager,
};
use window::WindowService;

const IO_DEADLINE: Duration = Duration::from_secs(5);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const ATTACH_CHECK: Duration = Duration::from_millis(100);
const MAX_CONNECTIONS: usize = 128;

pub(crate) struct RpcServer {
    listener: LocalListener,
    runtime: Rc<ProcManager>,
    window: Rc<WindowService>,
    exec: ExecEndpoint,
}

impl RpcServer {
    pub(crate) async fn open(
        profile: &crate::LocalProfile,
        relays: Vec<octoii_tunnel::RelayEndpoint>,
    ) -> crate::Result<Self> {
        let directory = profile.directory().canonicalize()?;
        let socket = directory.join(SOCKET_NAME);
        let listener = LocalListener::bind(socket.clone()).await?;
        let mut runtime = ProcManager::open(profile, socket, None)
            .await
            .map_err(service_error)?;
        let exec = ExecEndpoint::bind(profile, relays)
            .await
            .map_err(io::Error::other)?;
        exec.publish_address(&exec.address())?;
        runtime.install_exec_endpoint(exec.clone());
        let runtime = Rc::new(runtime);
        let window = Rc::new(WindowService::open(directory, runtime.clone())?);
        Ok(Self {
            listener,
            runtime,
            window,
            exec,
        })
    }

    pub(crate) async fn serve(self, stopping: watch::Receiver<()>) -> crate::Result<()> {
        let Self {
            listener,
            runtime,
            window,
            exec,
        } = self;
        let result = tokio::try_join!(
            Self::serve_local(listener, runtime.clone(), window, stopping.clone()),
            Self::serve_exec(&exec, runtime, stopping),
        );
        exec.close().await;
        result.map(|_| ())
    }

    async fn serve_exec(
        endpoint: &ExecEndpoint,
        runtime: Rc<ProcManager>,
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

    async fn serve_local(
        listener: LocalListener,
        runtime: Rc<ProcManager>,
        window: Rc<WindowService>,
        mut stopping: watch::Receiver<()>,
    ) -> crate::Result<()> {
        let mut clients = JoinSet::new();
        let (close, closing) = watch::channel(());
        let maintenance_runtime = runtime.clone();
        let follower = window.clone();
        let follow_closing = closing.clone();
        clients.spawn_local(async move { follower.watch_follow(follow_closing).await });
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
                        clients.spawn_local(dispatch::connection(stream, runtime.clone(), window.clone(), closing.clone()));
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

#[cfg(test)]
mod tests {
    use super::stream::send_reply;
    use super::*;
    use bytes::Bytes;
    use octoii_client::{
        ipc::read_frame,
        rpc::{
            OctoiiClient, PROTOCOL, RpcCall, RpcClientError, RpcCredential, RpcError, RpcRequest,
        },
    };
    use octoii_core::Syscall;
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
        let client = OctoiiClient::new(socket, RpcCredential::Host([0x55; 32]));
        let serve = async {
            for error in &errors {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request: RpcRequest = read_frame(&mut socket).await.unwrap();
                assert_eq!(request.protocol, PROTOCOL);
                assert!(matches!(
                    request.call,
                    RpcCall::Syscall(Syscall::List { session: None })
                ));
                send_reply(&mut socket, Err(RpcError::from(error.clone())))
                    .await
                    .unwrap();
            }
        };
        let check = async {
            for expected in &errors {
                let error = client
                    .call_syscall(Syscall::List { session: None })
                    .await
                    .unwrap_err();
                assert!(matches!(error, RpcClientError::Remote(remote)
                        if matches!(remote.as_ref(), RpcError::Store(actual) if actual == expected)));
            }
        };
        tokio::join!(serve, check);
    }
}
