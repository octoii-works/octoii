use std::cell::OnceCell;
use std::fs;
use std::io::{self, BufReader, ErrorKind};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Weak};

use ed25519_dalek::VerifyingKey;
use octoii_core::catalog::{DeviceProfile, WorkspaceSpec, device_key};
use octoii_edge::{EdgeSyncClient, RemoteExecutor, RosterAuthorizer, keypair, peer_id};
use octoii_tunnel::{
    AuthDecision, Authorizer, PeerAddr, RelayEndpoint, Router, STUN_SERVER, Tunnel,
};
use serde::{Deserialize, Serialize};
use siphon_sandbox::SandboxError;
use siphon_store::{DeviceId, DeviceRoster, Permission};
use tokio::{sync::Mutex, task::JoinHandle};

use crate::{
    Error, LocalProfile, Result,
    reactive::{PeerPathBindings, ReactiveStore},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerTunnelConfig {
    pub relays: Vec<String>,
    pub direct_addrs: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceBinding {
    workspace: String,
    #[serde(with = "octoii_core::schema::device_id")]
    host: DeviceId,
    root: PathBuf,
    endpoint: PeerTunnelConfig,
}

#[derive(Default)]
pub(crate) struct TunnelState {
    authorizer: OnceCell<RosterAuthorizer>,
    bound: tokio::sync::OnceCell<BoundTunnel>,
    paths: Option<Arc<PeerPathBindings>>,
}

struct BoundTunnel {
    tunnel: Arc<Tunnel>,
    router: JoinHandle<()>,
}

impl Drop for BoundTunnel {
    fn drop(&mut self) {
        self.router.abort();
    }
}

pub struct RemoteWorkspace {
    workspace: String,
    target: PeerAddr,
    tunnel: Option<Arc<Tunnel>>,
    authorizer: RosterAuthorizer,
    paths: Weak<PeerPathBindings>,
    connection: Mutex<Option<RemoteExecutor>>,
}

impl LocalProfile {
    pub(crate) fn observe_peer_paths(&mut self, store: ReactiveStore) {
        self.tunnel.paths = Some(Arc::new(PeerPathBindings::new(store)));
    }

    pub fn tunnel_authorizer(&self) -> Result<RosterAuthorizer> {
        if let Some(authorizer) = self.tunnel.authorizer.get() {
            return Ok(authorizer.clone());
        }
        let authority =
            VerifyingKey::from_bytes(&self.authority_id().0).map_err(|_| Error::InvalidIdentity)?;
        let authorizer = RosterAuthorizer::new(authority, self.signed_catalog_roster()?)?;
        Ok(self.tunnel.authorizer.get_or_init(|| authorizer).clone())
    }

    /// Return the shared endpoint, binding it and starting the router on first use.
    /// Construct the router with this profile's tunnel authorizer.
    pub async fn bind_tunnel(
        &self,
        router: &Router,
        relays: &[String],
        stun: &[String],
    ) -> Result<Arc<Tunnel>> {
        self.bind_tunnel_with_relays(router, parse_relays(relays)?, stun)
            .await
    }

    async fn bind_tunnel_with_relays(
        &self,
        router: &Router,
        relays: Vec<RelayEndpoint>,
        stun: &[String],
    ) -> Result<Arc<Tunnel>> {
        let bound = self
            .tunnel
            .bound
            .get_or_try_init(async || {
                let authorizer = self.tunnel_authorizer()?;
                let roster = self.signed_catalog_roster()?;
                require_member(&roster, self.device_id())?;
                let builder = Tunnel::builder(keypair(&self.sync_signer()))
                    .relays(relays)
                    .stun(stun.to_vec())
                    .router(router);
                let tunnel = Arc::new(Box::pin(builder.bind()).await?);
                let latest = self.signed_catalog_roster()?;
                require_member(&latest, self.device_id())?;
                authorizer.refresh(&tunnel, latest)?;
                let serving = Arc::clone(&tunnel);
                let router = router.clone();
                let router = tokio::spawn(async move { serving.serve(router).await });
                Ok::<_, Error>(BoundTunnel { tunnel, router })
            })
            .await?;
        Ok(Arc::clone(&bound.tunnel))
    }

    async fn client_tunnel(&self, target: &PeerAddr) -> Result<Arc<Tunnel>> {
        self.refresh_tunnel_roster()?;
        if let Some(bound) = self.tunnel.bound.get() {
            return Ok(Arc::clone(&bound.tunnel));
        }
        let router = Router::builder()
            .authorizer(self.tunnel_authorizer()?)
            .build();
        self.bind_tunnel_with_relays(&router, target.relays.clone(), &[STUN_SERVER.into()])
            .await
    }

    pub fn refresh_tunnel_roster(&self) -> Result<()> {
        let Some(bound) = self.tunnel.bound.get() else {
            return Ok(());
        };
        let roster = self.signed_catalog_roster()?;
        let local = require_member(&roster, self.device_id());
        self.tunnel_authorizer()?.refresh(&bound.tunnel, roster)?;
        if local.is_err() {
            bound.router.abort();
            for (peer, _) in bound.tunnel.connected_peers() {
                bound.tunnel.disconnect(peer);
            }
        }
        local
    }

    pub async fn advertise_tunnel(&self, tunnel: &Tunnel) -> Result<()> {
        if tunnel.peer_id().as_bytes() != &self.device_id().0 {
            return Err(Error::InvalidIdentity);
        }
        let key = device_key(self.device_id());
        let mut device = self
            .catalog_value::<DeviceProfile>(key.clone())
            .await?
            .ok_or_else(|| Error::UnknownDevice(hex::encode(self.device_id().0)))?;
        let addresses = tunnel.addr();
        let relays: Vec<_> = addresses
            .relays
            .into_iter()
            .map(|relay| relay.url.to_string())
            .collect();
        let direct_addrs: Vec<_> = addresses
            .direct
            .into_iter()
            .map(|addr| addr.to_string())
            .collect();
        if device.relays != relays || device.direct_addrs != direct_addrs {
            device.relays = relays;
            device.direct_addrs = direct_addrs;
            device.last_seen_hlc = self.timestamp();
            self.set_catalog(key, &device).await?;
        }
        Ok(())
    }

    /// Persist a local address override for the workspace's current registered host.
    pub async fn set_remote_workspace(
        &self,
        workspace_id: &str,
        endpoint: PeerTunnelConfig,
    ) -> Result<()> {
        let workspace = self.workspace(workspace_id).await?;
        self.require_workspace_host(&workspace)?;
        parse_relays(&endpoint.relays)?;
        let root = remote_workspace_root(&workspace)?;
        let directory = self.directory().join("remote");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&directory)?;
        let binding = WorkspaceBinding {
            workspace: workspace.id,
            host: workspace.host_device_id,
            root,
            endpoint,
        };
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        serde_json::to_writer(&mut file, &binding)?;
        file.as_file().sync_all()?;
        file.persist(binding_path(&directory, &binding.workspace))
            .map_err(|error| error.error)?;
        fs::File::open(directory)?.sync_all()?;
        Ok(())
    }

    pub async fn remote_workspace(&self, workspace: &WorkspaceSpec) -> Result<RemoteWorkspace> {
        self.require_workspace_host(workspace)?;
        let file = binding_path(&self.directory().join("remote"), &workspace.id);
        let overrides = match fs::File::open(file) {
            Ok(file) => {
                let binding: WorkspaceBinding = serde_json::from_reader(BufReader::new(file))?;
                if binding.workspace != workspace.id
                    || binding.host != workspace.host_device_id
                    || binding.root != Path::new(&workspace.root_path)
                {
                    return Err(Error::WorkspaceBindingChanged(workspace.id.clone()));
                }
                binding.endpoint
            }
            Err(error) if error.kind() == ErrorKind::NotFound => PeerTunnelConfig::default(),
            Err(error) => return Err(error.into()),
        };
        let target = self.peer_addr(workspace.host_device_id, overrides).await?;
        let tunnel = if target.relays.is_empty() && target.direct.is_empty() {
            None
        } else {
            Some(self.client_tunnel(&target).await?)
        };
        Ok(RemoteWorkspace {
            workspace: workspace.id.clone(),
            target,
            tunnel,
            authorizer: self.tunnel_authorizer()?,
            paths: self
                .tunnel
                .paths
                .as_ref()
                .map(Arc::downgrade)
                .unwrap_or_default(),
            connection: Mutex::new(None),
        })
    }

    pub async fn sync_peer(&self, device: DeviceId, config: PeerTunnelConfig) -> Result<()> {
        let roster = self.signed_catalog_roster()?;
        require_member(&roster, self.device_id())?;
        require_member(&roster, device)?;
        let target = self.peer_addr(device, config).await?;
        if target.relays.is_empty() && target.direct.is_empty() {
            return Err(Error::MissingPeerAddress(hex::encode(device.0)));
        }
        let tunnel = self.client_tunnel(&target).await?;
        let client = EdgeSyncClient::tunnel(tunnel.clone(), target);
        if let Some(session) = client.tunnel_session().await? {
            let latest = self.signed_catalog_roster()?;
            let allowed = require_member(&latest, self.device_id())
                .and_then(|()| require_member(&latest, device));
            if allowed.is_err() {
                tunnel.disconnect(session.peer());
            }
            allowed?;
            if let Some(paths) = &self.tunnel.paths {
                paths.watch(session.peer(), session.watch_path());
            }
        }
        self.sync(&client).await
    }

    async fn peer_addr(&self, id: DeviceId, config: PeerTunnelConfig) -> Result<PeerAddr> {
        let profile = self.catalog_value::<DeviceProfile>(device_key(id)).await?;
        let relays = if config.relays.is_empty() {
            profile.as_ref().map_or(&[][..], |device| &device.relays)
        } else {
            &config.relays
        };
        let direct = match &profile {
            Some(device) if config.direct_addrs.is_empty() => device
                .direct_addrs
                .iter()
                .map(|addr| {
                    addr.parse()
                        .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))
                })
                .collect::<io::Result<_>>()?,
            _ => config.direct_addrs,
        };
        Ok(PeerAddr {
            peer: peer_id(id)?,
            relays: parse_relays(relays)?,
            direct,
        })
    }

    pub fn require_workspace_host(&self, workspace: &WorkspaceSpec) -> Result<()> {
        if workspace.host_device_id == self.device_id() {
            return Err(Error::LocalWorkspace(workspace.id.clone()));
        }
        let roster = self.signed_catalog_roster()?;
        require_member(&roster, self.device_id())?;
        require_member(&roster, workspace.host_device_id)
            .map_err(|_| Error::UnauthorizedWorkspaceHost(hex::encode(workspace.host_device_id.0)))
    }
}

