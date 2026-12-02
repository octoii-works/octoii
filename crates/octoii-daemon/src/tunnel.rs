//! Serve registered local workspaces and the opaque sync protocol on one tunnel.

use std::{io, sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use octoii_runtime::{EXEC_ALPN, peer_sync::PeerSyncInbox, remote_exec::ExecTarget};
use octoii_tunnel::{Router, STUN_SERVER, Tunnel};
use siphon_durable::Clock;
use siphon_sandbox::SandboxError;
use siphon_store::{DeviceId, Permission};
use tokio::sync::{mpsc, oneshot};

use crate::{
    Error, LocalProfile, Result,
    remote_exec::{AvailableWorkspace, Checkout, LeaseGrant, RemoteExecHandler, WorkspaceResolver},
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
        let (send, workspaces) = mpsc::channel(32);
        let (router, inbox) = PeerSyncInbox::route(
            Router::builder()
                .admission_policy(profile.tunnel_authorizer()?)
                .route(EXEC_ALPN, RemoteExecHandler::new(LocalWorkspaces(send))),
        );
        let router = router.build();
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
    peer: DeviceId,
    target: ExecTarget,
    reply: oneshot::Sender<siphon_sandbox::Result<AvailableWorkspace>>,
}

struct LocalWorkspaces(mpsc::Sender<ResolveWorkspace>);

impl WorkspaceResolver for LocalWorkspaces {
    fn resolve<'a>(
        &'a self,
        peer: DeviceId,
        target: &'a ExecTarget,
    ) -> BoxFuture<'a, siphon_sandbox::Result<AvailableWorkspace>> {
        Box::pin(async move {
            let (reply, resolved) = oneshot::channel();
            self.0
                .send(ResolveWorkspace {
                    peer,
                    target: target.clone(),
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
    while let Some(ResolveWorkspace {
        peer,
        target,
        reply,
    }) = requests.recv().await
    {
        if !reply.is_closed() {
            let _ = reply.send(workspace_executor(profile, peer, &target).await);
        }
    }
}

async fn workspace_executor(
    profile: &LocalProfile,
    peer: DeviceId,
    target: &ExecTarget,
) -> siphon_sandbox::Result<AvailableWorkspace> {
    use octoii_core::schema::{META, ThreadMeta, decode};

    let denied = || {
        SandboxError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "peer cannot execute in this workspace scope",
        ))
    };
    let roster = profile
        .peer_roster_history(target.scope())
        .map_err(|_| denied())?
        .pop()
        .ok_or_else(denied)?;
    for device in [peer, profile.device_id()] {
        if !roster.devices.get(&device).is_some_and(|member| {
            member.permissions.contains(&Permission::Read)
                && member.permissions.contains(&Permission::Write)
        }) {
            return Err(denied());
        }
    }
    let scope = profile.scope(target.scope()).map_err(|_| denied())?;
    let snapshot = scope.reader().snapshot().await.map_err(|_| denied())?;
    let raw = scope
        .reader()
        .get(&snapshot, META)
        .await
        .map_err(|_| denied())?
        .ok_or_else(denied)?;
    let meta: ThreadMeta = decode(raw.as_ref()).map_err(|_| denied())?;
    if meta.thread_id != target.thread() || meta.workspace_id.as_deref() != Some(target.workspace())
    {
        return Err(denied());
    }
    let checkout = profile
        .execution_checkout(target.workspace())
        .await
        .map_err(|error| match error {
            Error::UnknownWorkspace(_) | Error::RemoteWorkspace(_) => {
                SandboxError::Invalid("workspace is not registered on this device")
            }
            error => SandboxError::Io(io::Error::other(error)),
        })?;
    let executor = sandbox::executor(Some(&checkout.root)).map_err(|error| match error {
        Error::Sandbox(error) => error,
        error => SandboxError::Io(io::Error::other(error)),
    })?;
    let lease = snapshot
        .head()
        .and_then(|head| head.lease)
        .filter(|lease| lease.owner == peer && profile.timestamp() < lease.expires_at)
        .filter(|_| {
            roster.devices[&peer]
                .permissions
                .contains(&Permission::AcquireLease)
        })
        .map(|lease| LeaseGrant {
            host: profile.device_id(),
            epoch: lease.epoch,
            now_ms: profile.clock().now_ms(),
            approvers: roster
                .devices
                .into_iter()
                .filter_map(|(device, member)| {
                    member
                        .permissions
                        .contains(&Permission::Write)
                        .then_some(device)
                })
                .collect(),
            journal: profile.directory().join("exec-receipts"),
        });
    Ok(AvailableWorkspace {
        checkout: Checkout::Registered(checkout),
        executor,
        mode: meta.mode,
        audience: meta.audience,
        lease,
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
    use siphon_store::{DeviceId, RefHash, RefStore, ScopeId, WatchFilter};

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

    async fn wait_for_head(profile: &LocalProfile, scope: ScopeId, hash: RefHash) {
        let scope = profile.scope(scope).unwrap();
        let reader = scope.reader();
        let mut refs = reader.refs().watch_refs(WatchFilter::Scope(scope.id()));
        while reader.snapshot().await.unwrap().ref_hash() != Some(hash) {
            refs.recv().await.expect("live sync ref watch closed");
        }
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

        let (router, inbox) = PeerSyncInbox::route(
            Router::builder().admission_policy(owner.tunnel_authorizer().unwrap()),
        );
        let router = router.build();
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

        use octoii_core::{
            schema::{artifact_key, encode},
            view::{ArtifactEntry, ArtifactManifest},
        };
        use rand::{RngCore as _, SeedableRng as _, rngs::StdRng};
        let mut content = vec![0; 2 * 1024 * 1024];
        StdRng::seed_from_u64(22).fill_bytes(&mut content);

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
            let scope = owner.scope(thread.scope_id).unwrap();
            let mut transaction = scope.begin().await.unwrap();
            let blob_store =
                siphon_db::BlobStore::new(scope.reader().chunks(), transaction.snapshot().crypto());
            let (blob, pin) = blob_store
                .write(content.as_slice(), siphon_store::Durability::FullSync)
                .await
                .unwrap()
                .into_parts();
            transaction.retain(pin);
            transaction
                .put(
                    artifact_key("bulk"),
                    encode(&ArtifactManifest {
                        id: "bulk".into(),
                        title: "Bulk".into(),
                        revision: 1,
                        files: [(
                            "data".into(),
                            ArtifactEntry {
                                media_type: "application/octet-stream".into(),
                                size: content.len() as u64,
                                blob,
                            },
                        )]
                        .into(),
                    })
                    .unwrap(),
                )
                .unwrap();
            let at = owner.commit_time(transaction.snapshot()).unwrap();
            let publication = scope
                .commit(transaction, at, siphon_store::Durability::FullSync)
                .await
                .unwrap();
            wait_for_head(&peer, thread.scope_id, publication.hash).await;
            let received = peer
                .read_artifact_file(&thread.id, "bulk", "data", (0, content.len()), None)
                .await
                .unwrap();
            assert_eq!(received.as_ref(), content.as_slice());
            let advertised = peer
                .catalog_value::<DeviceProfile>(device_key(owner.device_id()))
                .await
                .unwrap()
                .unwrap();
            assert!(!advertised.direct_addrs.is_empty());
            assert_scope_converged(&owner, &peer, owner.catalog().id()).await;
            assert_scope_converged(&owner, &peer, thread.scope_id).await;
            peer.enqueue(
                &thread.id,
                &message(peer.device_id(), "live reverse update"),
            )
            .await
            .unwrap();
            let reverse = peer
                .scope(thread.scope_id)
                .unwrap()
                .reader()
                .snapshot()
                .await
                .unwrap();
            wait_for_head(&owner, thread.scope_id, reverse.ref_hash().unwrap()).await;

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
            let secrets = owner.secrets().unwrap();
            let thread_scope = owner.scope(thread.scope_id).unwrap();
            let mut secret_updates = secrets
                .reader()
                .refs()
                .watch_refs(WatchFilter::Scope(secrets.id()));
            let mut thread_updates = thread_scope
                .reader()
                .refs()
                .watch_refs(WatchFilter::Scope(thread_scope.id()));
            while owner.secret_names().await.unwrap().len() != 2 {
                secret_updates.recv().await.unwrap();
            }
            loop {
                let reader = thread_scope.reader();
                let snapshot = reader.snapshot().await.unwrap();
                if reader
                    .range(&snapshot, KeyRange::prefix(INBOX))
                    .await
                    .unwrap()
                    .len()
                    == 4
                {
                    wait_for_head(&peer, thread.scope_id, snapshot.ref_hash().unwrap()).await;
                    break;
                }
                thread_updates.recv().await.unwrap();
            }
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
                4
            );
            assert_scope_converged(&owner, &peer, owner.catalog().id()).await;
            assert_scope_converged(&owner, &peer, thread.scope_id).await;
        };
        let local = tokio::task::LocalSet::new();
        tokio::select! {
            outcome = tokio::time::timeout(Duration::from_secs(20), local.run_until(exercise)) => outcome.unwrap(),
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
        let (router, inbox) = PeerSyncInbox::route(
            Router::builder().admission_policy(peer.tunnel_authorizer().unwrap()),
        );
        let router = router.build();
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
        std::fs::write(one.join("retained.txt"), b"first workspace").unwrap();
        std::fs::write(two.join("protected.txt"), b"other workspace").unwrap();
        let owner = LocalProfile::init(&root.path().join("owner"))
            .await
            .unwrap();
        let first_thread = owner
            .create_thread(NewThread {
                title: "First registered checkout".into(),
                model: "fixture/unused".into(),
                mode: Mode::FullAccess,
                workspace: Some(one),
            })
            .await
            .unwrap();
        let second_thread = owner
            .create_thread(NewThread {
                title: "Second registered checkout".into(),
                model: "fixture/unused".into(),
                mode: Mode::FullAccess,
                workspace: Some(two),
            })
            .await
            .unwrap();
        let first_id = first_thread.workspace_id.as_deref().unwrap();
        let second_id = second_thread.workspace_id.as_deref().unwrap();
        let peer_directory = root.path().join("peer");
        let request = LocalProfile::device_request(&peer_directory, "Peer".into()).unwrap();
        let grant = owner.add_device(&request).await.unwrap();
        let peer = LocalProfile::join(&peer_directory, grant, owner.authority_id())
            .await
            .unwrap();
        let forged = ExecTarget::new(
            first_thread.scope_id,
            second_thread.id,
            first_id.to_owned(),
            Mode::FullAccess,
        )
        .unwrap();
        assert!(matches!(
            workspace_executor(&owner, peer.device_id(), &forged).await,
            Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));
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
            let first = peer.workspace(first_id).await.unwrap();
            let second = peer.workspace(second_id).await.unwrap();
            let one = peer
                .remote_workspace(first_thread.scope_id, &first)
                .await
                .unwrap()
                .connect()
                .await
                .unwrap();
            let two = peer
                .remote_workspace(second_thread.scope_id, &second)
                .await
                .unwrap()
                .connect()
                .await
                .unwrap();
            let source =
                std::path::Path::new(&first.checkout(owner.device_id()).unwrap().root_path)
                    .join("retained.txt");
            let other =
                std::path::Path::new(&second.checkout(owner.device_id()).unwrap().root_path)
                    .join("protected.txt");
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
            assert!(matches!(
                one.write_file(&source, b"denied write").await,
                Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
            ));
            assert_eq!(std::fs::read(&source).unwrap(), b"first workspace");
            assert_eq!(one.session().peer(), tunnel.peer_id());
            assert_eq!(two.session().peer(), tunnel.peer_id());
        };
        let local = tokio::task::LocalSet::new();
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(15), local.run_until(exercise)) => result.unwrap(),
            result = service.serve(&owner) => panic!("tunnel service stopped: {result:?}"),
        }
        tunnel.close().await;
    }
}
