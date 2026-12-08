//! Agent-OS process service hosted by the resident daemon.

pub(crate) mod dispatch;
mod network;
mod stream;
pub(crate) mod transport;

use std::{io, rc::Rc, time::Duration};

use octoii_protocol::rpc::SOCKET_NAME;
use tokio::{sync::watch, task::JoinSet, time};

use crate::{
    exec::{ProcManager, command_dispatch::CommandOwner},
    ipc::LocalListener,
    peer_mesh::transport::ExecEndpoint,
    store::service_error,
};

const IO_DEADLINE: Duration = Duration::from_secs(5);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const ATTACH_CHECK: Duration = Duration::from_millis(100);
const MAX_CONNECTIONS: usize = 128;

pub(crate) struct RpcServer {
    listener: LocalListener,
    runtime: Rc<ProcManager>,
    exec: ExecEndpoint,
    commands: CommandOwner,
}

impl RpcServer {
    pub(crate) async fn open(
        profile: &crate::LocalProfile,
        relays: Vec<octoii_tunnel::RelayEndpoint>,
        publish_pin: Option<String>,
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
        let exec = match publish_pin {
            Some(pin) => exec.with_publish_pin(pin),
            None => exec,
        };
        runtime
            .install_exec_endpoint(exec.clone())
            .await
            .map_err(service_error)?;
        let runtime = Rc::new(runtime);
        let commands = runtime.start_tool_commands().await.map_err(service_error)?;
        Ok(Self {
            listener,
            runtime,
            exec,
            commands,
        })
    }

    pub(crate) fn release_restart(&self) -> watch::Receiver<()> {
        self.runtime.release_restart()
    }

    pub(crate) async fn serve(self, stopping: watch::Receiver<()>) -> crate::Result<()> {
        let Self {
            listener,
            runtime,
            exec,
            commands,
        } = self;
        let result = tokio::try_join!(
            Self::serve_local(listener, runtime.clone(), stopping.clone()),
            Self::serve_exec(&exec, runtime.clone(), stopping.clone()),
            Self::serve_config(runtime.clone(), stopping.clone()),
            Self::serve_automation(runtime.clone(), stopping.clone()),
            async {
                crate::synced_home::serve(
                    runtime.state.profile_root.clone(),
                    octoii_storage::HostId(runtime.kernel.host().0),
                    runtime.clock.clone(),
                    runtime.store.clone(),
                    stopping,
                )
                .await;
                Ok(())
            },
        );
        let closed = commands.close().await.map_err(service_error);
        exec.close().await;
        runtime.mcp.shutdown().await;
        let shutdown = runtime.shutdown_store().await.map_err(service_error);
        result.map(|_| ()).and(closed).and(shutdown)
    }

    async fn serve_config(
        runtime: Rc<ProcManager>,
        mut stopping: watch::Receiver<()>,
    ) -> crate::Result<()> {
        let mut tick = time::interval(RECONCILE_INTERVAL);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let config = &runtime.state.config;
        let mut updates = config.subscribe();
        loop {
            tokio::select! {
                biased;
                _ = stopping.changed() => return Ok(()),
                update = updates.recv() => {
                    use octoii_protocol::config_rpc::ConfigEvent;
                    match update {
                        Ok(ConfigEvent::Snapshot(snapshot)) => runtime.mcp.invalidate(snapshot.workspace),
                        Ok(ConfigEvent::Diagnostic { workspace, .. }) => runtime.mcp.invalidate(workspace),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => runtime.mcp.invalidate(None),
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                    }
                }
                _ = tick.tick() => {
                    config.poll(&runtime.kernel, &runtime.store).await;
                }
            }
        }
    }