impl RemoteWorkspace {
    pub fn configured(&self) -> bool {
        self.tunnel.is_some()
    }

    pub async fn connect(&self) -> siphon_sandbox::Result<RemoteExecutor> {
        let tunnel = self.tunnel.as_ref().ok_or(SandboxError::Unsupported(
            "workspace host has no tunnel addresses",
        ))?;
        let mut connection = self.connection.lock().await;
        self.authorize(tunnel)?;
        if let Some(client) = &*connection
            && client.is_connected()
        {
            return Ok(client.clone());
        }
        let client =
            RemoteExecutor::connect_tunnel(tunnel, self.target.clone(), &self.workspace).await?;
        self.authorize(tunnel)?;
        if let Some(paths) = self.paths.upgrade() {
            paths.watch(self.target.peer, client.session().watch_path());
        }
        *connection = Some(client.clone());
        Ok(client)
    }

    fn authorize(&self, tunnel: &Tunnel) -> siphon_sandbox::Result<()> {
        for peer in [tunnel.peer_id(), self.target.peer] {
            if let AuthDecision::Deny(reason) =
                self.authorizer.authorize(peer, octoii_edge::EXEC_ALPN)
            {
                tunnel.disconnect(self.target.peer);
                return Err(io::Error::new(ErrorKind::PermissionDenied, reason).into());
            }
        }
        Ok(())
    }
}

