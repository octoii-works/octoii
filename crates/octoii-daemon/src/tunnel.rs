//! Serve registered local workspaces and the opaque sync protocol on one tunnel.

use std::{io, sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use octoii_runtime::{EXEC_ALPN, hub::PEER_HUB_ALPN};
use octoii_tunnel::{Router, STUN_SERVER, Tunnel};
use siphon_sandbox::{LocalExecutor, SandboxError};
use tokio::sync::{mpsc, oneshot};

use crate::{
    Error, LocalProfile, Result,
    peer_sync::{PeerSyncHandler, PeerSyncInbox},
    remote_exec::{RemoteExecHandler, WorkspaceResolver},
    sandbox,
};

pub struct TunnelServeConfig {
    pub relays: Vec<String>,
    pub stun: Vec<String>,
}

impl Default for TunnelServeConfig {
    fn default() -> Self {
        Self {
            relays: Vec::new(),
            stun: vec![STUN_SERVER.into()],
        }
    }
}

pub(crate) struct TunnelService {
    tunnel: Arc<Tunnel>,
    sync: PeerSyncInbox,
    workspaces: mpsc::Receiver<ResolveWorkspace>,
}

impl TunnelServeConfig {
    pub(crate) async fn bind(self, profile: &LocalProfile) -> Result<TunnelService> {
        let (sync, inbox) = PeerSyncHandler::new();
        let (send, workspaces) = mpsc::channel(32);
        let router = Router::builder()
            .admission_policy(profile.tunnel_authorizer()?)
            .route(PEER_HUB_ALPN, sync)
            .route(EXEC_ALPN, RemoteExecHandler::new(LocalWorkspaces(send)))
            .build();
        let tunnel = profile
            .bind_tunnel(&router, &self.relays, &self.stun)
            .await?;
        Ok(TunnelService {
            tunnel,
            sync: inbox,
            workspaces,
        })
    }
}

impl TunnelService {
    pub(crate) async fn serve(self, profile: &LocalProfile) -> Result<()> {
        tokio::select! {
            result = self.sync.serve(profile) => result,
            () = serve_workspaces(profile, self.workspaces) => Ok(()),
            () = maintain(profile, &self.tunnel) => Ok(()),
        }
    }
}

async fn maintain(profile: &LocalProfile, tunnel: &Tunnel) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if let Err(error) = profile.refresh_tunnel_roster() {
            tracing::warn!(%error, "tunnel roster refresh failed");
        }
        if let Err(error) = profile.advertise_tunnel(tunnel).await {
            tracing::warn!(%error, "tunnel address publication failed");
        }
    }
}

struct ResolveWorkspace {
    id: String,
    reply: oneshot::Sender<siphon_sandbox::Result<LocalExecutor>>,
}

struct LocalWorkspaces(mpsc::Sender<ResolveWorkspace>);

impl WorkspaceResolver for LocalWorkspaces {
    fn resolve<'a>(
        &'a self,
        workspace_id: &'a str,
    ) -> BoxFuture<'a, siphon_sandbox::Result<LocalExecutor>> {
        Box::pin(async move {
            let (reply, resolved) = oneshot::channel();
            self.0
                .send(ResolveWorkspace {
                    id: workspace_id.into(),
                    reply,
                })
                .await
                .map_err(|_| SandboxError::Unsupported("workspace service has stopped"))?;
            resolved
                .await
                .map_err(|_| SandboxError::Unsupported("workspace service has stopped"))?
        })
    }
}

async fn serve_workspaces(profile: &LocalProfile, mut requests: mpsc::Receiver<ResolveWorkspace>) {
    while let Some(ResolveWorkspace { id, reply }) = requests.recv().await {
        if !reply.is_closed() {
            let _ = reply.send(workspace_executor(profile, &id).await);
        }
    }
}

