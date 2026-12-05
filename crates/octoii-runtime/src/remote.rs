use std::cell::OnceCell;
use std::fs;
use std::io::{self, BufReader, ErrorKind};
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Weak};

use crate::{
    peer_sync::{PeerSyncRoutes, RosterAuthorizer, SyncScopes, keypair, peer_id},
    remote_exec::{ExecTarget, RemoteExecutor},
};
use ed25519_dalek::{SigningKey, VerifyingKey};
use octoii_client::{PeerTunnelConfig, reactive::ReactiveStore};
use octoii_core::catalog::{DeviceProfile, HostCheckout, WorkspaceSpec, device_key};
use octoii_sandbox::SandboxError;
use octoii_tunnel::{
    AdmissionPolicy, AuthDecision, PeerAddr, RelayEndpoint, Router, STUN_SERVER, Tunnel,
};
use serde::{Deserialize, Serialize};
use siphon_net::{path::AdaptivePathScheduler, tuning::NetTuning};
use siphon_store::{DeviceId, DeviceRoster, Permission, ScopeId};
use tokio::{sync::Mutex, task::JoinHandle};

use crate::{Error, LocalProfile, Result, remote_paths::PeerPathBindings};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceBinding {
    workspace: String,
    #[serde(with = "octoii_core::schema::device_id")]
    host: DeviceId,
    /// Checkout location when this peer's endpoint override was recorded.
    root: PathBuf,
    endpoint: PeerTunnelConfig,
}

#[derive(Default)]
pub(crate) struct TunnelState {
    authorizer: OnceCell<RosterAuthorizer>,
    bound: tokio::sync::OnceCell<BoundTunnel>,
    paths: Option<Arc<PeerPathBindings>>,
    pub(crate) sync_routes: PeerSyncRoutes,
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
    identity: ExecTarget,
    signer: SigningKey,
    target: PeerAddr,
    tunnel: Option<Arc<Tunnel>>,
    authorizer: RosterAuthorizer,
    paths: Weak<PeerPathBindings>,
    connection: Mutex<Option<RemoteExecutor>>,
}

impl LocalProfile {
    pub fn observe_peer_paths(&mut self, store: ReactiveStore) {
        self.tunnel.paths = Some(Arc::new(PeerPathBindings::new(store)));
    }

