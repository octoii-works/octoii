#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{cell::RefCell, collections::BTreeMap, fs, rc::Rc};

use crate::HostClock;
use bytes::Bytes;
use ed25519_dalek::SigningKey;
use octoii_core::agent::{AgentPhase, AgentState, InboxItem, read_timeline, submit_inbox};
use octoii_core::catalog::{
    CheckoutState, DEVICES, DeviceCapability, DeviceProfile, HostCheckout, McpConfig, McpTransport,
    PREFS, Preferences, ProviderConfig, THREADS, ThreadStatus, ThreadSummary, WORKSPACES,
    WorkspaceMarker, WorkspaceSpec, catalog_scope_id, device_key, mcp_key, provider_key,
    thread_key, workspace_key,
};
use octoii_core::driver::{DriverBinding, ProviderHandleChain};
use octoii_core::extension::validate_extension_id;
use octoii_core::handoff::Handoff;
use octoii_core::llm::ReasoningEffort;
use octoii_core::schema::{
    Audience, HANDOFF, META, PROVIDER_HANDLE_CHAIN, ThreadMeta, decode, encode,
};
use octoii_core::secrets::{
    Redacted, SECRETS, SecretRecord, secret_key, secret_name_key, secrets_scope_id,
};
use octoii_core::view::DurableView;
use octoii_core::{
    agent::ThreadEvent,
    index::{SearchIndex, SearchScope},
    schema::STATE,
};
use rand::{RngCore, rngs::OsRng};
use serde::{Serialize, de::DeserializeOwned};
use siphon::TargetProfile;
use siphon_db::{GcsParams, KeyRange, NodeCache, Scope, ScopeConfig, ScopeSnapshot};
use siphon_store::{
    DeviceId, DeviceRoster, Durability, HlcTimestamp, KeyEnvelope, PackStore, PersonalMembership,
    RefStore, ScopeId,
};
use siphon_tokio::TokioWorkPool;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::{Error, Result, remote::TunnelState};

use crate::membership::{Membership, create_identity};
use octoii_client::{
    NewThread,
    profile::{DeviceGrant, DeviceRequest, Identity, ScopeAuthority, ScopeVerifier},
};

pub type LocalScope =
    Scope<Arc<PackStore>, Arc<PackStore>, ScopeVerifier, PersonalMembership, TokioWorkPool>;

pub(crate) const fn native_target_profile() -> TargetProfile {
    if cfg!(any(target_os = "ios", target_os = "android")) {
        TargetProfile::Mobile
    } else if cfg!(target_os = "linux") {
        TargetProfile::CloudNode
    } else {
        TargetProfile::Desktop
    }
}

/// Host credentials for enrolling one Proc volume through the native SDK.
pub struct ProcVolumeCredentials {
    pub authority: [u8; 32],
    pub device: [u8; 32],
    pub trusted_roster: [u8; 32],
    pub roster: Vec<u8>,
    pub envelope: Vec<u8>,
    pub recipient_secret: Zeroizing<[u8; 32]>,
    pub signer: Zeroizing<[u8; 32]>,
}

/// Verified host checkout held stable while the execution host dispatches a request.
pub struct ExecutionCheckout {
    pub root: PathBuf,
    pub generation: [u8; 32],
    _registration_lock: fs::File,
}

const SECRET_NAME_INDEX: &[u8] = b"schema/secret-name-index";

fn collected_secret_key(collection: [u8; 32]) -> Bytes {
    Bytes::from(format!("secret-collection/{}", hex::encode(collection)))
}

pub struct LocalProfile {
    directory: PathBuf,
    store: Arc<PackStore>,
    cache: Arc<NodeCache>,
    identity: Identity,
    membership: Rc<Membership>,
    catalog: RefCell<Rc<LocalScope>>,
    roster_changes: Mutex<()>,
    clock: HostClock,
    pub(crate) tunnel: TunnelState,
}

impl LocalProfile {
    pub async fn init(path: &Path) -> Result<Self> {
        let store = create_store(path).await?;
        let identity = create_identity(path)?;
        Membership::create_owner(path, &identity)?;
        let profile = Self::from_store(path, store, identity)?;
        profile.index_legacy_secrets().await?;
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
        let store = open_pack(path.join("pack")).await?;
        let profile = Self::from_store(path, store, identity)?;
        profile.index_legacy_secrets().await?;
        crate::workspace_change::recover_on_open(&profile).await?;
        Ok(profile)
    }