async fn workspace_executor(
    profile: &LocalProfile,
    id: &str,
) -> siphon_sandbox::Result<LocalExecutor> {
    let root = profile
        .workspace_root(id)
        .await
        .map_err(|error| match error {
            Error::UnknownWorkspace(_) | Error::RemoteWorkspace(_) => {
                SandboxError::Invalid("workspace is not registered on this device")
            }
            error => SandboxError::Io(io::Error::other(error)),
        })?;
    sandbox::executor(Some(&root)).map_err(|error| match error {
        Error::Sandbox(error) => error,
        error => SandboxError::Io(io::Error::other(error)),
    })
}

#[cfg(test)]
mod tests {
    use octoii_client::{NewThread, PeerTunnelConfig};
    use octoii_core::{
        agent::{InboxItem, MessagePart, UserMessage},
        catalog::{DeviceProfile, device_key},
        llm::InputContent,
        permissions::Mode,
        schema::INBOX,
    };
    use siphon_db::KeyRange;
    use siphon_sandbox::Executor;
    use siphon_store::{DeviceId, ScopeId};

    use super::*;

    fn message(device: DeviceId, text: &str) -> InboxItem {
        InboxItem::SubmitMessage(UserMessage {
            sender_device: device,
            parts: vec![MessagePart::Content(InputContent::text(text))],
            active_view: None,
        })
    }

    async fn assert_scope_converged(owner: &LocalProfile, peer: &LocalProfile, id: ScopeId) {
        let left = owner.scope(id).unwrap();
        let right = peer.scope(id).unwrap();
        let left = left.reader();
        let right = right.reader();
        let left_snapshot = left.snapshot().await.unwrap();
        let right_snapshot = right.snapshot().await.unwrap();
        assert_eq!(left_snapshot.ref_hash(), right_snapshot.ref_hash());
        assert_eq!(
            left.range(&left_snapshot, KeyRange::default())
                .await
                .unwrap(),
            right
                .range(&right_snapshot, KeyRange::default())
                .await
                .unwrap(),
        );
    }

