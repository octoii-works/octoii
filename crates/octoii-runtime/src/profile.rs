use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{cell::RefCell, collections::BTreeMap, fs, rc::Rc};

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use octoii_core::agent::{AgentPhase, AgentState, InboxItem, read_timeline, submit_inbox};
use octoii_core::catalog::{
    DEVICES, DeviceCapability, DeviceProfile, McpConfig, McpTransport, PREFS, Preferences,
    ProviderConfig, SECRETS, SecretRecord, THREADS, ThreadStatus, ThreadSummary, WORKSPACES,
    WorkspaceSpec, catalog_scope_id, device_key, mcp_key, provider_key, secret_key, thread_key,
    valid_mcp_server_name, workspace_key,
};
use octoii_core::llm::ReasoningEffort;
use octoii_core::schema::{Audience, META, ThreadMeta, decode, encode};
use octoii_core::view::DurableView;
use octoii_core::{
    agent::ThreadEvent,
    index::{SearchIndex, SearchScope},
    schema::STATE,
};
use rand::{RngCore, rngs::OsRng};
use serde::{Serialize, de::DeserializeOwned};
use siphon_db::{GcsParams, KeyRange, NodeCache, Scope, ScopeConfig, ScopeSnapshot};
use siphon_durable::Clock;
use siphon_store::{
    DeviceId, DeviceRoster, Durability, EncryptedChunkAccess, HlcTimestamp, PersonalMembership,
    RefStore, ScopeId,
};
use siphon_tokio::{TokioClock, TokioPackStore, TokioWorkPool};
use tokio::sync::Mutex;

use crate::{Error, Result, remote::TunnelState};

use crate::membership::{Membership, create_identity};
use octoii_client::{
    NewThread,
    profile::{
        CODEC, DeviceGrant, DeviceRequest, Identity, PADDING, SUITE, ScopeAuthority, ScopeVerifier,
    },
};

pub type LocalScope =
    Scope<TokioPackStore, TokioPackStore, ScopeVerifier, PersonalMembership, TokioWorkPool>;

pub struct LocalProfile {
    directory: PathBuf,
    store: TokioPackStore,
    cache: Arc<NodeCache>,
    identity: Identity,
    membership: Membership,
    catalog: RefCell<Rc<LocalScope>>,
    roster_changes: Mutex<()>,
    clock: TokioClock,
    pub(crate) tunnel: TunnelState,
}

impl LocalProfile {
    pub async fn init(path: &Path) -> Result<Self> {
        let store = create_store(path).await?;
        let identity = create_identity(path)?;
        Membership::create_owner(path, &identity)?;
        let profile = Self::from_store(path, store, identity)?;
        if profile.roster(profile.catalog().id())?.devices[&profile.device_id()]
            .permissions
            .contains(&siphon_store::Permission::Admin)
        {
            profile.register_local_device().await?;
        }
        Ok(profile)
    }

    pub async fn open(path: &Path) -> Result<Self> {
        let identity = Identity::load(path)?;
        let store = TokioPackStore::open(path.join("pack")).await?;
        Self::from_store(path, store, identity)
    }

    fn from_store(path: &Path, store: TokioPackStore, identity: Identity) -> Result<Self> {
        let directory = path.canonicalize()?;
        let membership = Membership::load(&directory)?;
        let catalog_id = catalog_scope_id(membership.data.authority_id());
        let scope = membership.authority_for(catalog_id, catalog_id, &identity)?;
        let cache = Arc::new(NodeCache::new(16 * 1024 * 1024));
        let catalog = open_scope(&store, &identity, scope, Arc::clone(&cache))?;
        Ok(Self {
            directory,
            store,
            cache,
            identity,
            membership,
            catalog: RefCell::new(Rc::new(catalog)),
            roster_changes: Mutex::new(()),
            clock: TokioClock::new(),
            tunnel: TunnelState::default(),
        })
    }

    pub fn device_request(path: &Path, name: String) -> Result<DeviceRequest> {
        create_private_directory(path)?;
        Ok(create_identity(path)?.request(name)?)
    }

