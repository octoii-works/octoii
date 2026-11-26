//! Concurrent, authenticated read-only access to a daemon-owned local pack.
#[cfg(unix)]
use crate::reactive::{ReactiveStore, Source, initial_diffs};
use crate::{
    DeviceGrant, Error, Result, ScopeVerifier,
    membership::{CODEC, Identity, Membership, PADDING, SUITE},
};
use bytes::Bytes;
#[cfg(unix)]
use octoii_core::schema::{EVENTS, event_key};
use octoii_core::{
    agent::{ThreadEvent, read_timeline},
    catalog::{
        DEVICES, DeviceProfile, McpConfig, PREFS, Preferences, SECRETS, THREADS, ThreadSummary,
        WORKSPACES, WorkspaceSpec, catalog_scope_id, thread_key, workspace_key,
    },
    index::{SearchIndex, SearchScope},
    schema::decode,
    view::DurableView,
};
use serde::de::DeserializeOwned;
#[cfg(unix)]
use siphon_db::ScopeSnapshot;
use siphon_db::{GcsParams, KeyRange, NodeCache, ScopeConfig, ScopeReader};
use siphon_store::{DeviceId, DeviceRoster, EncryptedChunkAccess, PersonalMembership, ScopeId};
#[cfg(unix)]
use siphon_store::{StoreError, WatermarkTracker};
use siphon_tokio::TokioPackReader;
#[cfg(unix)]
use std::ops::Bound::Included;
use std::{
    collections::BTreeMap,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
};

pub type LocalReader =
    ScopeReader<TokioPackReader, TokioPackReader, ScopeVerifier, PersonalMembership>;

#[cfg(unix)]
#[derive(Default)]
pub(crate) struct ProjectedScope {
    snapshot: Option<ScopeSnapshot>,
    watermark: WatermarkTracker,
}

pub struct ReadProfile {
    store: TokioPackReader,
    identity: Identity,
    directory: PathBuf,
    authority: DeviceId,
    catalog_id: ScopeId,
    cache: Arc<NodeCache>,
}
impl ReadProfile {
    pub async fn open(path: &Path) -> Result<Self> {
        let identity = Identity::load(path)?;
        let membership = Membership::load(path)?;
        let authority = membership.authority_id();
        Ok(Self {
            store: TokioPackReader::open(path.join("pack")).await?,
            identity,
            directory: path.to_owned(),
            authority,
            catalog_id: catalog_scope_id(authority),
            cache: Arc::new(NodeCache::new(16 * 1024 * 1024)),
        })
    }
    pub async fn refresh(&self) -> Result<()> {
        self.store.refresh().await?;
        Ok(())
    }
    pub fn cache(&self) -> &Arc<NodeCache> {
        &self.cache
    }
    pub fn device_id(&self) -> DeviceId {
        self.identity.id()
    }
    pub fn authority_id(&self) -> DeviceId {
        self.authority
    }
    pub fn catalog_id(&self) -> ScopeId {
        self.catalog_id
    }
    pub fn current_rosters(&self) -> Result<Vec<DeviceRoster>> {
        Membership::load(&self.directory)?.current_rosters()
    }
    pub fn roster(&self, id: ScopeId) -> Result<DeviceRoster> {
        Ok(Membership::load(&self.directory)?
            .existing_authority(id, &self.identity)?
            .roster)
    }
    pub fn export_device(&self, device: DeviceId) -> Result<DeviceGrant> {
        Membership::load(&self.directory)?.export(device, self.catalog_id)
    }
    pub fn scope(&self, id: ScopeId) -> Result<LocalReader> {
        let authority =
            Membership::load(&self.directory)?.existing_authority(id, &self.identity)?;
        let mut config = ScopeConfig::new(id);
        config.key_epoch = authority.roster.key_epoch;
        config.auth_ref = Some(authority.roster.id()?);
        Ok(ScopeReader::new(
            EncryptedChunkAccess::new(
                self.store.clone(),
                authority.membership,
                SUITE,
                CODEC,
                PADDING,
            ),
            self.store.clone(),
            authority.verifier,
            config,
            Arc::clone(&self.cache),
        ))
    }
    pub async fn threads(&self) -> Result<Vec<ThreadSummary>> {
        self.catalog_values(THREADS).await
    }
    pub async fn devices(&self) -> Result<Vec<DeviceProfile>> {
        let mut devices = self.catalog_values::<DeviceProfile>(DEVICES).await?;
        let roster = Membership::load(&self.directory)?.current(self.catalog_id)?;
        devices.retain(|device| roster.devices.contains_key(&device.id));
        Ok(devices)
    }
    pub async fn workspaces(&self) -> Result<Vec<WorkspaceSpec>> {
        self.catalog_values(WORKSPACES).await
    }
    pub async fn workspace(&self, id: &str) -> Result<WorkspaceSpec> {
        self.catalog_value(workspace_key(id))
            .await?
            .ok_or_else(|| Error::UnknownWorkspace(id.into()))
    }
    pub async fn secret_names(&self) -> Result<Vec<String>> {
        self.refresh().await?;
        let scope = self.scope(self.catalog_id)?;
        scope
            .range(&scope.snapshot().await?, KeyRange::prefix(SECRETS))
            .await?
            .into_keys()
            .map(|key| {
                str::from_utf8(&key[SECRETS.len()..])
                    .map(str::to_owned)
                    .map_err(|error| io::Error::new(ErrorKind::InvalidData, error).into())
            })
            .collect()
    }
    pub async fn mcp_servers(&self) -> Result<BTreeMap<String, McpConfig>> {
        self.refresh().await?;
        crate::services::read_mcp_servers(&self.scope(self.catalog_id)?).await
    }

