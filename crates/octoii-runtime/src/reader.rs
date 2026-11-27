//! Concurrent, authenticated read-only access to a daemon-owned local pack.
#[cfg(unix)]
use crate::membership::{AUTHORITY_FILE, MEMBERSHIP_FILE};
#[cfg(unix)]
use crate::reactive::{ReactiveStore, Source, initial_diffs};
use crate::{
    DeviceGrant, Error, Result, ScopeAuthority, ScopeVerifier,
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
use std::{
    collections::BTreeMap,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
};
#[cfg(unix)]
use std::{fs, ops::Bound::Included, os::unix::fs::MetadataExt, sync::Mutex};

pub type LocalReader =
    ScopeReader<TokioPackReader, TokioPackReader, ScopeVerifier, PersonalMembership>;

#[cfg(unix)]
#[derive(Default)]
pub(crate) struct ProjectedScope {
    snapshot: Option<ScopeSnapshot>,
    watermark: WatermarkTracker,
    validation: ProjectionValidation,
}

#[cfg(unix)]
#[derive(Default)]
enum ProjectionValidation {
    #[default]
    Pending,
    Verified,
}

#[cfg(unix)]
impl ProjectedScope {
    pub(crate) fn invalidate(&mut self) {
        self.validation = ProjectionValidation::Pending;
    }

    pub(crate) fn is_verified(&self) -> bool {
        matches!(self.validation, ProjectionValidation::Verified)
    }
}

struct ReadMembership {
    directory: PathBuf,
    authority: DeviceId,
    #[cfg(unix)]
    cached: Mutex<CachedMembership>,
}

#[cfg(unix)]
struct CachedMembership {
    files: MembershipFiles,
    membership: Membership,
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct MembershipFiles {
    membership: FileStamp,
    authority: Option<FileStamp>,
}

#[cfg(unix)]
impl MembershipFiles {
    fn read(directory: &Path) -> Result<Self> {
        let membership =
            FileStamp::read(&directory.join(MEMBERSHIP_FILE))?.ok_or(Error::Uninitialized)?;
        let authority = FileStamp::read(&directory.join(AUTHORITY_FILE))?;
        Ok(Self {
            membership,
            authority,
        })
    }
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl FileStamp {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let info = match fs::metadata(path) {
            Ok(info) => info,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(Self {
            device: info.dev(),
            inode: info.ino(),
            len: info.len(),
            modified: (info.mtime(), info.mtime_nsec()),
            changed: (info.ctime(), info.ctime_nsec()),
        }))
    }
}

#[cfg(unix)]
impl CachedMembership {
    fn load(directory: &Path, mut files: MembershipFiles) -> Result<Self> {
        loop {
            // The writer replaces the file atomically. Only cache a read bracketed
            // by the same file identities so it cannot be keyed to another version.
            let membership = Membership::load(directory);
            let current = MembershipFiles::read(directory)?;
            if files == current {
                return Ok(Self {
                    files,
                    membership: membership?,
                });
            }
            files = current;
        }
    }
}

impl ReadMembership {
    fn open(directory: &Path) -> Result<Self> {
        #[cfg(unix)]
        let cached = CachedMembership::load(directory, MembershipFiles::read(directory)?)?;
        #[cfg(unix)]
        let authority = cached.membership.authority_id();
        #[cfg(not(unix))]
        let authority = Membership::load(directory)?.authority_id();
        Ok(Self {
            directory: directory.to_owned(),
            authority,
            #[cfg(unix)]
            cached: Mutex::new(cached),
        })
    }

    fn read<T>(&self, read: impl FnOnce(&Membership) -> Result<T>) -> Result<T> {
        #[cfg(unix)]
        let mut cached = self.cached.lock().expect("read profile membership lock");
        #[cfg(unix)]
        let membership = {
            let files = MembershipFiles::read(&self.directory)?;
            if cached.files != files {
                *cached = CachedMembership::load(&self.directory, files)?;
            }
            &cached.membership
        };
        #[cfg(not(unix))]
        let membership = &Membership::load(&self.directory)?;
        if membership.authority_id() != self.authority {
            return Err(Error::InvalidEnrollment(
                "membership belongs to another authority",
            ));
        }
        read(membership)
    }
}

pub struct ReadProfile {
    store: TokioPackReader,
    identity: Identity,
    membership: ReadMembership,
    catalog_id: ScopeId,
    cache: Arc<NodeCache>,
}
impl ReadProfile {
    pub async fn open(path: &Path) -> Result<Self> {
        let identity = Identity::load(path)?;
        let membership = ReadMembership::open(path)?;
        let catalog_id = catalog_scope_id(membership.authority);
        Ok(Self {
            store: TokioPackReader::open(path.join("pack")).await?,
            identity,
            membership,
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
    pub fn device_id(&self) -> DeviceId {
        self.identity.id()
    }
    pub fn authority_id(&self) -> DeviceId {
        self.membership.authority
    }
    pub fn catalog_id(&self) -> ScopeId {
        self.catalog_id
    }
    pub fn current_rosters(&self) -> Result<Vec<DeviceRoster>> {
        self.membership.read(Membership::current_rosters)
    }
    pub fn roster(&self, id: ScopeId) -> Result<DeviceRoster> {
        Ok(self.scope_authority(id)?.roster)
    }
    pub fn export_device(&self, device: DeviceId) -> Result<DeviceGrant> {
        self.membership
            .read(|membership| membership.export(device, self.catalog_id))
    }
    fn scope_authority(&self, id: ScopeId) -> Result<ScopeAuthority> {
        self.membership
            .read(|membership| membership.existing_authority(id, &self.identity))
    }
    pub fn scope(&self, id: ScopeId) -> Result<LocalReader> {
        let authority = self.scope_authority(id)?;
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
        let roster = self
            .membership
            .read(|membership| membership.current(self.catalog_id))?;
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
        previous.invalidate();
        let scope = self.scope(id)?;
        let next = scope.snapshot().await?;
        if let Some(head) = next.head() {
            previous.watermark.observe(head)?;
        } else if previous.watermark.watermark(id).is_some() {
            return Err(StoreError::RollbackAttack.into());
        }
        let diffs = match &previous.snapshot {
            Some(old) if old.ref_hash() == next.ref_hash() => None,
            Some(old) => Some(scope.diff(old, &next).await?),
            None => Some(initial_diffs(&scope, &next).await?),
        };
        if let Some(diffs) = diffs {
            store.durable(source, &diffs)?;
        }
        previous.snapshot = Some(next);
        previous.validation = ProjectionValidation::Verified;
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
        let authority = self.scope_authority(scope.id())?;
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::LocalProfile;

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
        assert!(matches!(reader.roster(catalog), Err(Error::Json(_))));
    }
}
