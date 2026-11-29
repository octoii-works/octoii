//! Concurrent, authenticated read-only access to a daemon-owned local pack.
#[cfg(unix)]
use crate::profile::{AUTHORITY_FILE, MEMBERSHIP_FILE};
use crate::reactive::{ARTIFACTS, HistoryPage, MessageInput, ReactiveStore, Source, VIEWS};
use crate::{
    Error, Result,
    profile::{CODEC, Identity, PADDING, ProfileMembership, SUITE, ScopeAuthority, ScopeVerifier},
};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use octoii_core::schema::{EVENTS, INBOX, META, STATE, event_key, inbox_key};
use octoii_core::{
    agent::{AgentState, ThreadEvent, WatchRecord, read_timeline},
    catalog::{
        DEVICES, DeviceProfile, McpConfig, PREFS, Preferences, SECRETS, THREADS, ThreadSummary,
        WORKSPACES, WorkspaceSpec, catalog_scope_id, thread_key, workspace_key,
    },
    index::{SearchIndex, SearchScope},
    memory::{MemoryEntry, SKILL_SCOPE_TAG, memory_scope_id},
    schema::decode,
    view::DurableView,
};
use serde::de::DeserializeOwned;
use siphon_db::{Commit, ScopeSnapshot};
use siphon_db::{GcsParams, KeyDiff, KeyRange, NodeCache, ScopeConfig, ScopeReader};
use siphon_store::{
    ChunkKind, ChunkStore, DeviceId, DeviceRoster, EncryptedChunkAccess, PersonalMembership,
    RefHash, RefStore, ScopeId,
};
use siphon_store::{StoreError, WatermarkTracker};
use siphon_tokio::TokioPackReader;
use std::ops::Bound::{Excluded, Included};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
};
#[cfg(unix)]
use std::{fs, os::unix::fs::MetadataExt, sync::Mutex};

pub type LocalReader =
    ScopeReader<TokioPackReader, TokioPackReader, ScopeVerifier, PersonalMembership>;

const HISTORY_TURNS: usize = 48;
const HISTORY_EVENT_BUDGET: u64 = 256;
const HISTORY_READ_BATCH: u64 = 64;

#[derive(Default)]
pub(crate) struct ProjectedScope {
    snapshot: Option<ScopeSnapshot>,
    validation: ProjectionValidation,
    integrated_inbox_proposal: Option<RefHash>,
}