    pub fn tunnel_authorizer(&self) -> Result<RosterAuthorizer> {
        if let Some(authorizer) = self.tunnel.authorizer.get() {
            return Ok(authorizer.clone());
        }
        let authority =
            VerifyingKey::from_bytes(&self.authority_id().0).map_err(|_| Error::InvalidIdentity)?;
        let authorizer =
            RosterAuthorizer::new(authority, self.peer_roster_history(self.catalog().id())?)?;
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
                    .path_scheduler(AdaptivePathScheduler)
                    .transport_tuning(NetTuning::default().build())
                    .router(router);
                let tunnel = Arc::new(Box::pin(builder.bind()).await?);
                let history = self.peer_roster_history(self.catalog().id())?;
                require_member(
                    history.last().ok_or(Error::MissingScopeRoster)?,
                    self.device_id(),
                )?;
                authorizer.refresh(&tunnel, history)?;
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
            .admission_policy(self.tunnel_authorizer()?)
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
        self.tunnel_authorizer()?.refresh(
            &bound.tunnel,
            self.peer_roster_history(self.catalog().id())?,
        )?;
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
        let (host, checkout) = self.require_workspace_host(&workspace)?;
        parse_relays(&endpoint.relays)?;
        let root = remote_workspace_root(checkout)?;
        let directory = self.directory().join("remote");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&directory)?;
        let binding = WorkspaceBinding {
            workspace: workspace.id,
            host,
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

    pub async fn remote_workspace(
        &self,
        scope: ScopeId,
        workspace: &WorkspaceSpec,
    ) -> Result<RemoteWorkspace> {
        let (host, checkout) = self.require_workspace_host(workspace)?;
        remote_workspace_root(checkout)?;
        let file = binding_path(&self.directory().join("remote"), &workspace.id);
        let overrides = match fs::File::open(file) {
            Ok(file) => {
                let binding: WorkspaceBinding = serde_json::from_reader(BufReader::new(file))?;
                if binding.workspace != workspace.id || binding.host != host {
                    return Err(Error::WorkspaceBindingChanged(workspace.id.clone()));
                }
                binding.endpoint
            }
            Err(error) if error.kind() == ErrorKind::NotFound => PeerTunnelConfig::default(),
            Err(error) => return Err(error.into()),
        };
        let target = self.peer_addr(host, overrides).await?;
        let tunnel = if target.relays.is_empty() && target.direct.is_empty() {
            None
        } else {
            Some(self.client_tunnel(&target).await?)
        };
        let thread = self.scope(scope)?;
        let snapshot = thread.reader().snapshot().await?;
        let metadata = thread
            .reader()
            .get(&snapshot, octoii_core::schema::META)
            .await?
            .ok_or(Error::InvalidService("thread metadata is missing"))?;
        let metadata: octoii_core::schema::ThreadMeta =
            octoii_core::schema::decode(metadata.as_ref())?;
        let identity = ExecTarget::new(
            scope,
            metadata.thread_id,
            workspace.id.clone(),
            metadata.mode,
        )?;
        Ok(RemoteWorkspace {
            identity,
            signer: self.sync_signer(),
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
        Box::pin(crate::peer_sync::sync_peer(
            self,
            &tunnel,
            target,
            SyncScopes::All,
            |session| {
                if let Some(paths) = &self.tunnel.paths {
                    paths.watch(session.peer(), session.watch_path());
                }
            },
        ))
        .await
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
            custom: Vec::new(),
        })
    }

    fn require_workspace_host<'a>(
        &self,
        workspace: &'a WorkspaceSpec,
    ) -> Result<(DeviceId, &'a HostCheckout)> {
        let (host, checkout) = workspace
            .select_checkout(self.device_id())
            .ok_or(Error::InvalidWorkspace)?;
        if host == self.device_id() {
            return Err(Error::LocalWorkspace(workspace.id.clone()));
        }
        let roster = self.signed_catalog_roster()?;
        require_member(&roster, self.device_id())?;
        require_member(&roster, host)
            .map_err(|_| Error::UnauthorizedWorkspaceHost(hex::encode(host.0)))?;
        Ok((host, checkout))
    }
}

impl RemoteWorkspace {
    pub fn configured(&self) -> bool {
        self.tunnel.is_some()
    }

    /// Publish the current verified scope directly to the registered execution
    /// host so it can verify the same lease before dispatch.
    pub(crate) async fn sync_scope(&self, profile: &LocalProfile) -> Result<()> {
        let tunnel = self.tunnel.as_ref().ok_or(SandboxError::Unsupported(
            "workspace host has no tunnel addresses",
        ))?;
        self.authorize(tunnel)?;
        Box::pin(crate::peer_sync::sync_peer(
            profile,
            tunnel,
            self.target.clone(),
            SyncScopes::One(self.identity.scope()),
            |session| {
                if let Some(paths) = self.paths.upgrade() {
                    paths.watch(session.peer(), session.watch_path());
                }
            },
        ))
        .await
    }

    pub async fn connect(&self) -> octoii_sandbox::Result<RemoteExecutor> {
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
        let client = RemoteExecutor::connect_tunnel(
            tunnel,
            self.target.clone(),
            self.identity.clone(),
            self.signer.clone(),
        )
        .await?;
        self.authorize(tunnel)?;
        if let Some(paths) = self.paths.upgrade() {
            paths.watch(self.target.peer, client.session().watch_path());
        }
        *connection = Some(client.clone());
        Ok(client)
    }

    fn authorize(&self, tunnel: &Tunnel) -> octoii_sandbox::Result<()> {
        for peer in [tunnel.peer_id(), self.target.peer] {
            if let AuthDecision::Deny(reason) = self.authorizer.authorize(peer, crate::EXEC_ALPN) {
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

pub fn remote_workspace_root(checkout: &HostCheckout) -> Result<PathBuf> {
    let path = PathBuf::from(&checkout.root_path);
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