fn require_member(roster: &DeviceRoster, device: DeviceId) -> Result<()> {
    if roster
        .devices
        .get(&device)
        .is_some_and(|member| member.permissions.contains(&Permission::Read))
    {
        Ok(())
    } else {
        Err(Error::DeviceNotAuthorized)
    }
}

fn parse_relays(relays: &[String]) -> Result<Vec<RelayEndpoint>> {
    relays
        .iter()
        .map(|relay| {
            relay
                .parse()
                .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error).into())
        })
        .collect()
}

fn binding_path(directory: &Path, workspace: &str) -> PathBuf {
    directory.join(blake3::hash(workspace.as_bytes()).to_hex().as_str())
}

pub fn remote_workspace_root(workspace: &WorkspaceSpec) -> Result<PathBuf> {
    let path = PathBuf::from(&workspace.root_path);
    if !path.is_absolute()
        || path == Path::new("/")
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(Error::InvalidWorkspace);
    }
    Ok(path)
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use futures_util::future::BoxFuture;
    use octoii_core::catalog::workspace_key;
    use octoii_edge::{EXEC_ALPN, RemoteExecHandler, WorkspaceResolver};
    use siphon_sandbox::{Executor, LocalExecutor, PathPolicy, PlatformSandbox};

    use super::*;

    struct Workspace(PathBuf);

    impl WorkspaceResolver for Workspace {
        fn resolve<'a>(
            &'a self,
            id: &'a str,
        ) -> BoxFuture<'a, siphon_sandbox::Result<LocalExecutor>> {
            Box::pin(async move {
                if id != "work" {
                    return Err(SandboxError::Invalid("workspace is not registered"));
                }
                Ok(LocalExecutor::new(
                    PathPolicy::new([self.0.clone()])?,
                    PlatformSandbox::None,
                ))
            })
        }
    }

    #[tokio::test]
    async fn workspace_resolves_catalog_addresses_and_revocation_closes_the_cached_session() {
        let client_dir = tempfile::tempdir().unwrap();
        let host_dir = tempfile::tempdir().unwrap();
        let workspace_dir = tempfile::tempdir().unwrap();
        let root = workspace_dir.path().canonicalize().unwrap();
        fs::write(root.join("note.txt"), "remote").unwrap();
        let mut client = LocalProfile::init(client_dir.path()).await.unwrap();
        let request = LocalProfile::device_request(host_dir.path(), "host".into()).unwrap();
        let grant = client.add_device(&request).await.unwrap();
        let host = LocalProfile::join(host_dir.path(), grant, client.authority_id())
            .await
            .unwrap();
        let router = Router::builder()
            .authorizer(host.tunnel_authorizer().unwrap())
            .route(EXEC_ALPN, RemoteExecHandler::new(Workspace(root.clone())))
            .build();
        let tunnel = host.bind_tunnel(&router, &[], &[]).await.unwrap();
        let key = device_key(host.device_id());
        let mut device: DeviceProfile = client.catalog_value(key.clone()).await.unwrap().unwrap();
        device.direct_addrs = tunnel
            .addr()
            .direct
            .iter()
            .map(ToString::to_string)
            .collect();
        client.set_catalog(key, &device).await.unwrap();
        let workspace = WorkspaceSpec {
            id: "work".into(),
            name: "Work".into(),
            root_path: root.to_str().unwrap().into(),
            host_device_id: host.device_id(),
            sync_scope_id: None,
        };
        client
            .set_catalog(workspace_key(&workspace.id), &workspace)
            .await
            .unwrap();

        let remote = client.remote_workspace(&workspace).await.unwrap();
        let executor = remote.connect().await.unwrap();
        assert_eq!(
            executor.read_file(&root.join("note.txt")).await.unwrap(),
            Bytes::from_static(b"remote")
        );
        let override_addr = "127.0.0.1:9000".parse().unwrap();
        client
            .set_remote_workspace(
                &workspace.id,
                PeerTunnelConfig {
                    direct_addrs: vec![override_addr],
                    ..PeerTunnelConfig::default()
                },
            )
            .await
            .unwrap();
        let overridden = client.remote_workspace(&workspace).await.unwrap();
        assert_eq!(overridden.target.direct, vec![override_addr]);
        assert!(Arc::ptr_eq(
            remote.tunnel.as_ref().unwrap(),
            overridden.tunnel.as_ref().unwrap()
        ));

        client.revoke_device(host.device_id()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), executor.session().closed())
            .await
            .unwrap();
        assert!(
            matches!(remote.connect().await, Err(SandboxError::Io(error)) if error.kind() == ErrorKind::PermissionDenied)
        );
    }
}
