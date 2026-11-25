use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use octoii_core::agent::{AgentPhase, AgentState, InboxItem, read_timeline, submit_inbox};
use octoii_core::catalog::{
    DEVICES, DeviceCapability, DeviceProfile, ProviderConfig, SECRETS, SecretRecord, THREADS,
    ThreadStatus, ThreadSummary, WORKSPACES, WorkspaceSpec, catalog_scope_id, device_key,
    provider_key, secret_key, thread_key, workspace_key,
};
use octoii_core::schema::{Audience, META, ThreadMeta, decode, encode};
use octoii_core::view::DurableView;
use octoii_core::{
    agent::ThreadEvent,
    index::{SearchIndex, SearchScope},
    schema::STATE,
};
use rand::{RngCore, rngs::OsRng};
use serde::{Serialize, de::DeserializeOwned};
use siphon_db::{GcsParams, KeyRange, Scope, ScopeConfig, ScopeSnapshot};
use siphon_durable::Clock;
use siphon_store::{
    CipherSuite, Codec, DeviceId, DeviceRoster, Durability, EncryptedChunkAccess, HlcTimestamp,
    MasterRootKey, PackStore, Padding, Permission, PersonalMembership, PersonalVerifier,
    RosterDevice, ScopeId, ScopeKeyMode,
};
use siphon_tokio::{TokioClock, TokioWorkPool};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{Error, Result};

pub type LocalScope =
    Scope<Arc<PackStore>, Arc<PackStore>, PersonalVerifier, PersonalMembership, TokioWorkPool>;

const IDENTITY_FILE: &str = "identity";
const IDENTITY_VERSION: u8 = 1;

struct Identity {
    root: [u8; 32],
    authority: SigningKey,
    device: SigningKey,
    agreement: StaticSecret,
}

impl Identity {
    fn generate() -> Self {
        let mut root = [0; 32];
        OsRng.fill_bytes(&mut root);
        Self {
            root,
            authority: SigningKey::generate(&mut OsRng),
            device: SigningKey::generate(&mut OsRng),
            agreement: StaticSecret::random_from_rng(OsRng),
        }
    }

    fn load(path: &Path) -> Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Err(Error::Uninitialized),
            Err(error) => return Err(error.into()),
        };
        let Ok([IDENTITY_VERSION, material @ ..]) = <[u8; 129]>::try_from(bytes) else {
            return Err(Error::InvalidIdentity);
        };
        let [root, authority, device, agreement] = material.as_chunks::<32>().0 else {
            return Err(Error::InvalidIdentity);
        };
        Ok(Self {
            root: *root,
            authority: SigningKey::from_bytes(authority),
            device: SigningKey::from_bytes(device),
            agreement: StaticSecret::from(*agreement),
        })
    }

    fn persist(&self, path: &Path) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(path)?;
        file.write_all(&[IDENTITY_VERSION])?;
        file.write_all(&self.root)?;
        file.write_all(self.authority.as_bytes())?;
        file.write_all(self.device.as_bytes())?;
        file.write_all(self.agreement.as_bytes())?;
        file.as_file().sync_all()?;
        match file.persist_noclobber(path.join(IDENTITY_FILE)) {
            Ok(_) => fs::File::open(path)?.sync_all()?,
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.error.into()),
        }
        Ok(())
    }

    fn device_id(&self) -> DeviceId {
        DeviceId(self.device.verifying_key().to_bytes())
    }

    fn roster(&self, scope: ScopeId) -> Result<DeviceRoster> {
        let mut roster = DeviceRoster::new(scope, 1, 0, ScopeKeyMode::Derived);
        roster.devices.insert(
            self.device_id(),
            RosterDevice {
                agreement_key: PublicKey::from(&self.agreement).to_bytes(),
                permissions: [
                    Permission::Read,
                    Permission::Write,
                    Permission::AcquireLease,
                    Permission::Admin,
                ]
                .into(),
            },
        );
        roster.sign(&self.authority)?;
        Ok(roster)
    }
}

pub struct NewThread {
    pub title: String,
    pub model: String,
    pub workspace: Option<PathBuf>,
}

pub struct LocalProfile {
    directory: PathBuf,
    store: Arc<PackStore>,
    identity: Identity,
    catalog: LocalScope,
    clock: TokioClock,
}