    #[tokio::test]
    async fn roster_authorized_profiles_converge_catalog_and_thread_bytes_over_a_direct_tunnel() {
        let owner_dir = tempfile::tempdir().unwrap();
        let peer_dir = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(owner_dir.path()).await.unwrap();
        let thread = owner
            .create_thread(NewThread {
                title: "Direct peer sync".into(),
                model: "fixture/unused".into(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let request = LocalProfile::device_request(peer_dir.path(), "Peer".into()).unwrap();
        let grant = owner.add_device(&request).await.unwrap();
        let peer = LocalProfile::join(peer_dir.path(), grant, owner.authority_id())
            .await
            .unwrap();

        let (sync, inbox) = PeerSyncHandler::new();
        let router = Router::builder()
            .admission_policy(owner.tunnel_authorizer().unwrap())
            .route(PEER_HUB_ALPN, sync)
            .build();
        let tunnel = owner.bind_tunnel(&router, &[], &[]).await.unwrap();
        let address = tunnel.addr();
        assert_eq!(address.peer.to_bytes(), owner.device_id().0);
        assert!(!address.direct.is_empty());
        owner.advertise_tunnel(&tunnel).await.unwrap();
        owner
            .enqueue(
                &thread.id,
                &message(owner.device_id(), "initial thread bytes"),
            )
            .await
            .unwrap();

        let exercise = async {
            assert!(peer.threads().await.unwrap().is_empty());
            peer.sync_peer(
                owner.device_id(),
                PeerTunnelConfig {
                    relays: vec![],
                    direct_addrs: address.direct,
                },
            )
            .await
            .unwrap();
            assert_eq!(peer.thread(&thread.id).await.unwrap().title, thread.title);
            let advertised = peer
                .catalog_value::<DeviceProfile>(device_key(owner.device_id()))
                .await
                .unwrap()
                .unwrap();
            assert!(!advertised.direct_addrs.is_empty());
            assert_scope_converged(&owner, &peer, owner.catalog().id()).await;
            assert_scope_converged(&owner, &peer, thread.scope_id).await;

            owner
                .set_secret("owner-only", "owner".into())
                .await
                .unwrap();
            peer.set_secret("peer-only", "peer".into()).await.unwrap();
            owner
                .enqueue(&thread.id, &message(owner.device_id(), "from owner"))
                .await
                .unwrap();
            peer.enqueue(&thread.id, &message(peer.device_id(), "from peer"))
                .await
                .unwrap();
            peer.sync_peer(owner.device_id(), PeerTunnelConfig::default())
                .await
                .unwrap();
            assert_eq!(
                owner.secret_names().await.unwrap(),
                ["owner-only", "peer-only"]
            );
            let scope = peer.scope(thread.scope_id).unwrap();
            let reader = scope.reader();
            let snapshot = reader.snapshot().await.unwrap();
            assert_eq!(
                reader
                    .range(&snapshot, KeyRange::prefix(INBOX))
                    .await
                    .unwrap()
                    .len(),
                3
            );
            assert_scope_converged(&owner, &peer, owner.catalog().id()).await;
            assert_scope_converged(&owner, &peer, thread.scope_id).await;
        };
        tokio::select! {
            outcome = tokio::time::timeout(Duration::from_secs(20), exercise) => outcome.unwrap(),
            result = inbox.serve(&owner) => panic!("peer sync service stopped: {result:?}"),
        }
        tunnel.close().await;
    }

    #[tokio::test]
    async fn peer_path_crosses_uds_without_replacing_unrelated_thread_projections() {
        use octoii_client::RuntimeHandle;
        use octoii_client::reactive::PeerRoute;

        let owner_dir = tempfile::tempdir_in("/tmp").unwrap();
        let peer_dir = tempfile::tempdir_in("/tmp").unwrap();
        let owner = LocalProfile::init(owner_dir.path()).await.unwrap();
        let first = owner
            .create_thread(NewThread {
                title: "Open thread".into(),
                model: "fixture/unused".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let other = owner
            .create_thread(NewThread {
                title: "Unrelated thread".into(),
                model: "fixture/unused".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let request = LocalProfile::device_request(peer_dir.path(), "Peer".into()).unwrap();
        let grant = owner.add_device(&request).await.unwrap();
        let peer = LocalProfile::join(peer_dir.path(), grant, owner.authority_id())
            .await
            .unwrap();
        let (handler, inbox) = PeerSyncHandler::new();
        let router = Router::builder()
            .admission_policy(peer.tunnel_authorizer().unwrap())
            .route(PEER_HUB_ALPN, handler)
            .build();
        let peer_tunnel = peer.bind_tunnel(&router, &[], &[]).await.unwrap();
        let direct_addrs = peer_tunnel.addr().direct;
        assert!(!direct_addrs.is_empty());
        let peer_key = hex::encode(peer.device_id().0);
        let daemon = crate::Daemon::new(owner, None);
        let (stop, stopped) = oneshot::channel();
        let server = daemon.run_until(
            TunnelServeConfig {
                relays: vec![],
                stun: vec![],
            },
            None,
            async {
                let _ = stopped.await;
            },
        );
        let exercise = async {
            let client = loop {
                match RuntimeHandle::connect_daemon(owner_dir.path()).await {
                    Ok(client) => break client,
                    Err(octoii_client::Error::DaemonUnavailable(_)) => {
                        tokio::time::sleep(Duration::from_millis(5)).await
                    }
                    Err(error) => panic!("daemon connection failed: {error}"),
                }
            };
            client.open_thread(&first.id).await.unwrap();
            client.open_thread(&other.id).await.unwrap();
            let store = client.reactive();
            let before = store.snapshot();
            let mut updates = store.subscribe();
            let paths = async {
                updates
                    .wait_for(|p| p.catalog.peer_paths.contains_key(&peer_key))
                    .await
                    .unwrap()
                    .clone()
            };
            let (synced, during) = tokio::join!(
                client.sync_peer(
                    peer.device_id(),
                    PeerTunnelConfig {
                        relays: vec![],
                        direct_addrs
                    }
                ),
                paths,
            );
            synced.unwrap();
            assert_eq!(during.catalog.peer_paths[&peer_key].via, PeerRoute::Direct);
            assert!(Arc::ptr_eq(
                &before.threads[&other.id],
                &during.threads[&other.id]
            ));
            assert!(Arc::ptr_eq(
                &before.threads[&first.id],
                &during.threads[&first.id]
            ));
            client.shutdown().await.unwrap();
            stop.send(()).unwrap();
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(20), async {
                let (served, ()) = tokio::join!(server, exercise);
                served.unwrap();
            }) => result.unwrap(),
            result = inbox.serve(&peer) => panic!("peer sync stopped: {result:?}"),
        }
        assert!(!owner_dir.path().join("daemon.sock").exists());
        peer_tunnel.close().await;
    }

    #[tokio::test]
    async fn one_daemon_tunnel_syncs_and_confines_every_registered_workspace() {
        let root = tempfile::tempdir().unwrap();
        let one = root.path().join("one");
        let two = root.path().join("two");
        std::fs::create_dir(&one).unwrap();
        std::fs::create_dir(&two).unwrap();
        std::fs::write(two.join("protected.txt"), b"other workspace").unwrap();
        let owner = LocalProfile::init(&root.path().join("owner"))
            .await
            .unwrap();
        let first = owner.register_workspace(one).await.unwrap();
        let second = owner.register_workspace(two).await.unwrap();
        let peer_directory = root.path().join("peer");
        let request = LocalProfile::device_request(&peer_directory, "Peer".into()).unwrap();
        let grant = owner.add_device(&request).await.unwrap();
        let peer = LocalProfile::join(&peer_directory, grant, owner.authority_id())
            .await
            .unwrap();
        let service = TunnelServeConfig {
            relays: vec![],
            stun: vec![],
        }
        .bind(&owner)
        .await
        .unwrap();
        let tunnel = service.tunnel.clone();
        let exercise = async {
            let addresses = loop {
                let device = owner
                    .catalog_value::<DeviceProfile>(device_key(owner.device_id()))
                    .await
                    .unwrap()
                    .unwrap();
                if !device.direct_addrs.is_empty() {
                    break device.direct_addrs;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            peer.sync_peer(
                owner.device_id(),
                PeerTunnelConfig {
                    relays: vec![],
                    direct_addrs: addresses
                        .iter()
                        .map(|address| address.parse().unwrap())
                        .collect(),
                },
            )
            .await
            .unwrap();
            let first = peer.workspace(&first.id).await.unwrap();
            let second = peer.workspace(&second.id).await.unwrap();
            let one = peer
                .remote_workspace(&first)
                .await
                .unwrap()
                .connect()
                .await
                .unwrap();
            let two = peer
                .remote_workspace(&second)
                .await
                .unwrap()
                .connect()
                .await
                .unwrap();
            let source = std::path::Path::new(&first.root_path).join("received.txt");
            let other = std::path::Path::new(&second.root_path).join("protected.txt");
            one.write_file(&source, b"first workspace").await.unwrap();
            assert_eq!(
                one.read_file(&source).await.unwrap(),
                b"first workspace".as_slice()
            );
            assert!(matches!(
                one.read_file(&other).await,
                Err(SandboxError::Denied(_))
            ));
            assert_eq!(
                two.read_file(&other).await.unwrap(),
                b"other workspace".as_slice()
            );
            assert_eq!(one.session().peer(), tunnel.peer_id());
            assert_eq!(two.session().peer(), tunnel.peer_id());
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(15), exercise) => result.unwrap(),
            result = service.serve(&owner) => panic!("tunnel service stopped: {result:?}"),
        }
        tunnel.close().await;
    }
}