    async fn serve_automation(
        runtime: Rc<ProcManager>,
        mut stopping: watch::Receiver<()>,
    ) -> crate::Result<()> {
        let mut tick = time::interval(RECONCILE_INTERVAL);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = stopping.changed() => return Ok(()),
                _ = tick.tick() => runtime.tick_automation().await,
            }
        }
    }

    async fn serve_exec(
        endpoint: &ExecEndpoint,
        runtime: Rc<ProcManager>,
        mut stopping: watch::Receiver<()>,
    ) -> crate::Result<()> {
        use octoii_runtime::lifecycle::{PowerAssertion, SleepObserver};

        let mut sessions = JoinSet::new();
        let mut wake_sample = network::Tracker::default();
        let mut lifecycle = crate::platform::Lifecycle::start()
            .map_err(|error| {
                tracing::warn!(%error, "native lifecycle observation is unavailable");
            })
            .ok();
        let mut native_wake = lifecycle.as_ref().map(SleepObserver::subscribe);
        let mut wake_tick = time::interval(RECONCILE_INTERVAL);
        wake_tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut recovery: Option<tokio::task::AbortHandle> = None;
        let mut addresses = time::interval(std::time::Duration::from_secs(5));
        addresses.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut contact_refresh: Option<tokio::task::AbortHandle> = None;
        loop {
            tokio::select! {
                biased;
                _ = stopping.changed() => break,
                Some(joined) = sessions.join_next() => log_connection(joined),
                native_resume = network::wait_sample(&mut wake_tick, &mut native_wake) => {
                    if let Some(lifecycle) = &mut lifecycle
                        && let Err(error) = lifecycle.set_working(runtime.local_working())
                    {
                        tracing::debug!(%error, "could not update power assertion");
                    }
                    let (wall, monotonic) = octoii_runtime::HostClock::sample_system();
                    if let Some(change) = wake_sample.observe(
                        wall, monotonic, endpoint.interface_addrs(),
                        native_resume,
                    ) {
                        if let Some(previous) = recovery.take() {
                            previous.abort();
                        }
                        let endpoint = endpoint.clone();
                        let runtime = runtime.clone();
                        recovery = Some(sessions.spawn_local(async move {
                            tokio::join!(
                                endpoint.reconnect_known(),
                                runtime.recover_network(change.resumed, change.suspend_gap),
                            );
                            Ok(())
                        }));
                    }
                }
                _ = addresses.tick() => {
                    if contact_refresh.as_ref().is_none_or(tokio::task::AbortHandle::is_finished) {
                        let runtime = runtime.clone();
                        contact_refresh = Some(sessions.spawn_local(async move {
                            if let Err(error) = runtime.refresh_host_contacts().await {
                                tracing::warn!(%error, "could not update Host contact");
                            }
                            Ok(())
                        }));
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
        mut stopping: watch::Receiver<()>,
    ) -> crate::Result<()> {
        let mut clients = JoinSet::new();
        let (close, closing) = watch::channel(());
        let maintenance_runtime = runtime.clone();
        let mut tick_closing = closing.clone();
        let mut worker = JoinSet::new();
        worker.spawn_local(async move {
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
                        clients.spawn_local(dispatch::connection(stream, runtime.clone(), closing.clone()));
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
        let maintenance = worker
            .join_next()
            .await
            .expect("maintenance task was started")
            .map_err(io::Error::other);
        result.and(maintenance)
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
    use crate::error::DaemonError;
    use bytes::Bytes;
    use octoii_protocol::syscall::Syscall;
    use octoii_storage::{
        FenceState, HlcTimestamp, HostId, IntegrityKind, PreconditionKind, StoreError,
    };
    use {
        crate::rpc::transport::read_frame,
        octoii_client::client::{OctoiiClient, RpcClientError},
        octoii_protocol::rpc::{PROTOCOL, RpcCall, RpcCredential, RpcError, RpcRequest},
    };

    #[tokio::test]
    async fn shutdown_releases_the_store_even_with_a_retained_runtime_handle() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let directory = tempfile::tempdir().unwrap();
                let profile = crate::test_profile::init(directory.path()).await.unwrap();
                let server = RpcServer::open(&profile, Vec::new(), None).await.unwrap();
                let old_runtime = server.runtime.clone();
                let (stop, stopping) = watch::channel(());
                stop.send(()).unwrap();
                time::timeout(IO_DEADLINE, server.serve(stopping))
                    .await
                    .unwrap()
                    .unwrap();

                // Keep the old actor sender alive to verify explicit shutdown
                // released the writer rather than relying on its final drop.
                let reopened = RpcServer::open(&profile, Vec::new(), None).await.unwrap();
                assert!(old_runtime.host_profiles().await.is_err());
                let (stop, stopping) = watch::channel(());
                stop.send(()).unwrap();
                time::timeout(IO_DEADLINE, reopened.serve(stopping))
                    .await
                    .unwrap()
                    .unwrap();
            })
            .await;
    }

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
                    RpcCall::Syscall(call) if matches!(*call, Syscall::List { session: None })
                ));
                send_reply(&mut socket, Err(DaemonError::from(error.clone())))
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
                        if matches!(remote.as_ref(), RpcError::Store(actual)
                            if *actual == crate::error::storage_error(expected.clone()))));
            }
        };
        tokio::join!(serve, check);
    }
}
