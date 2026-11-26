//! Concurrent, authenticated read-only access to a daemon-owned local pack.
use crate::{
    Error, Result, ScopeVerifier,
    membership::{CODEC, Identity, Membership, PADDING, SUITE},
};
use bytes::Bytes;
use octoii_core::{
    agent::{ThreadEvent, read_timeline},
    catalog::{
        DEVICES, DeviceProfile, McpConfig, THREADS, ThreadSummary, catalog_scope_id, thread_key,
    },
    index::{SearchIndex, SearchScope},
    schema::decode,
    view::DurableView,
};
use serde::de::DeserializeOwned;
use siphon_db::{GcsParams, KeyRange, NodeCache, ScopeConfig, ScopeReader};
use siphon_store::{EncryptedChunkAccess, PersonalMembership, ScopeId};
use siphon_tokio::TokioPackReader;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

pub type LocalReader =
    ScopeReader<TokioPackReader, TokioPackReader, ScopeVerifier, PersonalMembership>;
pub struct ReadProfile {
    store: TokioPackReader,
    identity: Identity,
    directory: PathBuf,
    catalog_id: ScopeId,
    cache: Arc<NodeCache>,
}
impl ReadProfile {
    pub async fn open(path: &Path) -> Result<Self> {
        let identity = Identity::load(path)?;
        let membership = Membership::load(path)?;
        let catalog_id = catalog_scope_id(membership.authority_id());
        Ok(Self {
            store: TokioPackReader::open(path.join("pack")).await?,
            identity,
            directory: path.to_owned(),
            catalog_id,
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
        self.catalog_values(DEVICES).await
    }
    pub async fn mcp_servers(&self) -> Result<BTreeMap<String, McpConfig>> {
        self.refresh().await?;
        crate::services::read_mcp_servers(&self.scope(self.catalog_id)?).await
    }
    pub async fn thread(&self, id: &str) -> Result<ThreadSummary> {
        self.refresh().await?;
        let scope = self.scope(self.catalog_id)?;
        let snapshot = scope.snapshot().await?;
        scope
            .get(&snapshot, &thread_key(id))
            .await?
            .map(|value| decode(value.as_ref()))
            .transpose()?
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