    pub async fn join(path: &Path, grant: DeviceGrant, authority: DeviceId) -> Result<Self> {
        let identity = Identity::load(path)?;
        let store = create_store(path).await?;
        Membership::join(
            path,
            &identity,
            grant,
            authority,
            catalog_scope_id(authority),
        )?;
        Self::from_store(path, store, identity)
    }

    pub async fn add_device(&self, request: &DeviceRequest) -> Result<DeviceGrant> {
        let _change = self.roster_changes.lock().await;
        self.membership.add(request, self.catalog().id())?;
        self.refresh_tunnel_roster()?;
        self.refresh_catalog()?;
        let device = DeviceProfile {
            id: request.device,
            name: request.name.clone(),
            os: request.os.clone(),
            capabilities: Default::default(),
            last_seen_hlc: self.timestamp(),
            relays: Vec::new(),
            direct_addrs: Vec::new(),
        };
        self.set_catalog(device_key(device.id), &device).await?;
        self.publish_roster_heads().await?;
        self.export_device(request.device)
    }

    pub async fn revoke_device(&self, device: DeviceId) -> Result<()> {
        let _change = self.roster_changes.lock().await;
        self.membership
            .revoke(device, self.catalog().id(), self.device_id())?;
        self.refresh_tunnel_roster()?;
        self.refresh_catalog()?;
        self.publish_roster_heads().await
    }

    pub fn export_device(&self, device: DeviceId) -> Result<DeviceGrant> {
        self.membership.export(device, self.catalog().id())
    }

    pub fn current_rosters(&self) -> Result<Vec<DeviceRoster>> {
        Ok(self.membership.data.current_rosters()?)
    }

    pub(crate) fn signed_catalog_roster(&self) -> Result<DeviceRoster> {
        self.membership.signed_roster_on_disk(self.catalog().id())
    }

    fn refresh_catalog(&self) -> Result<()> {
        let id = self.catalog().id();
        self.catalog.replace(Rc::new(self.scope(id)?));
        Ok(())
    }

    async fn publish_roster_heads(&self) -> Result<()> {
        for roster in self.current_rosters()? {
            let scope = self.scope(roster.scope_id)?;
            let tx = scope.begin().await?;
            let Some(head) = tx.snapshot().head() else {
                continue;
            };
            if head.auth_ref == Some(roster.id()?) || head.lease.is_some() {
                continue;
            }
            let at = self.commit_time(tx.snapshot())?;
            scope.commit(tx, at, Durability::FullSync).await?;
        }
        Ok(())
    }

    pub fn device_id(&self) -> DeviceId {
        self.identity.id()
    }

    pub fn authority_id(&self) -> DeviceId {
        self.membership.data.authority_id()
    }

    pub fn roster(&self, id: ScopeId) -> Result<DeviceRoster> {
        Ok(self.scope_authority(id)?.roster)
    }

    pub(crate) fn roster_stamp(&self, id: ScopeId) -> Result<siphon_store::ChunkId> {
        self.membership.roster_stamp(id)
    }

    pub fn scope_authority(&self, id: ScopeId) -> Result<ScopeAuthority> {
        self.membership
            .authority_for(id, self.catalog().id(), &self.identity)
    }

    pub fn catalog(&self) -> Rc<LocalScope> {
        Rc::clone(&self.catalog.borrow())
    }

    pub fn scope(&self, id: ScopeId) -> Result<LocalScope> {
        open_scope(
            &self.store,
            &self.identity,
            self.scope_authority(id)?,
            Arc::clone(&self.cache),
        )
    }

    pub fn cache(&self) -> &Arc<NodeCache> {
        &self.cache
    }

    pub fn clock(&self) -> TokioClock {
        self.clock
    }

    pub fn timestamp(&self) -> HlcTimestamp {
        HlcTimestamp {
            physical_ms: self.clock.now_ms(),
            logical: 0,
            node_id: u32::from_be_bytes(
                *self.device_id().0.first_chunk().expect("device ID width"),
            ),
        }
    }

    pub fn commit_time(&self, snapshot: &ScopeSnapshot) -> Result<HlcTimestamp> {
        let mut local = self.timestamp();
        if let Some(previous) = snapshot.head() {
            local.observe(previous.hlc, self.clock.now_ms())?;
        }
        Ok(local)
    }