    pub async fn preferences(&self) -> Result<Preferences> {
        Ok(self.catalog_value(PREFS.into()).await?.unwrap_or_default())
    }

    pub(crate) async fn skills(&self) -> Result<Vec<octoii_core::memory::MemoryEntry>> {
        let scope = self.scope(octoii_core::memory::memory_scope_id(self.authority_id()))?;
        Ok(crate::memory::entries(&scope)
            .await?
            .into_iter()
            .filter(|entry| entry.scope_tag == "skill")
            .collect())
    }
    pub async fn thread(&self, id: &str) -> Result<ThreadSummary> {
        self.catalog_value(thread_key(id))
            .await?
            .ok_or_else(|| Error::UnknownThread(id.into()))
    }
    pub async fn views(&self, thread: &str) -> Result<Vec<DurableView>> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        let snapshot = scope.snapshot().await?;
        scope
            .range(&snapshot, KeyRange::prefix(b"v/"))
            .await?
            .into_values()
            .map(|bytes| Ok(decode(&bytes)?))
            .collect()
    }
    pub async fn history(&self, thread: &str) -> Result<Vec<(u64, ThreadEvent)>> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        Ok(read_timeline(&scope, &scope.snapshot().await?).await?)
    }
    #[cfg(unix)]
    pub(crate) async fn history_range(
        &self,
        id: ScopeId,
        (first, last): (u64, u64),
    ) -> Result<Vec<(u64, ThreadEvent)>> {
        let count = last
            .checked_sub(first)
            .and_then(|span| span.checked_add(1))
            .ok_or(Error::DaemonProtocol("invalid turn event range"))?;
        self.refresh().await?;
        let scope = self.scope(id)?;
        let range = KeyRange {
            lower: Included(event_key(first)),
            upper: Included(event_key(last)),
        };
        let rows = scope.range(&scope.snapshot().await?, range).await?;
        if rows.len() as u64 != count {
            return Err(Error::DaemonProtocol("missing committed turn events"));
        }
        rows.into_iter()
            .map(|(key, value)| {
                let seq = key
                    .strip_prefix(EVENTS)
                    .and_then(|suffix| suffix.try_into().ok())
                    .map(u64::from_be_bytes)
                    .ok_or(Error::DaemonProtocol("invalid committed event key"))?;
                Ok((seq, decode(&value)?))
            })
            .collect()
    }

    #[cfg(unix)]
    pub(crate) async fn project_scope(
        &self,
        id: ScopeId,
        source: &Source,
        previous: &mut ProjectedScope,
        store: &ReactiveStore,
    ) -> Result<()> {
        let scope = self.scope(id)?;
        let next = scope.snapshot().await?;
        if let Some(head) = next.head() {
            previous.watermark.observe(head)?;
        } else if previous.watermark.watermark(id).is_some() {
            return Err(StoreError::RollbackAttack.into());
        }
        let diffs = match &previous.snapshot {
            Some(old) if old.ref_hash() == next.ref_hash() => return Ok(()),
            Some(old) => scope.diff(old, &next).await?,
            None => initial_diffs(&scope, &next).await?,
        };
        store.durable(source, &diffs)?;
        previous.snapshot = Some(next);
        Ok(())
    }
    pub async fn search(&self, query: &str) -> Result<Vec<ThreadSummary>> {
        self.refresh().await?;
        let scope = self.scope(self.catalog_id)?;
        let index = SearchIndex::load(
            &scope,
            SearchScope::Catalog,
            GcsParams::basic(self.catalog_id.0),
        )
        .await?;
        index
            .search(query)
            .into_iter()
            .filter_map(|key| index.get(key))
            .map(|bytes| Ok(decode(bytes)?))
            .collect()
    }
    pub async fn read_artifact_file(
        &self,
        thread: &str,
        artifact: &str,
        path: &str,
        range: (u64, usize),
        hub: Option<&octoii_edge::EdgeSyncClient>,
    ) -> Result<Bytes> {
        use octoii_core::{schema::artifact_key, view::ArtifactManifest};
        use siphon_db::BlobStore;
        use siphon_store::{MemStore, TieredStore};
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        let snapshot = scope.snapshot().await?;
        let value = scope
            .get(&snapshot, &artifact_key(artifact))
            .await?
            .ok_or_else(|| Error::UnknownArtifact(artifact.into()))?;
        let manifest: ArtifactManifest = decode(value.as_ref())?;
        let file = manifest
            .files
            .get(path)
            .ok_or_else(|| Error::UnknownArtifactFile(path.into()))?;
        let authority =
            Membership::load(&self.directory)?.existing_authority(scope.id(), &self.identity)?;
        let cache = Arc::new(TieredStore::new(
            Arc::new(MemStore::new()),
            self.store.clone(),
        ));
        let credential = octoii_edge::HubCredential::new(
            self.identity.signer.clone(),
            Some(authority.roster.id()?),
            authority.roster.key_epoch,
        );
        let mut last = None;
        for epoch in (0..=authority.roster.key_epoch).rev() {
            let Ok(crypto) = authority.crypto(epoch) else {
                continue;
            };
            let result = match hub {
                Some(hub) => hub
                    .blob_access(scope.id(), &credential, &cache)
                    .await?
                    .read_blob_range(&file.blob, &crypto, range.0, range.1)
                    .await
                    .map_err(|e| match e {
                        octoii_edge::EdgeError::Database(e) => Error::Db(e),
                        e => Error::Sync(e),
                    }),
                None => BlobStore::new(&cache, &crypto)
                    .read_range(&file.blob, range.0, range.1)
                    .await
                    .map_err(Error::from),
            };
            match result {
                Ok(bytes) => return Ok(bytes),
                Err(Error::Db(siphon_db::DbError::Store(
                    siphon_store::StoreError::DecryptionFailed
                    | siphon_store::StoreError::IntegrityMismatch,
                ))) => {
                    last = result.err();
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or(Error::InvalidService(
            "no retained key can read the artifact",
        )))
    }

    async fn catalog_value<T: DeserializeOwned>(&self, key: Bytes) -> Result<Option<T>> {
        self.refresh().await?;
        let scope = self.scope(self.catalog_id)?;
        scope
            .get(&scope.snapshot().await?, &key)
            .await?
            .map(|value| Ok(decode(value.as_ref())?))
            .transpose()
    }

    async fn catalog_values<T: DeserializeOwned>(&self, prefix: &[u8]) -> Result<Vec<T>> {
        self.refresh().await?;
        let scope = self.scope(self.catalog_id)?;
        let snapshot = scope.snapshot().await?;
        scope
            .range(&snapshot, KeyRange::prefix(prefix))
            .await?
            .into_values()
            .map(|bytes: Bytes| Ok(decode(&bytes)?))
            .collect()
    }
}