#[derive(Default)]
enum ProjectionValidation {
    #[default]
    Pending,
    Verified,
}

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
    membership: ProfileMembership,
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
            let membership = ProfileMembership::load(directory);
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
        let authority = ProfileMembership::load(directory)?.authority_id();
        Ok(Self {
            directory: directory.to_owned(),
            authority,
            #[cfg(unix)]
            cached: Mutex::new(cached),
        })
    }

    fn read<T>(&self, read: impl FnOnce(&ProfileMembership) -> Result<T>) -> Result<T> {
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
        let membership = &ProfileMembership::load(&self.directory)?;
        if membership.authority_id() != self.authority {
            return Err(Error::InvalidEnrollment(
                "membership belongs to another authority",
            ));
        }
        read(membership)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThreadWatches {
    pub thread: ThreadSummary,
    pub watches: Vec<WatchRecord>,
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
        Self::open_with_cache(path, Arc::new(NodeCache::new(16 * 1024 * 1024))).await
    }

    pub(crate) async fn open_with_cache(path: &Path, cache: Arc<NodeCache>) -> Result<Self> {
        let identity = Identity::load(path)?;
        let membership = ReadMembership::open(path)?;
        let catalog_id = catalog_scope_id(membership.authority);
        Ok(Self {
            store: TokioPackReader::open(path.join("pack")).await?,
            identity,
            membership,
            catalog_id,
            cache,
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
        self.membership.read(ProfileMembership::current_rosters)
    }
    pub fn roster(&self, id: ScopeId) -> Result<DeviceRoster> {
        Ok(self.scope_authority(id)?.roster)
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
    pub async fn watched_threads(&self) -> Result<Vec<ThreadWatches>> {
        let mut threads: Vec<_> = stream::iter(self.threads().await?)
            .map(|thread| async move {
                let scope = match self.scope(thread.scope_id) {
                    Ok(scope) => scope,
                    Err(Error::MissingScopeRoster | Error::DeviceNotAuthorized) => return Ok(None),
                    Err(error) => return Err(error),
                };
                let Some(bytes) = scope.get(&scope.snapshot().await?, STATE).await? else {
                    return Ok(None);
                };
                let state: AgentState = decode(bytes.as_ref())?;
                Ok((!state.active_watches.is_empty()).then(|| ThreadWatches {
                    thread,
                    watches: state.active_watches.into_values().collect(),
                }))
            })
            .buffer_unordered(8)
            .try_filter_map(|thread| async { Ok(thread) })
            .try_collect()
            .await?;
        threads.sort_unstable_by(|left, right| {
            left.thread
                .title
                .cmp(&right.thread.title)
                .then(left.thread.id.cmp(&right.thread.id))
        });
        Ok(threads)
    }

    pub async fn devices(&self) -> Result<Vec<DeviceProfile>> {
        let mut devices = self.catalog_values::<DeviceProfile>(DEVICES).await?;
        let paired = self.paired_device_ids()?;
        devices.retain(|device| paired.contains(&device.id));
        Ok(devices)
    }

    pub(crate) fn paired_device_ids(&self) -> Result<BTreeSet<DeviceId>> {
        Ok(self
            .membership
            .read(|membership| membership.current(self.catalog_id))?
            .devices
            .into_keys()
            .collect())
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
        crate::records::read_mcp_servers(&self.scope(self.catalog_id)?).await
    }

    pub async fn preferences(&self) -> Result<Preferences> {
        Ok(self.catalog_value(PREFS.into()).await?.unwrap_or_default())
    }

    pub(crate) async fn skills(&self) -> Result<Vec<MemoryEntry>> {
        let scope = self.scope(memory_scope_id(self.authority_id()))?;
        Ok(crate::records::memory_entries(&scope)
            .await?
            .into_iter()
            .filter(|entry| entry.scope_tag == SKILL_SCOPE_TAG)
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
            .range(&snapshot, KeyRange::prefix(VIEWS))
            .await?
            .into_values()
            .map(|bytes| Ok(decode(&bytes)?))
            .collect()
    }
    pub async fn history(&self, thread: &str) -> Result<Vec<(u64, ThreadEvent)>> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        Ok(read_timeline(&scope, &scope.snapshot().await?).await?)
    }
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

    pub(crate) async fn project_scope(
        &self,
        id: ScopeId,
        source: &Source,
        previous: &mut ProjectedScope,
        watermarks: &mut WatermarkTracker,
        store: &ReactiveStore,
    ) -> Result<()> {
        previous.invalidate();
        let scope = self.scope(id)?;
        let next = scope.snapshot().await?;
        if let Some(head) = next.head() {
            watermarks.observe(head)?;
        } else if watermarks.watermark(id).is_some() {
            return Err(StoreError::RollbackAttack.into());
        }
        let mut history = None;
        let diffs = match (&previous.snapshot, source) {
            (Some(old), _) if old.ref_hash() == next.ref_hash() => Vec::new(),
            (Some(old), Source::Thread(thread))
                if old.crypto().cache_domain() != next.crypto().cache_domain() =>
            {
                // Siphon's cross-epoch diff scans the entire scope. Read only
                // the projected records and already-loaded event keys.
                let first = store
                    .snapshot()
                    .threads
                    .get(thread)
                    .ok_or(Error::Projection("bound thread projection is unavailable"))?
                    .history_before
                    .unwrap_or(0);
                let before = loaded_thread_rows(&scope, old, first).await?;
                let after = loaded_thread_rows(&scope, &next, first).await?;
                row_diffs(before, after)
            }
            (Some(old), _) => scope.diff(old, &next).await?,
            (None, Source::Catalog) => row_diffs(
                BTreeMap::new(),
                scope.range(&next, KeyRange::default()).await?,
            ),
            (None, Source::Thread(_)) => {
                let rows = thread_rows(&scope, &next).await?;
                let end = rows
                    .get(STATE)
                    .map(|value| decode::<AgentState>(value))
                    .transpose()?
                    .map_or(0, |state| state.next_seq);
                history = Some(history_page(&scope, &next, end).await?);
                row_diffs(BTreeMap::new(), rows)
            }
        };
        let mut integrated = previous.integrated_inbox_proposal;
        let proposals = match source {
            Source::Catalog => None,
            Source::Thread(_) => Some(
                self.proposed_message_inputs(&scope, &next, &mut integrated)
                    .await?,
            ),
        };
        store.project_durable(source, &diffs, proposals, history)?;
        previous.snapshot = Some(next);
        previous.integrated_inbox_proposal = integrated;
        previous.validation = ProjectionValidation::Verified;
        Ok(())
    }

    pub(crate) async fn older_history(
        &self,
        id: ScopeId,
        projected: &ProjectedScope,
        before: u64,
    ) -> Result<HistoryPage> {
        let snapshot = projected
            .snapshot
            .as_ref()
            .filter(|_| projected.is_verified())
            .ok_or(Error::Projection("thread snapshot is unavailable"))?;
        history_page(&self.scope(id)?, snapshot, before).await
    }

    async fn proposed_message_inputs(
        &self,
        scope: &LocalReader,
        canonical: &ScopeSnapshot,
        integrated: &mut Option<RefHash>,
    ) -> Result<BTreeMap<Bytes, MessageInput>> {
        let device = self.device_id();
        let Some(head) = scope.refs().get_branch_ref(scope.id(), device).await? else {
            return Ok(BTreeMap::new());
        };
        let hash = head.hash()?;
        if *integrated == Some(hash) {
            return Ok(BTreeMap::new());
        }
        let proposal = scope.snapshot_non_fenced(device).await?;
        if !proposal.head().is_some_and(|head| head.is_detached()) {
            *integrated = Some(hash);
            return Ok(BTreeMap::new());
        }
        let base = scope
            .lowest_common_ancestor(canonical, &proposal)
            .await?
            .ok_or(Error::Projection("inbox proposal has no common base"))?;
        // Detached writes retain their base's key epoch. Only inbox keys newer than
        // the base belong to the proposal. Inherited rows may already be consumed.
        let raw = scope
            .chunks()
            .get_batch(&[base.id])
            .await?
            .pop()
            .flatten()
            .ok_or(StoreError::MissingChunk(base.id))?;
        let base = Commit::decode(&proposal.crypto().open(ChunkKind::Commit, &base, &raw)?)?;
        let mut range = KeyRange::prefix(INBOX);
        range.lower = Excluded(inbox_key(base.hlc, DeviceId([u8::MAX; 32])));
        let mut inputs = BTreeMap::new();
        for (key, bytes) in scope.range(&proposal, range).await? {
            if let Some(input) = MessageInput::from_inbox(decode(&bytes)?) {
                inputs.insert(key, input);
            }
        }
        Ok(inputs)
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
    ) -> Result<Bytes> {
        use octoii_core::{schema::artifact_key, view::ArtifactManifest};
        use siphon_db::BlobStore;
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
        let mut last = None;
        for epoch in (0..=authority.roster.key_epoch).rev() {
            let Ok(crypto) = authority.crypto(epoch) else {
                continue;
            };
            let result = BlobStore::new(&self.store, &crypto)
                .read_range(&file.blob, range.0, range.1)
                .await
                .map_err(Error::from);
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

async fn thread_rows(
    scope: &LocalReader,
    snapshot: &ScopeSnapshot,
) -> Result<BTreeMap<Bytes, Bytes>> {
    let mut rows = BTreeMap::new();
    for key in [META, STATE] {
        if let Some(value) = scope.get(snapshot, key).await? {
            rows.insert(
                Bytes::from_static(key),
                Bytes::copy_from_slice(value.as_ref()),
            );
        }
    }
    for prefix in [INBOX, VIEWS, ARTIFACTS] {
        rows.extend(scope.range(snapshot, KeyRange::prefix(prefix)).await?);
    }
    Ok(rows)
}

async fn loaded_thread_rows(
    scope: &LocalReader,
    snapshot: &ScopeSnapshot,
    first: u64,
) -> Result<BTreeMap<Bytes, Bytes>> {
    let mut rows = thread_rows(scope, snapshot).await?;
    let mut events = KeyRange::prefix(EVENTS);
    events.lower = Included(event_key(first));
    rows.extend(scope.range(snapshot, events).await?);
    Ok(rows)
}

fn row_diffs(mut before: BTreeMap<Bytes, Bytes>, after: BTreeMap<Bytes, Bytes>) -> Vec<KeyDiff> {
    let mut diffs = Vec::new();
    for (key, value) in after {
        if before.remove(&key).as_ref() != Some(&value) {
            diffs.push(KeyDiff::Put { key, value });
        }
    }
    diffs.extend(before.into_keys().map(|key| KeyDiff::Delete { key }));
    diffs
}

async fn history_page(
    scope: &LocalReader,
    snapshot: &ScopeSnapshot,
    mut before: u64,
) -> Result<HistoryPage> {
    // Ordered numeric event keys let every page seek directly into a fixed span.
    let first = before.saturating_sub(HISTORY_EVENT_BUDGET);
    let mut events = BTreeMap::new();
    let mut turns = 0;
    'page: while before > first {
        let batch_start = before.saturating_sub(HISTORY_READ_BATCH).max(first);
        let range = KeyRange {
            lower: Included(event_key(batch_start)),
            upper: Excluded(event_key(before)),
        };
        let rows = scope.range(snapshot, range).await?;
        before = batch_start;
        for (key, value) in rows.into_iter().rev() {
            let seq = key
                .strip_prefix(EVENTS)
                .and_then(|suffix| suffix.try_into().ok())
                .map(u64::from_be_bytes)
                .ok_or(Error::Projection("invalid history event key"))?;
            let event = decode(&value)?;
            if matches!(event, ThreadEvent::UserMessage { .. }) {
                turns += 1;
            }
            events.insert(seq, Arc::new(event));
            if turns == HISTORY_TURNS {
                before = seq;
                break 'page;
            }
        }
    }
    Ok(HistoryPage {
        before: (before > 0).then_some(before),
        events,
    })
}