    async fn register_local_device(&self) -> Result<()> {
        let id = self.device_id();
        let catalog = self.catalog();
        let snapshot = catalog.reader().snapshot().await?;
        if catalog
            .reader()
            .get(&snapshot, &device_key(id))
            .await?
            .is_some()
        {
            return Ok(());
        }
        let device = DeviceProfile {
            id,
            name: std::env::var("HOSTNAME").unwrap_or_else(|_| std::env::consts::OS.into()),
            os: std::env::consts::OS.into(),
            capabilities: [DeviceCapability::AlwaysOn, DeviceCapability::Sandbox].into(),
            last_seen_hlc: self.timestamp(),
            relays: Vec::new(),
            direct_addrs: Vec::new(),
        };
        self.set_catalog(device_key(id), &device).await
    }

    pub async fn create_thread(&self, new: NewThread) -> Result<ThreadSummary> {
        let workspace_id = match new.workspace {
            Some(path) => Some(self.register_workspace(path).await?.id),
            None => None,
        };
        self.create_root_thread(new.title, new.model, workspace_id, new.mode)
            .await
    }

    pub async fn create_thread_in_workspace(
        &self,
        title: String,
        model: String,
        workspace_id: &str,
        mode: octoii_core::permissions::Mode,
    ) -> Result<ThreadSummary> {
        let workspace = self.workspace(workspace_id).await?;
        self.create_root_thread(title, model, Some(workspace.id), mode)
            .await
    }

    async fn create_root_thread(
        &self,
        title: String,
        model: String,
        workspace_id: Option<String>,
        mode: octoii_core::permissions::Mode,
    ) -> Result<ThreadSummary> {
        let metadata = ThreadMeta {
            thread_id: String::new(),
            title,
            model,
            mode,
            workspace_id,
            parent_thread_id: None,
            audience: Audience::Root,
            system_prompt_hash: [0; 32],
            created_hlc: self.timestamp(),
        };
        self.publish_thread(metadata).await
    }

    pub async fn publish_thread(&self, mut metadata: ThreadMeta) -> Result<ThreadSummary> {
        let scope_id = random_scope();
        let id = hex::encode(scope_id.0);
        let scope = self.scope(scope_id)?;
        let mut tx = scope.begin().await?;
        let at = self.commit_time(tx.snapshot())?;
        metadata.thread_id.clone_from(&id);
        metadata.created_hlc = at;
        tx.put(META, encode(&metadata)?);
        scope.commit(tx, at, Durability::FullSync).await?;
        let summary = ThreadSummary {
            id,
            scope_id,
            title: metadata.title,
            pinned: false,
            archived: false,
            status: ThreadStatus::Idle,
            workspace_id: metadata.workspace_id,
            parent_thread_id: metadata.parent_thread_id,
            active_watch_count: 0,
            completed_turn: None,
            active_view_id: None,
            updated_hlc: at,
        };
        self.set_catalog(thread_key(&summary.id), &summary).await?;
        Ok(summary)
    }

    pub async fn set_archived(&self, thread: &str, archived: bool) -> Result<()> {
        self.update_thread_summary(thread, |summary| summary.archived = archived)
            .await
    }

    pub async fn register_workspace(&self, path: PathBuf) -> Result<WorkspaceSpec> {
        let path = path.canonicalize()?;
        if !path.is_dir() || path.starts_with(&self.directory) || self.directory.starts_with(&path)
        {
            return Err(Error::InvalidWorkspace);
        }
        let root_path = path.to_str().ok_or(Error::InvalidWorkspace)?;
        let known: Vec<WorkspaceSpec> = self.catalog_values(WORKSPACES).await?;
        if let Some(existing) = known.into_iter().find(|workspace| {
            workspace.host_device_id == self.device_id() && workspace.root_path == root_path
        }) {
            return Ok(existing);
        }
        let workspace = WorkspaceSpec {
            id: hex::encode(random_scope().0),
            name: path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("/")
                .into(),
            root_path: root_path.into(),
            host_device_id: self.device_id(),
            sync_scope_id: None,
        };
        self.set_catalog(workspace_key(&workspace.id), &workspace)
            .await?;
        Ok(workspace)
    }