impl LocalProfile {
    pub async fn init(path: &Path) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let pack = path.join("pack");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&pack)?;
        let store = Arc::new(PackStore::open(pack)?);
        let identity_path = path.join(IDENTITY_FILE);
        if !identity_path.try_exists()? {
            Identity::generate().persist(path)?;
        }
        let profile = Self::from_store(path, store, Identity::load(&identity_path)?)?;
        profile.register_local_device().await?;
        Ok(profile)
    }

    pub fn open(path: &Path) -> Result<Self> {
        let identity = Identity::load(&path.join(IDENTITY_FILE))?;
        let store = Arc::new(PackStore::open(path.join("pack"))?);
        Self::from_store(path, store, identity)
    }

    fn from_store(path: &Path, store: Arc<PackStore>, identity: Identity) -> Result<Self> {
        let catalog_id = catalog_scope_id(DeviceId(identity.authority.verifying_key().to_bytes()));
        let catalog = open_scope(&store, &identity, catalog_id)?;
        Ok(Self {
            directory: path.canonicalize()?,
            store,
            identity,
            catalog,
            clock: TokioClock::new(),
        })
    }

    pub fn device_id(&self) -> DeviceId {
        self.identity.device_id()
    }

    pub fn authority_id(&self) -> DeviceId {
        DeviceId(self.identity.authority.verifying_key().to_bytes())
    }

    pub fn roster(&self, id: ScopeId) -> Result<DeviceRoster> {
        self.identity.roster(id)
    }

    pub fn catalog(&self) -> &LocalScope {
        &self.catalog
    }

    pub fn scope(&self, id: ScopeId) -> Result<LocalScope> {
        open_scope(&self.store, &self.identity, id)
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
        let snapshot = self.catalog.snapshot().await?;
        if self
            .catalog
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
        };
        self.set_catalog(device_key(id), &device).await
    }

    pub async fn create_thread(&self, new: NewThread) -> Result<ThreadSummary> {
        let workspace_id = match new.workspace {
            Some(path) => Some(self.register_workspace(path).await?.id),
            None => None,
        };
        let metadata = ThreadMeta {
            thread_id: String::new(),
            title: new.title,
            model: new.model,
            workspace_id,
            parent_thread_id: None,
            audience: Audience::Root,
            system_prompt_hash: [0; 32],
            created_hlc: self.timestamp(),
        };
        self.publish_thread(metadata).await
    }

    pub(crate) async fn publish_thread(&self, mut metadata: ThreadMeta) -> Result<ThreadSummary> {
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
            active_view_id: None,
            updated_hlc: at,
        };
        self.set_catalog(thread_key(&summary.id), &summary).await?;
        Ok(summary)
    }

    async fn register_workspace(&self, path: PathBuf) -> Result<WorkspaceSpec> {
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

    pub(crate) async fn workspace_root(&self, id: &str) -> Result<PathBuf> {
        let workspace = self.workspace(id).await?;
        if workspace.host_device_id != self.device_id() {
            return Err(Error::RemoteWorkspace(hex::encode(
                workspace.host_device_id.0,
            )));
        }
        let path = PathBuf::from(workspace.root_path);
        if path.starts_with(&self.directory) || self.directory.starts_with(&path) {
            return Err(Error::InvalidWorkspace);
        }
        Ok(path)
    }

    pub async fn history(&self, thread: &str) -> Result<Vec<(u64, ThreadEvent)>> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        Ok(read_timeline(&scope, &scope.snapshot().await?).await?)
    }

    pub async fn views(&self, thread: &str) -> Result<Vec<DurableView>> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        let snapshot = scope.snapshot().await?;
        scope
            .read_range(&snapshot, KeyRange::prefix(b"v/"))
            .await?
            .into_values()
            .map(|stored| Ok(decode(&stored)?))
            .collect()
    }

    pub async fn search(&self, query: &str) -> Result<Vec<ThreadSummary>> {
        let index = SearchIndex::load(
            &self.catalog,
            SearchScope::Catalog,
            GcsParams::basic(self.catalog.id().0),
        )
        .await?;
        index
            .search(query)
            .into_iter()
            .filter_map(|key| index.get(key))
            .map(|value| Ok(decode(value)?))
            .collect()
    }

    pub async fn set_provider(&self, name: &str, config: &ProviderConfig) -> Result<()> {
        self.set_catalog(provider_key(name), config).await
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
        let snapshot = self.catalog.snapshot().await?;
        self.catalog
            .read_range(&snapshot, KeyRange::prefix(SECRETS))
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
        self.catalog_values(DEVICES).await
    }

    pub async fn enqueue(&self, thread: &str, item: &InboxItem) -> Result<Bytes> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        Ok(submit_inbox(&scope, self.timestamp(), item).await?)
    }

    pub(crate) fn sync_signer(&self) -> SigningKey {
        self.identity.device.clone()
    }

    pub(crate) fn membership(&self, roster: DeviceRoster) -> Result<PersonalMembership> {
        let mut verifier = PersonalVerifier::new(self.identity.authority.verifying_key());
        verifier.install_roster(roster)?;
        Ok(PersonalMembership::new(
            verifier,
            MasterRootKey(self.identity.root),
        ))
    }

    pub(crate) async fn refresh_summary(&self, thread: &str, scope: &LocalScope) -> Result<()> {
        let snapshot = scope.snapshot().await?;
        let Some(state) = scope.get(&snapshot, STATE).await? else {
            return Ok(());
        };
        let state: AgentState = decode(state.as_ref())?;
        let current = match state.phase {
            AgentPhase::Idle => ThreadStatus::Idle,
            AgentPhase::RunningLlm | AgentPhase::RunningTools => ThreadStatus::Running,
            AgentPhase::WaitingApproval => ThreadStatus::WaitingApproval,
            AgentPhase::Dormant => ThreadStatus::Dormant,
        };
        let mut summary = self.thread(thread).await?;
        if summary.status != current {
            summary.status = current;
            summary.updated_hlc = self.timestamp();
            self.set_catalog(thread_key(thread), &summary).await?;
        }
        Ok(())
    }

    pub(crate) async fn catalog_value<T: DeserializeOwned>(&self, key: Bytes) -> Result<Option<T>> {
        let snapshot = self.catalog.snapshot().await?;
        self.catalog
            .get(&snapshot, &key)
            .await?
            .map(|stored| Ok(decode(stored.as_ref())?))
            .transpose()
    }

    async fn catalog_values<T: DeserializeOwned>(&self, prefix: &[u8]) -> Result<Vec<T>> {
        let snapshot = self.catalog.snapshot().await?;
        self.catalog
            .read_range(&snapshot, KeyRange::prefix(prefix))
            .await?
            .into_values()
            .map(|stored| Ok(decode(&stored)?))
            .collect()
    }

    async fn set_catalog(&self, key: Bytes, value: &impl Serialize) -> Result<()> {
        let value = encode(value)?;
        loop {
            let mut tx = self.catalog.begin().await?;
            let at = self.commit_time(tx.snapshot())?;
            tx.put(key.clone(), value.clone());
            match self.catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn random_scope() -> ScopeId {
    let mut id = [0; 16];
    OsRng.fill_bytes(&mut id);
    ScopeId(id)
}

fn open_scope(store: &Arc<PackStore>, identity: &Identity, id: ScopeId) -> Result<LocalScope> {
    let mut verifier = PersonalVerifier::new(identity.authority.verifying_key());
    let mut config = ScopeConfig::new(id);
    config.auth_ref = Some(verifier.install_roster(identity.roster(id)?)?);
    let keys = PersonalMembership::new(verifier.clone(), MasterRootKey(identity.root));
    let access = EncryptedChunkAccess::new(
        Arc::clone(store),
        keys,
        CipherSuite::XChaCha20Poly1305,
        Codec::Lz4,
        Padding::Padme,
    );
    Ok(Scope::new(
        access,
        Arc::clone(store),
        verifier,
        identity.device.clone(),
        config,
        TokioWorkPool::default(),
    ))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn identity_is_private_and_reopens_with_the_same_roster() {
        let directory = tempfile::tempdir().unwrap();
        let identity = Identity::generate();
        identity.persist(directory.path()).unwrap();
        let path = directory.path().join(IDENTITY_FILE);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        let loaded = Identity::load(&path).unwrap();
        let scope = ScopeId([7; 16]);
        assert_eq!(
            identity.roster(scope).unwrap(),
            loaded.roster(scope).unwrap()
        );
    }
}