    fn from_store(path: &Path, store: Arc<PackStore>, identity: Identity) -> Result<Self> {
        let directory = path.canonicalize()?;
        let membership = Membership::load(&directory, identity.id())?;
        let catalog_id = catalog_scope_id(membership.data.authority_id());
        let scope = membership.authority_for(catalog_id, catalog_id, &identity)?;
        let cache = Arc::new(native_target_profile().node_cache());
        let catalog = open_scope(&store, &identity, scope, Arc::clone(&cache))?;
        Ok(Self {
            directory,
            store,
            cache,
            identity,
            membership: Rc::new(membership),
            catalog: RefCell::new(Rc::new(catalog)),
            roster_changes: Mutex::new(()),
            clock: HostClock::new(),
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
        Membership::join(path, &identity, grant, authority)?;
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
        self.peer_roster_history(self.catalog().id())?
            .pop()
            .ok_or(Error::MissingScopeRoster)
    }

    pub(crate) fn sync_membership(&self) -> Rc<Membership> {
        Rc::clone(&self.membership)
    }

    pub fn peer_roster_history(&self, id: ScopeId) -> Result<Vec<DeviceRoster>> {
        self.membership.signed_roster_history_on_disk(id)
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

    pub fn secrets(&self) -> Result<LocalScope> {
        self.scope(secrets_scope_id(self.authority_id()))
    }

    pub fn scope(&self, id: ScopeId) -> Result<LocalScope> {
        open_scope(
            &self.store,
            &self.identity,
            self.scope_authority(id)?,
            Arc::clone(&self.cache),
        )
    }

    /// Open the Agent-OS volumes using this profile's authority and a dedicated pack.
    pub fn tool_storage(&self, id: ScopeId) -> Result<Rc<dyn octoii_ext_std::ToolStorage>> {
        Ok(Rc::new(crate::tool_storage::ToolScope {
            scope: Rc::new(self.scope(id)?),
            load: None,
        }))
    }

    pub fn proc_native_enrollment(
        &self,
        directory: &Path,
    ) -> Result<impl Fn([u8; 16]) -> Result<ProcVolumeCredentials> + use<>> {
        let identity = Identity {
            signer: self.identity.signer.clone(),
            agreement: self.identity.agreement.clone(),
        };
        let membership = self.membership.for_proc_pack(directory)?;
        let profile_membership = Rc::clone(&self.membership);
        let catalog = self.catalog().id();
        Ok(move |volume| {
            let id = ScopeId(volume);
            let scope = membership.open_scope(id, &identity, || {
                let device = identity.id();
                let roster = profile_membership.data.current(catalog)?;
                let local = roster
                    .devices
                    .get(&device)
                    .ok_or(Error::DeviceNotAuthorized)?;
                Ok(BTreeMap::from([(device, local.clone())]))
            })?;
            let grants = membership.data.scopes.borrow();
            let grant = grants.get(&id).ok_or(Error::MissingScopeRoster)?;
            let mut envelope = None;
            for value in &grant.envelopes {
                let bytes = hex::decode(value)
                    .map_err(|_| Error::InvalidEnrollment("invalid binary key envelope"))?;
                let candidate = KeyEnvelope::decode(&bytes)?;
                if candidate.scope_id == id && candidate.key_epoch == scope.roster.key_epoch {
                    envelope = Some(bytes);
                    break;
                }
            }
            Ok(ProcVolumeCredentials {
                authority: membership.data.authority.to_bytes(),
                device: identity.id().0,
                trusted_roster: scope.roster.id()?.0,
                roster: scope.roster.encode()?,
                envelope: envelope.ok_or(Error::DeviceNotAuthorized)?,
                recipient_secret: Zeroizing::new(identity.agreement.to_bytes()),
                signer: Zeroizing::new(*identity.signer.as_bytes()),
            })
        })
    }

    pub fn cache(&self) -> &Arc<NodeCache> {
        &self.cache
    }

    pub fn clock(&self) -> HostClock {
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
            local
                .observe(previous.hlc, self.clock.now_ms())
                .map_err(siphon_store::StoreError::from)?;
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

    pub async fn create_harness_thread(
        &self,
        title: String,
        model: String,
        workspace_id: &str,
        mode: octoii_core::permissions::Mode,
        instance: octoii_core::driver::HarnessInstanceRef,
        handoff: Option<&Handoff>,
    ) -> Result<ThreadSummary> {
        use octoii_core::{
            catalog::{HarnessInstanceDescriptor, harness_instance_key},
            driver::ExternalBindingState,
        };

        self.workspace_root(workspace_id).await?;
        let descriptor: Option<HarnessInstanceDescriptor> =
            self.catalog_value(harness_instance_key(&instance)).await?;
        if instance.host != self.device_id()
            || !descriptor.is_some_and(|descriptor| descriptor.identity == instance)
        {
            return Err(Error::InvalidService(
                "external account instance is unavailable",
            ));
        }
        let metadata = ThreadMeta {
            thread_id: String::new(),
            title,
            model,
            driver_binding: DriverBinding::External {
                instance,
                state: ExternalBindingState::Ready,
            },
            mode,
            workspace_id: Some(workspace_id.into()),
            lineage: octoii_core::schema::ThreadLineage::Root,
            audience: Audience::Root,
            system_prompt_hash: [0; 32],
            created_hlc: self.timestamp(),
        };
        self.publish_thread(metadata, handoff).await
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
            driver_binding: DriverBinding::OctoiiNative,
            mode,
            workspace_id,
            lineage: octoii_core::schema::ThreadLineage::Root,
            audience: Audience::Root,
            system_prompt_hash: [0; 32],
            created_hlc: self.timestamp(),
        };
        self.publish_thread(metadata, None).await
    }

    pub(crate) async fn publish_thread(
        &self,
        metadata: ThreadMeta,
        handoff: Option<&Handoff>,
    ) -> Result<ThreadSummary> {
        self.publish_thread_as(random_scope(), metadata, handoff)
            .await
    }

    pub(crate) async fn publish_thread_as(
        &self,
        scope_id: ScopeId,
        mut metadata: ThreadMeta,
        handoff: Option<&Handoff>,
    ) -> Result<ThreadSummary> {
        let id = hex::encode(scope_id.0);
        let scope = self.scope(scope_id)?;
        metadata.thread_id.clone_from(&id);
        loop {
            let mut tx = scope.begin().await?;
            if let Some(existing) = scope.get_in(&tx, META).await? {
                let existing: ThreadMeta = decode(existing.as_ref())?;
                let existing_handoff = scope
                    .get_in(&tx, HANDOFF)
                    .await?
                    .map(|stored| decode::<Handoff>(stored.as_ref()))
                    .transpose()?;
                if existing.thread_id != id
                    || existing.lineage != metadata.lineage
                    || existing.title != metadata.title
                    || existing.audience != metadata.audience
                    || existing_handoff.as_ref() != handoff
                {
                    return Err(siphon_store::StoreError::IntegrityMismatch.into());
                }
                metadata = existing;
                break;
            }
            let at = self.commit_time(tx.snapshot())?;
            metadata.created_hlc = at;
            tx.put(META, encode(&metadata)?)?;
            tx.put(
                PROVIDER_HANDLE_CHAIN,
                encode(&ProviderHandleChain::new(scope_id))?,
            )?;
            if let Some(handoff) = handoff {
                tx.put(HANDOFF, encode(handoff)?)?;
            }
            match scope.commit(tx, at, Durability::FullSync).await {
                Ok(_) => break,
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        let summary = ThreadSummary {
            id,
            scope_id,
            title: metadata.title,
            pinned: false,
            archived: false,
            status: ThreadStatus::Idle,
            workspace_id: metadata.workspace_id,
            lineage: metadata.lineage,
            latest_excerpt: None,
            context_label: None,
            active_watch_count: 0,
            completed_turn: None,
            active_view_id: None,
            updated_hlc: metadata.created_hlc,
        };
        let key = thread_key(&summary.id);
        let catalog = self.catalog();
        loop {
            let mut tx = catalog.begin().await?;
            if let Some(existing) = catalog.get_in(&tx, &key).await? {
                let existing: ThreadSummary = decode(existing.as_ref())?;
                if existing.scope_id != scope_id {
                    return Err(siphon_store::StoreError::IntegrityMismatch.into());
                }
                return Ok(existing);
            }
            let at = self.commit_time(tx.snapshot())?;
            tx.put(key.clone(), encode(&summary)?)?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(summary),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn set_archived(&self, thread: &str, archived: bool) -> Result<()> {
        self.update_thread_summary(thread, |summary| summary.archived = archived)
            .await
    }

    pub async fn register_workspace(&self, path: PathBuf) -> Result<WorkspaceSpec> {
        let _lock = crate::workspace_change::begin_change(self).await?;
        let path = path.canonicalize()?;
        if !path.is_dir() || path.starts_with(&self.directory) || self.directory.starts_with(&path)
        {
            return Err(Error::InvalidWorkspace);
        }
        crate::workspace_change::check_paths(self.directory(), &[&path])?;
        let root_path = path.to_str().ok_or(Error::InvalidWorkspace)?;
        let git_common_id = crate::workspace_tools::git_common_id(&path).await?;
        let id = crate::workspace_registration::register(&self.directory, root_path, || {
            hex::encode(random_scope().0)
        })?;
        let checkout = HostCheckout {
            root_path: root_path.into(),
            git_common_id,
            state: CheckoutState::Ready,
        };
        let key = workspace_key(&id);
        loop {
            let catalog = self.catalog();
            let mut tx = catalog.begin().await?;
            let mut workspace = match catalog.get_in(&tx, &key).await? {
                Some(stored) => decode::<WorkspaceSpec>(stored.as_ref())?,
                None => WorkspaceSpec {
                    id: id.clone(),
                    name: path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("/")
                        .into(),
                    host_bindings: BTreeMap::new(),
                    marker: WorkspaceMarker::default(),
                    tracked_folders: Vec::new(),
                    default_profile: None,
                    scripts: BTreeMap::new(),
                },
            };
            if workspace.id != id {
                return Err(Error::UnknownWorkspace(id));
            }
            if workspace
                .checkout(self.device_id())
                .is_some_and(|binding| *binding == checkout)
            {
                return Ok(workspace);
            }
            workspace
                .host_bindings
                .insert(self.device_id(), checkout.clone());
            let at = self.commit_time(tx.snapshot())?;
            tx.put(key.clone(), encode(&workspace)?)?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(workspace),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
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
        self.catalog_value::<WorkspaceSpec>(workspace_key(id))
            .await?
            .filter(|workspace| workspace.id == id)
            .ok_or_else(|| Error::UnknownWorkspace(id.to_owned()))
    }

    pub async fn workspaces(&self) -> Result<Vec<WorkspaceSpec>> {
        self.catalog_values(WORKSPACES).await
    }

    pub(crate) async fn set_workspace_marker(
        &self,
        id: &str,
        marker: WorkspaceMarker,
    ) -> Result<()> {
        self.update_workspace(id, |workspace| {
            workspace.marker.clone_from(&marker);
            Ok(())
        })
        .await?;
        Ok(())
    }

    pub(crate) async fn update_workspace(
        &self,
        id: &str,
        edit: impl Fn(&mut WorkspaceSpec) -> Result<()>,
    ) -> Result<WorkspaceSpec> {
        let key = workspace_key(id);
        let catalog = self.catalog();
        loop {
            let mut tx = catalog.begin().await?;
            let record = catalog
                .get_in(&tx, &key)
                .await?
                .ok_or_else(|| Error::UnknownWorkspace(id.to_owned()))?;
            let mut workspace: WorkspaceSpec = decode(record.as_ref())?;
            if workspace.id != id {
                return Err(siphon_store::StoreError::IntegrityMismatch.into());
            }
            edit(&mut workspace)?;
            let at = self.commit_time(tx.snapshot())?;
            tx.put(key.clone(), encode(&workspace)?)?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(workspace),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) async fn workspace_checkout(&self, id: &str) -> Result<(DeviceId, HostCheckout)> {
        let workspace = self.workspace(id).await?;
        let (host, checkout) = workspace
            .select_checkout(self.device_id())
            .ok_or_else(|| Error::WorkspaceCheckoutUnavailable(id.to_owned()))?;
        Ok((host, checkout.clone()))
    }

    pub async fn workspace_root(&self, id: &str) -> Result<PathBuf> {
        Ok(self.verified_root(id).await?.0)
    }

    pub async fn execution_checkout(&self, id: &str) -> Result<ExecutionCheckout> {
        let lock = crate::workspace_registration::lock(
            &self.directory,
            crate::workspace_registration::Access::Read,
        )
        .await?;
        let (root, revision) = self.verified_root(id).await?;
        let identity = crate::workspace_tools::directory_identity(&root.metadata()?)?;
        let mut hash = blake3::Hasher::new_derive_key("octoii/exec/v1/local-checkout");
        hash.update(
            &postcard::to_stdvec(&(id, &root, identity, revision))
                .map_err(std::io::Error::other)?,
        );
        Ok(ExecutionCheckout {
            root,
            generation: *hash.finalize().as_bytes(),
            _registration_lock: lock,
        })
    }

    async fn verified_root(&self, id: &str) -> Result<(PathBuf, u64)> {
        if crate::workspace_change::pending_for(self.directory(), id)? {
            return Err(Error::WorkspaceBindingChanged(id.into()));
        }
        let (host, checkout) = self.workspace_checkout(id).await?;
        if host != self.device_id() {
            return Err(Error::RemoteWorkspace(hex::encode(host.0)));
        }
        let generation =
            crate::workspace_registration::verify(&self.directory, id, &checkout.root_path)?;
        let registered = PathBuf::from(checkout.root_path);
        let path = registered.canonicalize()?;
        if path != registered
            || !path.is_dir()
            || path.starts_with(&self.directory)
            || self.directory.starts_with(&path)
        {
            return Err(Error::InvalidWorkspace);
        }
        Ok((path, generation))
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
            tx.delete(key.clone())?;
            tx.delete(crate::workspace::baseline_key(thread))?;
            let at = self.commit_time(tx.snapshot())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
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
            tx.put(key.clone(), encode(&grants)?)?;
            let at = self.commit_time(tx.snapshot())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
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
            tx.put(PREFS, encode(&preferences)?)?;
            let at = self.commit_time(tx.snapshot())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Backfill legacy names at the privileged writer before serving readers.
    async fn index_legacy_secrets(&self) -> Result<()> {
        let scope = self.secrets()?;
        loop {
            let mut tx = scope.begin().await?;
            if tx.snapshot().head().is_none()
                || scope
                    .reader()
                    .get(tx.snapshot(), SECRET_NAME_INDEX)
                    .await?
                    .is_some()
            {
                return Ok(());
            }
            for key in scope
                .reader()
                .range(tx.snapshot(), KeyRange::prefix(SECRETS))
                .await?
                .into_keys()
            {
                let name = std::str::from_utf8(&key[SECRETS.len()..])
                    .map_err(|_| Error::InvalidService("invalid vault label"))?;
                let key = secret_name_key(name);
                if scope.reader().get(tx.snapshot(), &key).await?.is_none() {
                    tx.put(key, Bytes::new())?;
                }
            }
            tx.put(Bytes::from_static(SECRET_NAME_INDEX), Bytes::new())?;
            let at = self.commit_time(tx.snapshot())?;
            match scope.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn set_secret(&self, name: &str, value: Redacted<String>) -> Result<()> {
        let scope = self.secrets()?;
        let record = SecretRecord {
            value,
            collection: None,
            updated_hlc: self.timestamp(),
        };
        let stored = encode(&record)?;
        loop {
            let mut tx = scope.begin().await?;
            let at = self.commit_time(tx.snapshot())?;
            if tx.snapshot().head().is_none() {
                tx.put(SECRET_NAME_INDEX, Bytes::new())?;
            }
            tx.put(secret_name_key(name), Bytes::new())?;
            tx.put(secret_key(name), stored.clone())?;
            match scope.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Stage input under the approval identity until its durable effect runs.
    pub(crate) async fn stage_collected_secret(
        &self,
        label: &str,
        collection: [u8; 32],
        value: Redacted<String>,
    ) -> Result<()> {
        let scope = self.secrets()?;
        let reader = scope.reader();
        let key = collected_secret_key(collection);
        let label_key = secret_key(label);
        let stored = encode(&SecretRecord {
            value: value.clone(),
            collection: Some(collection),
            updated_hlc: self.timestamp(),
        })?;
        loop {
            let mut tx = scope.begin().await?;
            if reader.get(tx.snapshot(), &label_key).await?.is_some() {
                return Err(Error::SecretLabelTaken);
            }
            if let Some(previous) = reader.get(tx.snapshot(), &key).await? {
                let previous: SecretRecord = decode(previous.as_ref())
                    .map_err(|_| Error::InvalidService("invalid collected credential"))?;
                return if previous.collection == Some(collection) && previous.value == value {
                    Ok(())
                } else {
                    Err(Error::InvalidService(
                        "retry requires the same collected credential",
                    ))
                };
            }
            let at = self.commit_time(tx.snapshot())?;
            if tx.snapshot().head().is_none() {
                tx.put(SECRET_NAME_INDEX, Bytes::new())?;
            }
            tx.put(key.clone(), stored.clone())?;
            match scope.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Publish the credential and its label together, only for its approved request.
    pub(crate) async fn finalize_collected_secret(
        &self,
        label: &str,
        collection: [u8; 32],
        hub: Option<&crate::HubClient>,
    ) -> Result<()> {
        let scope = self.secrets()?;
        if let Some(hub) = hub {
            self.sync_secrets(hub).await?;
            let coordinated = self.execution_scope(scope.id(), Some(hub))?;
            return self
                .finalize_collection(&coordinated, label, collection)
                .await;
        }
        self.finalize_collection(&scope, label, collection).await
    }

    async fn finalize_collection<R: RefStore>(
        &self,
        scope: &crate::ExecutionScope<R>,
        label: &str,
        collection: [u8; 32],
    ) -> Result<()> {
        let reader = scope.reader();
        let pending = collected_secret_key(collection);
        let key = secret_key(label);
        let name = secret_name_key(label);
        loop {
            let mut tx = scope.begin().await?;
            if let Some(metadata) = reader.get(tx.snapshot(), &name).await? {
                return if metadata.as_ref() == collection {
                    Ok(())
                } else {
                    Err(Error::SecretLabelTaken)
                };
            }
            if reader.get(tx.snapshot(), &key).await?.is_some() {
                return Err(Error::SecretLabelTaken);
            }
            let value = reader
                .get(tx.snapshot(), &pending)
                .await?
                .ok_or(Error::InvalidService(
                    "collected credential is unavailable on this device",
                ))?;
            let at = self.commit_time(tx.snapshot())?;
            tx.put(name.clone(), Bytes::copy_from_slice(&collection))?;
            tx.put(key.clone(), Bytes::copy_from_slice(value.as_ref()))?;
            tx.delete(pending.clone())?;
            match scope.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(crate) async fn has_credential(&self, label: &str) -> Result<bool> {
        let scope = self.secrets()?;
        let reader = scope.reader();
        Ok(reader
            .get(&reader.snapshot().await?, &secret_name_key(label))
            .await?
            .is_some())
    }

    pub async fn secret_names(&self) -> Result<Vec<String>> {
        Ok(octoii_client::records::read_secret_names(self.secrets()?.reader()).await?)
    }

    pub async fn secret(&self, name: &str) -> Result<Option<SecretRecord>> {
        scope_value(&self.secrets()?, &secret_key(name)).await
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
        scope: &Scope<Arc<PackStore>, R, ScopeVerifier, PersonalMembership, TokioWorkPool>,
    ) -> Result<()> {
        let snapshot = scope.reader().snapshot().await?;
        let Some(state) = scope.reader().get(&snapshot, STATE).await? else {
            return Ok(());
        };
        let state: AgentState = decode(state.as_ref())?;
        let current = match state.phase {
            AgentPhase::Idle | AgentPhase::Dormant
                if state.completed_turn_outcome
                    == Some(octoii_core::agent::AutomationRunOutcome::Failed) =>
            {
                ThreadStatus::Failed
            }
            AgentPhase::Idle => ThreadStatus::Idle,
            AgentPhase::RunningLlm | AgentPhase::RunningTools => ThreadStatus::Running,
            AgentPhase::WaitingApproval => ThreadStatus::WaitingApproval,
            AgentPhase::Dormant => ThreadStatus::Dormant,
        };
        let metadata = scope
            .reader()
            .get(&snapshot, META)
            .await?
            .map(|value| decode::<ThreadMeta>(value.as_ref()))
            .transpose()?;
        self.update_thread_summary(thread, |summary| {
            if let Some(metadata) = &metadata {
                summary.workspace_id.clone_from(&metadata.workspace_id);
                summary.lineage = metadata.lineage.clone();
            }
            if state.latest_excerpt.is_some() {
                summary.latest_excerpt.clone_from(&state.latest_excerpt);
            }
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
            tx.put(key.clone(), encode(&next)?)?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn catalog_value<T: DeserializeOwned>(&self, key: Bytes) -> Result<Option<T>> {
        scope_value(&self.catalog(), &key).await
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

    pub(crate) async fn keep_catalog_advisory(&self, id: &str) -> Result<()> {
        let key = octoii_core::advisory::advisory_key(id)
            .ok_or(Error::InvalidService("invalid advisory identity"))?;
        loop {
            let catalog = self.catalog();
            let mut tx = catalog.begin().await?;
            let Some(value) = catalog.get_in(&tx, &key).await? else {
                return Ok(());
            };
            let mut advisory: octoii_core::advisory::Advisory = decode(value.as_ref())?;
            if !advisory.keep() {
                return Ok(());
            }
            let at = self.commit_time(tx.snapshot())?;
            tx.put(key.clone(), encode(&advisory)?)?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn set_catalog(&self, key: Bytes, value: &impl Serialize) -> Result<()> {
        let value = encode(value)?;
        loop {
            let catalog = self.catalog();
            let mut tx = catalog.begin().await?;
            let at = self.commit_time(tx.snapshot())?;
            tx.put(key.clone(), value.clone())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(crate) async fn remove_catalog(&self, key: Bytes) -> Result<()> {
        loop {
            let catalog = self.catalog();
            let mut tx = catalog.begin().await?;
            tx.delete(key.clone())?;
            let at = self.commit_time(tx.snapshot())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

async fn scope_value<T: DeserializeOwned>(scope: &LocalScope, key: &[u8]) -> Result<Option<T>> {
    let reader = scope.reader();
    reader
        .get(&reader.snapshot().await?, key)
        .await?
        .map(|stored| Ok(decode(stored.as_ref())?))
        .transpose()
}

fn checked_mcp_key(name: &str) -> Result<Bytes> {
    validate_extension_id(name)
        .map_err(|_| Error::InvalidService("invalid or reserved MCP server name"))?;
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

async fn create_store(path: &Path) -> Result<Arc<PackStore>> {
    create_private_directory(path)?;
    let pack = path.join("pack");
    create_private_directory(&pack)?;
    open_pack(pack).await
}

async fn open_pack(path: PathBuf) -> Result<Arc<PackStore>> {
    Ok(tokio::task::spawn_blocking(move || {
        PackStore::open_with_config(path, native_target_profile().pack_config()).map(Arc::new)
    })
    .await
    .map_err(std::io::Error::other)??)
}

fn open_scope(
    store: &Arc<PackStore>,
    identity: &Identity,
    authority: ScopeAuthority,
    cache: Arc<NodeCache>,
) -> Result<LocalScope> {
    let config = native_target_profile().scope_config(ScopeConfig::new(authority.roster.scope_id));
    Ok(Scope::new(
        authority.into_reader(store.clone(), store.clone(), cache, config)?,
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
    async fn independent_reader_observes_published_view_with_writer_open() {
        use octoii_core::view::{SurfaceContent, ViewPayload};

        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let reader = ReadProfile::open(directory.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Live view".into(),
                model: "model".into(),
                workspace: None,
                mode: octoii_core::permissions::Mode::Default,
            })
            .await
            .unwrap();
        assert!(reader.views(&thread.id).await.unwrap().is_empty());

        let view = DurableView {
            id: "live".into(),
            title: "New view".into(),
            revision: 1,
            open: true,
            content: ViewPayload::Surface(SurfaceContent::Detail {
                summary: None,
                markdown: "Published by the active writer".into(),
                metadata: vec![],
            }),
        };
        let scope = profile.scope(thread.scope_id).unwrap();
        let mut tx = scope.begin().await.unwrap();
        tx.put(
            octoii_core::schema::view_key(&view.id),
            encode(&view).unwrap(),
        )
        .unwrap();
        let at = profile.commit_time(tx.snapshot()).unwrap();
        scope.commit(tx, at, Durability::FullSync).await.unwrap();
        assert_eq!(reader.views(&thread.id).await.unwrap(), [view]);
    }

    #[tokio::test]
    async fn invalid_catalog_key_leaves_the_verified_head_unchanged() {
        use siphon_db::{DbError, DbLimits};

        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let catalog = profile.catalog();
        let before = catalog.reader().snapshot().await.unwrap();
        let key = Bytes::from(vec![b'k'; DbLimits::DEFAULT.max_key_bytes + 1]);
        assert!(matches!(
            profile.set_catalog(key, &"value").await,
            Err(Error::Db(DbError::KeyTooLarge))
        ));
        let after = catalog.reader().snapshot().await.unwrap();
        assert_eq!(after.ref_hash(), before.ref_hash());
    }

    #[tokio::test]
    async fn overflow_event_survives_journal_advance_and_rollup_on_the_profile_pack() {
        use std::num::NonZeroU64;

        use octoii_core::schema::event_key;
        use rand::{SeedableRng, rngs::StdRng};
        use siphon_db::{DbLimits, Value};
        use siphon_durable::{TurnCx, claim_and_commit_turn};

        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Tool output".into(),
                model: "model".into(),
                workspace: None,
                mode: octoii_core::permissions::Mode::Default,
            })
            .await
            .unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let profile_reader = ReadProfile::open(directory.path()).await.unwrap();
        let reader = profile_reader.scope(thread.scope_id).unwrap();
        let previous = reader.snapshot().await.unwrap();
        let base = scope.begin().await.unwrap();
        let mut turn = TurnCx::new(&scope, &base);
        let mut output = vec![0; 96 * 1024];
        StdRng::seed_from_u64(18).fill_bytes(&mut output);
        let event = ThreadEvent::ToolResult {
            call_id: "large-result".into(),
            tool_name: "read-report".into(),
            output: serde_json::Value::String(hex::encode(output)),
            is_error: false,
            interrupted: false,
            view_id: None,
            duration_ms: None,
            file_diff: None,
        };
        let encoded = encode(&event).unwrap();
        assert!(encoded.len() > 128 * 1024);
        assert!(encoded.len() > DbLimits::DEFAULT.inline_value_threshold);
        let seq = turn.emit(encoded.clone()).await.unwrap();
        let turn = turn.into_commit();
        let receipt = claim_and_commit_turn(
            &scope,
            base,
            profile.timestamp().physical_ms,
            NonZeroU64::new(60_000).unwrap(),
            turn,
        )
        .await
        .unwrap();
        assert_eq!(receipt.event_cursor_range, Some(seq..=seq));

        profile_reader.refresh().await.unwrap();
        let head = reader
            .refs()
            .get_ref(thread.scope_id)
            .await
            .unwrap()
            .unwrap();
        let journal = reader.snapshot_advance(&previous, head).await.unwrap();
        assert_eq!(journal.root(), previous.root());
        assert_eq!(journal.ref_hash(), Some(receipt.ref_hash));
        let key = event_key(seq);
        assert!(matches!(
            reader.get(&journal, &key).await.unwrap(),
            Some(Value::Blob(value)) if value == encoded
        ));

        let at = profile.commit_time(&journal).unwrap();
        let rollup = scope
            .rollup(at, Durability::FullSync)
            .await
            .unwrap()
            .unwrap();
        profile_reader.refresh().await.unwrap();
        let materialized = reader
            .snapshot_advance(&journal, rollup.head)
            .await
            .unwrap();
        reader
            .verify_scope_invariants(materialized.head().unwrap())
            .await
            .unwrap();
        assert_ne!(materialized.root(), journal.root());
        assert!(matches!(
            reader.get(&materialized, &key).await.unwrap(),
            Some(Value::Blob(value)) if value == encoded
        ));
        let history = profile_reader.history(&thread.id).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].0, seq);
        assert_eq!(encode(&history[0].1).unwrap(), encoded);
    }

    #[tokio::test]
    async fn secret_records_use_their_own_uncompressed_padded_scope() {
        use octoii_core::secrets::SECRETS;
        use siphon_db::chunk_kinds::COMMIT;
        use siphon_store::{
            ChunkCrypto, ChunkStore, CipherSuite, Codec, Padding, ScopeKeyResolver,
        };

        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let catalog = profile.catalog();
        let catalog_before = catalog.reader().snapshot().await.unwrap();
        let value = "credentials".repeat(512);
        profile
            .set_secret("provider", value.clone().into())
            .await
            .unwrap();

        let catalog_after = catalog.reader().snapshot().await.unwrap();
        assert_eq!(catalog_before.ref_hash(), catalog_after.ref_hash());
        assert!(
            catalog
                .reader()
                .range(&catalog_after, KeyRange::prefix(SECRETS))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            profile.secret("provider").await.unwrap().unwrap().value,
            value.into()
        );

        let secrets = profile.secrets().unwrap();
        assert_ne!(secrets.id(), catalog.id());
        for (scope, codec) in [(&*catalog, Codec::Lz4), (&secrets, Codec::None)] {
            let reader = scope.reader();
            let snapshot = reader.snapshot().await.unwrap();
            let cap = snapshot.commit_cap().unwrap();
            let scope_id = scope.id();
            let epoch = snapshot.head().unwrap().key_epoch;
            let key = profile
                .scope_authority(scope_id)
                .unwrap()
                .membership
                .resolve_scope_key(scope_id, epoch)
                .unwrap();
            let expected = ChunkCrypto::new(
                scope_id,
                epoch,
                &key,
                CipherSuite::XChaCha20Poly1305,
                codec,
                Padding::Padme,
            );
            let wire = reader
                .chunks()
                .get_batch(&[cap.id])
                .await
                .unwrap()
                .pop()
                .unwrap()
                .unwrap();
            let raw = expected.open(COMMIT, &cap, &wire).unwrap();
            assert_eq!(expected.seal(COMMIT, &raw).unwrap().1, wire);
        }

        let reader = ReadProfile::open(directory.path()).await.unwrap();
        assert_eq!(reader.secret_names().await.unwrap(), ["provider"]);
    }

    #[tokio::test]
    async fn secret_names_backfill_from_legacy_records_on_writer_open() {
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let scope = profile.secrets().unwrap();
        let mut tx = scope.begin().await.unwrap();
        let legacy = serde_json::json!({
            "value": "legacy-vault-sentinel",
            "updated_hlc": serde_json::to_value(SecretRecord {
                value: "unused".into(),
                collection: None,
                updated_hlc: profile.timestamp(),
            }).unwrap()["updated_hlc"].clone()
        });
        tx.put(secret_key("legacy"), encode(&legacy).unwrap())
            .unwrap();
        let at = profile.commit_time(tx.snapshot()).unwrap();
        scope.commit(tx, at, Durability::FullSync).await.unwrap();
        let reader = ReadProfile::open(directory.path()).await.unwrap();
        assert!(reader.secret_names().await.unwrap().is_empty());
        drop((scope, profile, reader));

        let profile = LocalProfile::open(directory.path()).await.unwrap();
        let reader = ReadProfile::open(directory.path()).await.unwrap();
        assert_eq!(reader.secret_names().await.unwrap(), ["legacy"]);
        assert_eq!(
            profile.secret("legacy").await.unwrap().unwrap().value,
            "legacy-vault-sentinel".into()
        );
    }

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
        let secrets = owner.secrets().unwrap().id();
        owner
            .set_secret("provider", "retained".into())
            .await
            .unwrap();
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
        let blob_id = blob.id();
        tx.retain(pin);
        let artifact = ArtifactManifest {
            id: "archive".into(),
            title: "archive".into(),
            revision: 1,
            files: [(
                "history.txt".into(),
                ArtifactEntry {
                    media_type: "text/plain".into(),
                    size: 7,
                    blob: blob.0,
                },
            )]
            .into(),
        };
        tx.put(artifact_key("archive"), encode(&artifact).unwrap())
            .unwrap();
        let at = owner.commit_time(tx.snapshot()).unwrap();
        scope.commit(tx, at, Durability::FullSync).await.unwrap();

        let phone_request =
            LocalProfile::device_request(phone_dir.path(), "iPhone".into()).unwrap();
        let vps_request = LocalProfile::device_request(vps_dir.path(), "VPS".into()).unwrap();
        let phone_grant = owner.add_device(&phone_request).await.unwrap();
        let grant_before_rotation = owner.add_device(&vps_request).await.unwrap();

        let mut incomplete = phone_grant.clone();
        incomplete
            .scopes
            .retain(|grant| grant.rosters().unwrap().last().unwrap().scope_id != secrets);
        assert!(matches!(
            LocalProfile::join(phone_dir.path(), incomplete, authority).await,
            Err(Error::InvalidEnrollment(
                "the enrollment grant is missing a personal scope roster"
            ))
        ));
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
        let old_secret_key = phone
            .scope_authority(secrets)
            .unwrap()
            .membership
            .resolve_scope_key(secrets, 0)
            .unwrap();

        owner.revoke_device(phone_request.device).await.unwrap();
        let scope = owner.secrets().unwrap();
        let snapshot = scope.reader().snapshot().await.unwrap();
        assert_eq!(snapshot.head().unwrap().key_epoch, 1);
        assert_eq!(
            owner.secret("provider").await.unwrap().unwrap().value,
            "retained".into()
        );
        assert!(
            phone
                .scope_authority(secrets)
                .unwrap()
                .membership
                .resolve_scope_key(secrets, 1)
                .is_err()
        );
        let historical = owner
            .read_artifact_file(&thread.id, "archive", "history.txt", (0, 7), None)
            .await
            .unwrap();
        assert_eq!(&historical[..], b"history");
        assert!(
            owner
                .peer_chunk_ids(thread.scope_id)
                .await
                .unwrap()
                .contains(&blob_id)
        );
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
        let secret_keys = vps.scope_authority(secrets).unwrap();
        assert_eq!(
            secret_keys
                .membership
                .resolve_scope_key(secrets, 0)
                .unwrap()
                .0,
            old_secret_key.0
        );
        assert_ne!(
            secret_keys
                .membership
                .resolve_scope_key(secrets, 1)
                .unwrap()
                .0,
            old_secret_key.0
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

    #[tokio::test]
    async fn keeping_an_advisory_persists_one_decision_in_the_catalog() {
        use octoii_core::advisory::{Advisory, AdvisoryKind, AdvisoryStatus};

        let dir = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(dir.path()).await.unwrap();
        let advisory = Advisory::open(
            AdvisoryKind::MigratedSourceRetained {
                workspace_id: "old-workspace".into(),
                migration_id: "local-migration".into(),
                host: profile.device_id(),
                root_path: "/recorded-path".into(),
            },
            profile.timestamp(),
        );
        let key = advisory.key().unwrap();
        let id = std::str::from_utf8(key.strip_prefix(b"advisory/").unwrap()).unwrap();
        profile.set_catalog(key.clone(), &advisory).await.unwrap();
        profile.keep_catalog_advisory(id).await.unwrap();
        profile.keep_catalog_advisory(id).await.unwrap();
        let saved: Advisory = profile.catalog_value(key.clone()).await.unwrap().unwrap();
        assert_eq!(saved.status, AdvisoryStatus::Kept);
        assert_eq!(saved.key().unwrap(), key);
    }
}