    pub async fn thread(&self, id: &str) -> Result<ThreadSummary> {
        self.catalog_value(thread_key(id))
            .await?
            .ok_or_else(|| Error::UnknownThread(id.to_owned()))
    }

    pub async fn threads(&self) -> Result<Vec<ThreadSummary>> {
        self.catalog_values(THREADS).await
    }

    pub async fn workspace(&self, id: &str) -> Result<WorkspaceSpec> {
        self.catalog_value(workspace_key(id))
            .await?
            .ok_or_else(|| Error::UnknownWorkspace(id.to_owned()))
    }

    pub async fn workspaces(&self) -> Result<Vec<WorkspaceSpec>> {
        self.catalog_values(WORKSPACES).await
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub async fn workspace_root(&self, id: &str) -> Result<PathBuf> {
        let workspace = self.workspace(id).await?;
        if workspace.host_device_id != self.device_id() {
            return Err(Error::RemoteWorkspace(hex::encode(
                workspace.host_device_id.0,
            )));
        }
        let registered = PathBuf::from(workspace.root_path);
        let path = registered.canonicalize()?;
        if path != registered
            || !path.is_dir()
            || path.starts_with(&self.directory)
            || self.directory.starts_with(&path)
        {
            return Err(Error::InvalidWorkspace);
        }
        Ok(path)
    }

    pub async fn history(&self, thread: &str) -> Result<Vec<(u64, ThreadEvent)>> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        Ok(read_timeline(scope.reader(), &scope.reader().snapshot().await?).await?)
    }

