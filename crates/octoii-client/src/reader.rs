//! Concurrent, authenticated read-only access to a daemon-owned local pack.
#[cfg(unix)]
use crate::profile::{AUTHORITY_FILE, MEMBERSHIP_FILE};
use crate::reactive::{ARTIFACTS, HistoryPage, MessageInput, ReactiveStore, Source, VIEWS};
use crate::{
    Error, Result,
    profile::{Identity, ProfileMembership, ScopeAuthority, ScopeVerifier},
};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use octoii_core::schema::{INBOX, META, STATE, event_key};
use octoii_core::{
    agent::{AgentState, ThreadEvent, WatchRecord, read_timeline},
    catalog::{
        DEVICES, DeviceProfile, McpConfig, PREFS, Preferences, THREADS, ThreadSummary, WORKSPACES,
        WorkspaceSpec, catalog_scope_id, thread_key, workspace_key,
    },
    index::{SearchIndex, SearchScope},
    memory::{MemoryEntry, SKILL_SCOPE_TAG, memory_scope_id},
    schema::decode,
    secrets::{SECRETS, secrets_scope_id},
    view::DurableView,
};
use serde::de::DeserializeOwned;
use siphon_db::{GcsParams, KeyDiff, KeyRange, NodeCache, ScopeReader, ScopeSnapshot};
use siphon_durable::{DurableReader, ReadScopeCx};
use siphon_store::{
    DeviceId, DeviceRoster, E2eeError, PersonalMembership, RefHash, RefStore, ScopeId,
};
use siphon_store::{StoreError, WatermarkTracker};
use siphon_tokio::TokioPackReader;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};
#[cfg(unix)]
use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    sync::Mutex,
};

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
    pub(crate) fn secrets_id(&self) -> ScopeId {
        secrets_scope_id(self.authority_id())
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
        self.scope_authority(id)?.into_reader(
            self.store.clone(),
            self.store.clone(),
            Arc::clone(&self.cache),
        )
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
        crate::records::read_secret_names(&self.scope(self.secrets_id())?).await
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

    pub async fn thread_checkpoints(&self, thread: &str) -> Result<Vec<u64>> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        let snapshot = scope.snapshot().await?;
        let mut turns: Vec<_> = ReadScopeCx::at(&scope, &snapshot)
            .checkpoints()
            .filter_map(octoii_core::agent::retained_turn_id)
            .collect();
        turns.sort_unstable();
        Ok(turns)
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
        let snapshot = scope.snapshot().await?;
        let rows = ReadScopeCx::at(&scope, &snapshot)
            .read_events_range(first..=last)
            .await?;
        if rows.len() as u64 != count {
            return Err(Error::DaemonProtocol("missing committed turn events"));
        }
        rows.into_iter()
            .map(|(seq, value)| Ok((seq, decode(&value)?)))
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
            watermarks.observe(head).map_err(StoreError::from)?;
        } else if watermarks.watermark(id).is_some() {
            return Err(StoreError::RollbackAttack.into());
        }
        let mut history = None;
        let diffs = match (&previous.snapshot, source) {
            (Some(old), _) if old.ref_hash() == next.ref_hash() => Vec::new(),
            (Some(old), Source::Thread(thread))
                if old.head().map(|head| head.key_epoch)
                    != next.head().map(|head| head.key_epoch) =>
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
            (None, Source::Secrets) => row_diffs(
                BTreeMap::new(),
                scope.range(&next, KeyRange::prefix(SECRETS)).await?,
            ),
            (None, Source::Thread(_)) => {
                let read = ReadScopeCx::at(&scope, &next);
                let rows = thread_rows(&read).await?;
                history = Some(history_page(&read, read.event_cursor().await?).await?);
                row_diffs(BTreeMap::new(), rows)
            }
        };
        let mut integrated = previous.integrated_inbox_proposal;
        let proposals = match source {
            Source::Catalog | Source::Secrets => None,
            Source::Thread(_) => Some(
                self.proposed_message_inputs(&scope, &mut integrated)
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
        let scope = self.scope(id)?;
        history_page(&ReadScopeCx::at(&scope, snapshot), before.saturating_sub(1)).await
    }

    async fn proposed_message_inputs(
        &self,
        scope: &LocalReader,
        integrated: &mut Option<RefHash>,
    ) -> Result<BTreeMap<Bytes, MessageInput>> {
        let device = self.device_id();
        let Some(head) = scope.refs().get_branch_ref(scope.id(), device).await? else {
            return Ok(BTreeMap::new());
        };
        let hash = head.hash().map_err(StoreError::from)?;
        if *integrated == Some(hash) {
            return Ok(BTreeMap::new());
        }
        let proposal = scope.snapshot_non_fenced(device).await?;
        if !proposal.head().is_some_and(|head| head.is_detached()) {
            *integrated = Some(hash);
            return Ok(BTreeMap::new());
        }
        ReadScopeCx::at(scope, &proposal)
            .read_detached_inbox()
            .await?
            .into_iter()
            .filter_map(|signal| MessageInput::from_detached_signal(signal).transpose())
            .collect()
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
                    StoreError::E2ee(
                        E2eeError::DecryptionFailed | E2eeError::KeyCommitmentMismatch,
                    )
                    | StoreError::IntegrityMismatch,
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

async fn thread_rows(read: &ReadScopeCx<'_, impl DurableReader>) -> Result<BTreeMap<Bytes, Bytes>> {
    let mut rows = BTreeMap::new();
    for key in [META, STATE] {
        if let Some(value) = read.get(key).await? {
            rows.insert(
                Bytes::from_static(key),
                Bytes::copy_from_slice(value.as_ref()),
            );
        }
    }
    for prefix in [INBOX, VIEWS, ARTIFACTS] {
        rows.extend(read.range(KeyRange::prefix(prefix)).await?);
    }
    Ok(rows)
}

async fn loaded_thread_rows(
    scope: &LocalReader,
    snapshot: &ScopeSnapshot,
    first: u64,
) -> Result<BTreeMap<Bytes, Bytes>> {
    let read = ReadScopeCx::at(scope, snapshot);
    let mut rows = thread_rows(&read).await?;
    rows.extend(
        read.read_events_since(first.saturating_sub(1))
            .await?
            .into_iter()
            .map(|(seq, value)| (event_key(seq), value)),
    );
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
    read: &ReadScopeCx<'_, impl DurableReader>,
    mut end: u64,
) -> Result<HistoryPage> {
    // Durable cursors start at one. Every page seeks into an inclusive bounded span.
    let mut first = end.saturating_sub(HISTORY_EVENT_BUDGET - 1).max(1);
    let mut events = BTreeMap::new();
    let mut turns = 0;
    'page: while end >= first {
        let batch_start = end.saturating_sub(HISTORY_READ_BATCH - 1).max(first);
        let rows = read.read_events_range(batch_start..=end).await?;
        end = batch_start - 1;
        for (seq, value) in rows.into_iter().rev() {
            let event = decode(&value)?;
            if matches!(event, ThreadEvent::UserMessage { .. }) {
                turns += 1;
            }
            events.insert(seq, Arc::new(event));
            if turns == HISTORY_TURNS {
                first = seq;
                break 'page;
            }
        }
    }
    Ok(HistoryPage {
        before: (first > 1).then_some(first),
        events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use octoii_core::{agent::UserMessage, schema::encode};
    use siphon_db::{InlineWorkPool, Scope, ScopeConfig};
    use siphon_durable::{TurnCommit, claim_and_commit_turn};
    use siphon_store::{
        CipherSuite, Codec, EncryptedChunkAccess, MemStore, Padding, Permission, ScopeKey,
        StaticMembership,
    };
    use std::num::NonZeroU64;

    #[tokio::test]
    async fn history_pages_cap_event_reads_and_finish_at_cursor_one() {
        let scope_id = ScopeId([3; 16]);
        let signer = SigningKey::from_bytes(&[5; 32]);
        let device = DeviceId(signer.verifying_key().to_bytes());
        let mut membership = StaticMembership::new();
        membership.insert_scope_key(scope_id, 0, ScopeKey([7; 32]));
        membership.set_permissions(
            scope_id,
            device,
            [Permission::Write, Permission::AcquireLease],
        );
        let membership = Arc::new(membership);
        let chunks = Arc::new(MemStore::new());
        let reader = ScopeReader::new(
            EncryptedChunkAccess::new(
                Arc::clone(&chunks),
                Arc::clone(&membership),
                CipherSuite::XChaCha20Poly1305,
                Codec::None,
                Padding::None,
            ),
            chunks,
            membership,
            ScopeConfig::new(scope_id),
            Arc::new(NodeCache::new(32 * 1024)),
        );
        let scope = Scope::new(reader, signer, InlineWorkPool);
        let message = encode(&ThreadEvent::from(UserMessage {
            parts: Vec::new(),
            active_view: None,
            sender_device: device,
        }))
        .unwrap();
        let tool_event = encode(&ThreadEvent::ThreadSignal(serde_json::Value::Null)).unwrap();
        let end = HISTORY_TURNS as u64 + HISTORY_EVENT_BUDGET;
        let mut event_appends = vec![message; HISTORY_TURNS];
        event_appends.extend(vec![tool_event; HISTORY_EVENT_BUDGET as usize]);
        claim_and_commit_turn(
            &scope,
            scope.begin().await.unwrap(),
            1,
            NonZeroU64::MIN,
            TurnCommit {
                event_appends,
                ..TurnCommit::default()
            },
        )
        .await
        .unwrap();

        let snapshot = scope.reader().snapshot().await.unwrap();
        let read = ReadScopeCx::at(scope.reader(), &snapshot);
        assert_eq!(read.event_cursor().await.unwrap(), end);
        let page = history_page(&read, end).await.unwrap();
        let before = page.before.unwrap();
        assert_eq!(before, HISTORY_TURNS as u64 + 1);
        assert_eq!(page.events.len(), HISTORY_EVENT_BUDGET as usize);
        assert_eq!(page.events.first_key_value().unwrap().0, &before);
        assert_eq!(page.events.last_key_value().unwrap().0, &end);

        let oldest = history_page(&read, before - 1).await.unwrap();
        assert_eq!(oldest.before, None);
        assert_eq!(oldest.events.len(), HISTORY_TURNS);
        assert_eq!(oldest.events.first_key_value().unwrap().0, &1);
    }
}