    pub async fn views(&self, thread: &str) -> Result<Vec<DurableView>> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        let snapshot = scope.reader().snapshot().await?;
        scope
            .reader()
            .range(&snapshot, KeyRange::prefix(b"v/"))
            .await?
            .into_values()
            .map(|stored| Ok(decode(&stored)?))
            .collect()
    }

    pub async fn search(&self, query: &str) -> Result<Vec<ThreadSummary>> {
        let catalog = self.catalog();
        let index = SearchIndex::load(
            catalog.reader(),
            SearchScope::Catalog,
            GcsParams::basic(catalog.id().0),
        )
        .await?;
        index
            .search(query)
            .into_iter()
            .filter_map(|key| index.get(key))
            .map(|value| Ok(decode(value)?))
            .collect()
    }

    pub async fn delete_thread(&self, thread: &str) -> Result<()> {
        let catalog = self.catalog();
        let key = thread_key(thread);
        loop {
            let mut tx = catalog.begin().await?;
            if catalog.get_in(&tx, &key).await?.is_none() {
                return Err(Error::UnknownThread(thread.into()));
            }
            tx.delete(key.clone());
            tx.delete(crate::workspace::baseline_key(thread));
            let at = self.commit_time(tx.snapshot())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn grants(&self, project: &str) -> Result<octoii_core::permissions::Grants> {
        Ok(self
            .catalog_value(octoii_core::catalog::grant_key(project))
            .await?
            .unwrap_or_default())
    }
    pub async fn add_grants(
        &self,
        project: &str,
        more: octoii_core::permissions::Grants,
    ) -> Result<()> {
        let key = octoii_core::catalog::grant_key(project);
        loop {
            let catalog = self.catalog();
            let mut tx = catalog.begin().await?;
            let mut grants: octoii_core::permissions::Grants = catalog
                .get_in(&tx, &key)
                .await?
                .map(|v| decode(v.as_ref()))
                .transpose()?
                .unwrap_or_default();
            grants.add(more.clone());
            tx.put(key.clone(), encode(&grants)?);
            let at = self.commit_time(tx.snapshot())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub async fn set_provider(&self, name: &str, config: &ProviderConfig) -> Result<()> {
        self.set_catalog(provider_key(name), config).await
    }

    pub async fn set_mcp(&self, name: &str, config: &McpConfig) -> Result<()> {
        let key = checked_mcp_key(name)?;
        match &config.transport {
            McpTransport::Stdio { program, .. } if !Path::new(program).is_absolute() => {
                return Err(Error::InvalidService(
                    "MCP stdio program must be an absolute path",
                ));
            }
            McpTransport::Http { endpoint, .. } => {
                crate::services::mcp_http_endpoint(endpoint)?;
            }
            McpTransport::Stdio { .. } => {}
        }
        self.set_catalog(key, config).await
    }

    pub async fn remove_mcp(&self, name: &str) -> Result<()> {
        self.remove_catalog(checked_mcp_key(name)?).await
    }

    pub async fn mcp_servers(&self) -> Result<BTreeMap<String, McpConfig>> {
        Ok(octoii_client::records::read_mcp_servers(self.catalog().reader()).await?)
    }

    pub async fn preferences(&self) -> Result<Preferences> {
        Ok(self.catalog_value(PREFS.into()).await?.unwrap_or_default())
    }

    pub async fn set_model_defaults(
        &self,
        model: String,
        reasoning: Option<ReasoningEffort>,
    ) -> Result<()> {
        if octoii_ai::catalogue::split_reference(&model).is_none() {
            return Err(Error::UnknownModel(model));
        }
        let catalog = self.catalog();
        loop {
            let mut tx = catalog.begin().await?;
            let mut preferences: Preferences = catalog
                .get_in(&tx, PREFS)
                .await?
                .map(|value| decode(value.as_ref()))
                .transpose()?
                .unwrap_or_default();
            preferences.default_model = Some(model.clone());
            preferences.default_reasoning = reasoning;
            tx.put(PREFS, encode(&preferences)?);
            let at = self.commit_time(tx.snapshot())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn set_secret(&self, name: &str, value: String) -> Result<()> {
        self.set_catalog(
            secret_key(name),
            &SecretRecord {
                value,
                updated_hlc: self.timestamp(),
            },
        )
        .await
    }

    pub async fn secret_names(&self) -> Result<Vec<String>> {
        let catalog = self.catalog();
        let snapshot = catalog.reader().snapshot().await?;
        catalog
            .reader()
            .range(&snapshot, KeyRange::prefix(SECRETS))
            .await?
            .into_keys()
            .map(|key| {
                String::from_utf8(key[SECRETS.len()..].to_vec())
                    .map_err(|error| std::io::Error::new(ErrorKind::InvalidData, error).into())
            })
            .collect()
    }

    pub async fn secret(&self, name: &str) -> Result<Option<SecretRecord>> {
        self.catalog_value(secret_key(name)).await
    }

    pub async fn devices(&self) -> Result<Vec<DeviceProfile>> {
        let current = self.membership.data.current(self.catalog().id())?;
        let mut devices = self.catalog_values::<DeviceProfile>(DEVICES).await?;
        devices.retain(|device| current.devices.contains_key(&device.id));
        Ok(devices)
    }

    pub async fn enqueue(&self, thread: &str, item: &InboxItem) -> Result<Bytes> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        Ok(submit_inbox(&scope, self.timestamp(), item).await?)
    }

    pub fn sync_signer(&self) -> SigningKey {
        self.identity.signer.clone()
    }

    pub async fn refresh_summary<R: RefStore>(
        &self,
        thread: &str,
        scope: &Scope<TokioPackStore, R, ScopeVerifier, PersonalMembership, TokioWorkPool>,
    ) -> Result<()> {
        let snapshot = scope.reader().snapshot().await?;
        let Some(state) = scope.reader().get(&snapshot, STATE).await? else {
            return Ok(());
        };
        let state: AgentState = decode(state.as_ref())?;
        let current = match state.phase {
            AgentPhase::Idle => ThreadStatus::Idle,
            AgentPhase::RunningLlm | AgentPhase::RunningTools => ThreadStatus::Running,
            AgentPhase::WaitingApproval => ThreadStatus::WaitingApproval,
            AgentPhase::Dormant => ThreadStatus::Dormant,
        };
        self.update_thread_summary(thread, |summary| {
            summary.status = current;
            summary.completed_turn = state.completed_turn;
            summary.active_watch_count = state
                .active_watches
                .values()
                .filter(|watch| watch.is_armed())
                .count();
        })
        .await
    }

    async fn update_thread_summary(
        &self,
        thread: &str,
        update: impl Fn(&mut ThreadSummary),
    ) -> Result<()> {
        let key = thread_key(thread);
        let catalog = self.catalog();
        loop {
            let mut tx = catalog.begin().await?;
            let bytes = catalog
                .get_in(&tx, &key)
                .await?
                .ok_or_else(|| Error::UnknownThread(thread.into()))?;
            let current: ThreadSummary = decode(bytes.as_ref())?;
            let mut next = current.clone();
            update(&mut next);
            if next == current {
                return Ok(());
            }
            let at = self.commit_time(tx.snapshot())?;
            next.updated_hlc = at;
            tx.put(key.clone(), encode(&next)?);
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn catalog_value<T: DeserializeOwned>(&self, key: Bytes) -> Result<Option<T>> {
        let catalog = self.catalog();
        let snapshot = catalog.reader().snapshot().await?;
        catalog
            .reader()
            .get(&snapshot, &key)
            .await?
            .map(|stored| Ok(decode(stored.as_ref())?))
            .transpose()
    }

    async fn catalog_values<T: DeserializeOwned>(&self, prefix: &[u8]) -> Result<Vec<T>> {
        let catalog = self.catalog();
        let snapshot = catalog.reader().snapshot().await?;
        catalog
            .reader()
            .range(&snapshot, KeyRange::prefix(prefix))
            .await?
            .into_values()
            .map(|stored| Ok(decode(&stored)?))
            .collect()
    }

    pub async fn set_catalog(&self, key: Bytes, value: &impl Serialize) -> Result<()> {
        let value = encode(value)?;
        loop {
            let catalog = self.catalog();
            let mut tx = catalog.begin().await?;
            let at = self.commit_time(tx.snapshot())?;
            tx.put(key.clone(), value.clone());
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn remove_catalog(&self, key: Bytes) -> Result<()> {
        loop {
            let catalog = self.catalog();
            let mut tx = catalog.begin().await?;
            tx.delete(key.clone());
            let at = self.commit_time(tx.snapshot())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn checked_mcp_key(name: &str) -> Result<Bytes> {
    if !valid_mcp_server_name(name) {
        return Err(Error::InvalidService("invalid MCP server name"));
    }
    Ok(mcp_key(name))
}

fn random_scope() -> ScopeId {
    let mut id = [0; 16];
    OsRng.fill_bytes(&mut id);
    ScopeId(id)
}

fn create_private_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)?;
    Ok(())
}

async fn create_store(path: &Path) -> Result<TokioPackStore> {
    create_private_directory(path)?;
    let pack = path.join("pack");
    create_private_directory(&pack)?;
    Ok(TokioPackStore::open(pack).await?)
}

fn open_scope(
    store: &TokioPackStore,
    identity: &Identity,
    authority: ScopeAuthority,
    cache: Arc<NodeCache>,
) -> Result<LocalScope> {
    let mut config = ScopeConfig::new(authority.roster.scope_id);
    config.auth_ref = Some(authority.roster.id()?);
    config.key_epoch = authority.roster.key_epoch;
    let access =
        EncryptedChunkAccess::new(store.clone(), authority.membership, SUITE, CODEC, PADDING);
    Ok(Scope::new(
        siphon_db::ScopeReader::new(access, store.clone(), authority.verifier, config, cache),
        identity.signer.clone(),
        TokioWorkPool::default(),
    ))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[tokio::test]
    async fn mcp_configuration_rejects_invalid_names_and_transport_locations() {
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let invalid = McpConfig {
            transport: McpTransport::Stdio {
                program: "relative/server".into(),
                args: vec![],
                env: BTreeMap::new(),
            },
        };
        assert!(profile.set_mcp("local", &invalid).await.is_err());
        for endpoint in [
            "file:///tmp/mcp",
            "mcp.example.invalid",
            "https://operator@mcp.example.invalid/",
            "https://:password@mcp.example.invalid/",
        ] {
            let config = McpConfig {
                transport: McpTransport::Http {
                    endpoint: endpoint.into(),
                    bearer_secret: None,
                },
            };
            assert!(
                profile.set_mcp("remote", &config).await.is_err(),
                "{endpoint}"
            );
        }
        let valid = McpConfig {
            transport: McpTransport::Http {
                endpoint: "https://mcp.example.invalid/api".into(),
                bearer_secret: None,
            },
        };
        assert!(profile.set_mcp("bad/name", &valid).await.is_err());
        assert!(profile.remove_mcp("bad/name").await.is_err());
        assert!(profile.mcp_servers().await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn identity_is_private_and_reopens_with_the_same_roster() {
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let id = profile.device_id();
        let roster = profile.roster(profile.catalog().id()).unwrap();
        drop(profile);
        let reopened = LocalProfile::open(directory.path()).await.unwrap();
        assert_eq!(id, reopened.device_id());
        assert_eq!(roster, reopened.roster(reopened.catalog().id()).unwrap());
        assert_eq!(
            fs::metadata(directory.path().join("identity"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(directory.path().join("authority"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn enrollment_holds_only_device_keys_and_revoke_rotates_scopes() {
        use octoii_core::{
            schema::artifact_key,
            view::{ArtifactEntry, ArtifactManifest},
        };
        use siphon_db::BlobStore;
        use siphon_store::{AuthVerifier, Permission, ScopeKeyResolver};

        let owner_dir = tempfile::tempdir().unwrap();
        let phone_dir = tempfile::tempdir().unwrap();
        let vps_dir = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(owner_dir.path()).await.unwrap();
        let authority = owner.authority_id();
        let catalog = owner.catalog().id();
        let initial = owner
            .catalog()
            .reader()
            .snapshot()
            .await
            .unwrap()
            .head()
            .unwrap()
            .clone();
        let thread = owner
            .create_thread(NewThread {
                mode: octoii_core::permissions::Mode::Default,
                title: "retained history".into(),
                model: "model".into(),
                workspace: None,
            })
            .await
            .unwrap();
        let scope = owner.scope(thread.scope_id).unwrap();
        let mut tx = scope.begin().await.unwrap();
        let staged = BlobStore::new(scope.reader().chunks(), tx.snapshot().crypto())
            .write(b"history".as_slice(), Durability::FullSync)
            .await
            .unwrap();
        let (blob, pin) = staged.into_parts();
        tx.retain(pin);
        let artifact = ArtifactManifest {
            id: "archive".into(),
            title: "archive".into(),
            files: [(
                "history.txt".into(),
                ArtifactEntry {
                    media_type: "text/plain".into(),
                    size: 7,
                    blob,
                },
            )]
            .into(),
        };
        tx.put(artifact_key("archive"), encode(&artifact).unwrap());
        let at = owner.commit_time(tx.snapshot()).unwrap();
        scope.commit(tx, at, Durability::FullSync).await.unwrap();

        let phone_request =
            LocalProfile::device_request(phone_dir.path(), "iPhone".into()).unwrap();
        let vps_request = LocalProfile::device_request(vps_dir.path(), "VPS".into()).unwrap();
        let phone_grant = owner.add_device(&phone_request).await.unwrap();
        let grant_before_rotation = owner.add_device(&vps_request).await.unwrap();

        assert!(matches!(
            LocalProfile::join(vps_dir.path(), phone_grant.clone(), authority).await,
            Err(Error::DeviceNotAuthorized)
        ));
        assert!(matches!(
            LocalProfile::join(phone_dir.path(), phone_grant.clone(), DeviceId([9; 32])).await,
            Err(Error::InvalidEnrollment(_))
        ));
        let phone = LocalProfile::join(phone_dir.path(), phone_grant, authority)
            .await
            .unwrap();
        let vps = LocalProfile::join(vps_dir.path(), grant_before_rotation.clone(), authority)
            .await
            .unwrap();
        assert_eq!(phone.device_id(), phone_request.device);
        assert_eq!(vps.device_id(), vps_request.device);
        assert!(!phone_dir.path().join("authority").exists());
        assert!(!vps_dir.path().join("authority").exists());
        let old_key = phone
            .scope_authority(catalog)
            .unwrap()
            .membership
            .resolve_scope_key(catalog, 0)
            .unwrap();

        owner.revoke_device(phone_request.device).await.unwrap();
        let historical = owner
            .read_artifact_file(&thread.id, "archive", "history.txt", (0, 7), None)
            .await
            .unwrap();
        assert_eq!(&historical[..], b"history");
        let head = owner
            .catalog()
            .reader()
            .snapshot()
            .await
            .unwrap()
            .head()
            .unwrap()
            .clone();
        let current = owner.scope_authority(catalog).unwrap();
        assert_eq!(head.key_epoch, 1);
        assert_eq!(head.auth_ref, Some(current.roster.id().unwrap()));
        assert!(
            current
                .verifier
                .verify_head(catalog, &initial, Permission::Write)
                .is_ok()
        );
        let rotated_key = current.membership.resolve_scope_key(catalog, 1).unwrap();
        assert_ne!(rotated_key.0, old_key.0);
        assert!(
            phone
                .scope_authority(catalog)
                .unwrap()
                .membership
                .resolve_scope_key(catalog, 1)
                .is_err()
        );
        assert!(matches!(
            owner.export_device(phone_request.device),
            Err(Error::DeviceNotAuthorized)
        ));
        owner.revoke_device(phone_request.device).await.unwrap();
        let retry = owner.catalog().reader().snapshot().await.unwrap();
        assert_eq!(retry.head(), Some(&head));
        assert!(matches!(
            owner.revoke_device(DeviceId([9; 32])).await,
            Err(Error::DeviceNotAuthorized)
        ));

        drop(vps);
        let refreshed = owner.export_device(vps_request.device).unwrap();
        let vps = LocalProfile::join(vps_dir.path(), refreshed, authority)
            .await
            .unwrap();
        let keys = vps.scope_authority(catalog).unwrap();
        assert_eq!(
            keys.membership.resolve_scope_key(catalog, 0).unwrap().0,
            old_key.0
        );
        assert_eq!(
            keys.membership.resolve_scope_key(catalog, 1).unwrap().0,
            rotated_key.0
        );
        drop(vps);
        assert!(matches!(
            LocalProfile::join(vps_dir.path(), grant_before_rotation, authority).await,
            Err(Error::InvalidEnrollment(
                "the grant rolls back a trusted roster history"
            ))
        ));
    }

    use octoii_client::{ReadProfile, profile::MEMBERSHIP_FILE};
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    #[cfg(unix)]
    #[tokio::test]
    async fn roster_cache_observes_atomic_replacements() {
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let reader = ReadProfile::open(directory.path()).await.unwrap();
        let catalog = reader.catalog_id();
        let joining = tempfile::tempdir().unwrap();
        let request =
            LocalProfile::device_request(joining.path(), "Joining device".into()).unwrap();
        let original = reader.roster(catalog).unwrap();
        assert!(!original.devices.contains_key(&request.device));

        profile.add_device(&request).await.unwrap();
        assert!(
            reader
                .roster(catalog)
                .unwrap()
                .devices
                .contains_key(&request.device)
        );
        profile.revoke_device(request.device).await.unwrap();
        let revoked = reader.roster(catalog).unwrap();
        assert!(!revoked.devices.contains_key(&request.device));
        assert!(revoked.key_epoch > original.key_epoch);

        let path = directory.path().join(MEMBERSHIP_FILE);
        let original = fs::metadata(&path).unwrap();
        let replacement = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        replacement.as_file().set_len(original.len()).unwrap();
        replacement
            .as_file()
            .set_modified(original.modified().unwrap())
            .unwrap();
        replacement.persist(&path).unwrap();
        let changed = fs::metadata(&path).unwrap();
        assert_eq!(changed.len(), original.len());
        assert_eq!(changed.modified().unwrap(), original.modified().unwrap());
        assert_ne!(changed.ino(), original.ino());
        assert!(matches!(
            reader.roster(catalog),
            Err(octoii_client::Error::Json(_))
        ));
    }
}
