//! Concurrent, authenticated read-only access to a daemon-owned local pack.
#[cfg(unix)]
use crate::profile::MEMBERSHIP_FILE;
use crate::reactive::{
    ARTIFACTS, EventHistory, HISTORY_EVENT_BUDGET, HISTORY_HIGH_WATER, HistoricalWindow,
    HistoryPage, HistoryReset, MessageInput, ReactiveStore, Source, ThreadProjection, VIEWS,
    bookmark_bounds, catalog_key, event_sequence, thread_key_is_projected,
};
use crate::{
    Error, Result,
    profile::{Identity, ProfileMembership, ScopeAuthority, ScopeVerifier},
};
use bytes::Bytes;
use futures_util::{FutureExt, StreamExt, TryStreamExt, stream};
use octoii_core::{
    advisory::ADVISORIES,
    agent::{AgentState, ThreadEvent, WatchRecord, read_timeline},
    catalog::{
        DEVICES, DeviceProfile, HARNESS_INSTANCES, MCP, McpConfig, PREFS, Preferences, THREADS,
        ThreadSummary, WORKSPACES, WorkspaceSpec, catalog_scope_id, thread_key, workspace_key,
    },
    index::{SearchIndex, SearchScope},
    memory::{MemoryEntry, SKILL_SCOPE_TAG, memory_scope_id},
    schema::{HANDOFF, INBOX, META, PROVIDER_HANDLE_CHAIN, STATE, decode},
    secrets::{SECRET_NAMES, secrets_scope_id},
    view::DurableView,
};
use serde::de::DeserializeOwned;
use siphon_db::{
    DbError, GcsParams, KeyChange, KeyDiff, KeyRange, NodeCache, ScopeConfig, ScopeReader,
    ScopeSnapshot, WatchUpdate,
};
use siphon_durable::{DurableReader, EVENT_ARCHIVE_PREFIX, ReadScopeCx};
use siphon_store::{
    DeviceId, DeviceRoster, E2eeError, PersonalMembership, RefHash, RefStore, RefWatch,
    RefWatchUpdate, ScopeId, StoreError, WatchFilter,
};
use siphon_tokio::TokioPackReader;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};
#[cfg(unix)]
use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    sync::Mutex,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

pub type LocalReader =
    ScopeReader<TokioPackReader, TokioPackReader, ScopeVerifier, PersonalMembership>;

const HISTORY_TURNS: usize = 48;
const HISTORY_READ_BATCH: u64 = 64;

// Readers can be replaced on roster rotation and evicted for cold threads.
// Retain only the last applied canonical revision across those lifetimes.
#[derive(Clone, Copy)]
pub(crate) struct CanonicalWatermark {
    position: (u64, u64),
    key_epoch: u32,
    hash: RefHash,
}

impl CanonicalWatermark {
    fn from_snapshot(snapshot: &ScopeSnapshot) -> Option<Self> {
        let head = snapshot.head()?;
        Some(Self {
            position: (head.epoch, head.seq),
            key_epoch: head.key_epoch,
            hash: snapshot.ref_hash().expect("verified head has a hash"),
        })
    }

    fn check_next(self, next: Option<Self>) -> Result<()> {
        if next.is_none_or(|next| {
            next.position < self.position
                || next.key_epoch < self.key_epoch
                || (next.position == self.position && next.hash != self.hash)
        }) {
            return Err(StoreError::RollbackAttack.into());
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct ProjectedScope {
    snapshot: Option<Arc<ScopeSnapshot>>,
    watch: Option<ScopeSubscription>,
    integrated_inbox_proposal: Option<RefHash>,
    catalog_receipts: BTreeMap<Bytes, CatalogReceipt>,
}

struct CatalogReceipt {
    position: (u64, u64),
    value: Bytes,
}

struct ScopeSubscription {
    subscription: Rc<()>,
    task: JoinHandle<()>,
}

impl Drop for ScopeSubscription {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) struct ScopeNotice {
    pub(crate) id: ScopeId,
    pub(crate) subscription: Rc<()>,
    pub(crate) update: Result<ScopeUpdate>,
}

pub(crate) enum ScopeUpdate {
    Changes(Arc<ScopeSnapshot>, Vec<KeyChange>),
    Reset(Arc<ScopeSnapshot>),
}

impl ScopeUpdate {
    fn snapshot(&self) -> &Arc<ScopeSnapshot> {
        match self {
            Self::Changes(snapshot, _) | Self::Reset(snapshot) => snapshot,
        }
    }
}

impl ProjectedScope {
    pub(crate) fn invalidate(&mut self) {
        self.watch = None;
    }

    pub(crate) fn is_verified(&self) -> bool {
        self.watch.is_some()
    }

    pub(crate) fn accepts(&self, subscription: &Rc<()>) -> bool {
        self.watch
            .as_ref()
            .is_some_and(|watch| Rc::ptr_eq(&watch.subscription, subscription))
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
}

#[cfg(unix)]
impl MembershipFiles {
    fn read(directory: &Path) -> Result<Self> {
        let membership =
            FileStamp::read(&directory.join(MEMBERSHIP_FILE))?.ok_or(Error::Uninitialized)?;
        Ok(Self { membership })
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
            let membership = ProfileMembership::load_reader(directory);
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
        let authority = ProfileMembership::load_reader(directory)?.authority_id();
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
        let membership = &ProfileMembership::load_reader(&self.directory)?;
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
        let budget_mib = if cfg!(any(target_os = "ios", target_os = "android")) {
            16
        } else if cfg!(target_os = "linux") {
            128
        } else {
            32
        };
        Self::open_with_cache(path, Arc::new(NodeCache::new(budget_mib * 1024 * 1024))).await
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
            ScopeConfig::new(id),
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

    pub(crate) async fn read_catalog_thread(
        &self,
        id: &str,
        projected: &mut ProjectedScope,
        store: &ReactiveStore,
    ) -> Result<ThreadSummary> {
        self.refresh().await?;
        let scope = self.scope(self.catalog_id)?;
        let snapshot = canonical_snapshot(&scope, projected.snapshot.as_deref()).await?;
        let key = thread_key(id);
        let value = scope
            .get(&snapshot, &key)
            .await?
            .ok_or_else(|| Error::UnknownThread(id.into()))?;
        let summary = decode(value.as_ref())?;
        if !store.snapshot().catalog.threads.contains_key(id) {
            let head = snapshot
                .head()
                .ok_or(Error::Projection("catalog head is missing"))?;
            let value = Bytes::copy_from_slice(value.as_ref());
            store.durable(
                &Source::Catalog,
                &[KeyDiff::Put {
                    key: key.clone(),
                    value: value.clone(),
                }],
            )?;
            projected.catalog_receipts.insert(
                key,
                CatalogReceipt {
                    position: (head.epoch, head.seq),
                    value,
                },
            );
        }
        Ok(summary)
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
            .filter(|_| first != 0)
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

    pub(crate) async fn subscribe_scope(
        &self,
        id: ScopeId,
        source: &Source,
        projected: &mut ProjectedScope,
        notices: &mpsc::Sender<ScopeNotice>,
        watermarks: &mut BTreeMap<ScopeId, CanonicalWatermark>,
        store: &ReactiveStore,
    ) -> Result<()> {
        projected.invalidate();
        let scope = self.scope(id)?;
        let prefix = match source {
            Source::Secrets => SECRET_NAMES,
            Source::Catalog | Source::Thread(_) => b"",
        };
        let subscription = Rc::new(());
        let (ready, initial) = oneshot::channel();
        let task = tokio::task::spawn_local(watch_scope(
            scope,
            prefix,
            projected.snapshot.clone(),
            Rc::clone(&subscription),
            notices.clone(),
            ready,
        ));
        let watch = ScopeSubscription { subscription, task };
        let snapshot = initial.await.map_err(|_| Error::RuntimeStopped)??;
        self.project_scope(
            id,
            source,
            projected,
            ScopeUpdate::Reset(snapshot),
            watermarks,
            store,
        )
        .await?;
        projected.watch = Some(watch);
        Ok(())
    }

    pub(crate) async fn project_scope(
        &self,
        id: ScopeId,
        source: &Source,
        projected: &mut ProjectedScope,
        update: ScopeUpdate,
        watermarks: &mut BTreeMap<ScopeId, CanonicalWatermark>,
        store: &ReactiveStore,
    ) -> Result<()> {
        let scope = self.scope(id)?;
        let (next, changes) = match update {
            ScopeUpdate::Changes(snapshot, changes) => (snapshot, Some(changes)),
            ScopeUpdate::Reset(snapshot) => (snapshot, None),
        };
        if let Some(head) = next.head() {
            head.validate_canonical().map_err(StoreError::from)?;
            if head.scope_id != id {
                return Err(StoreError::Unauthorized.into());
            }
        }
        let revision = CanonicalWatermark::from_snapshot(&next);
        if let Some(previous) = watermarks.get(&id) {
            previous.check_next(revision)?;
        }
        let position = revision.map(|revision| revision.position);
        let projection = store.snapshot();
        let thread = match source {
            Source::Thread(id) => projection.threads.get(id).map(AsRef::as_ref),
            _ => None,
        };
        // Archive publication changes physical keys. Large cursor advances also
        // use bounded range reads so the client never loads the intervening events.
        let changes = changes.filter(|changes| {
            !matches!(source, Source::Thread(_)) || !history_needs_reset(changes, thread)
        });
        let mut integrated = projected.integrated_inbox_proposal;
        let proposals = match source {
            Source::Catalog | Source::Secrets => None,
            Source::Thread(_) => Some(
                self.proposed_message_inputs(&scope, &mut integrated)
                    .await?,
            ),
        };

        let retained_turns = (matches!(source, Source::Thread(_))
            && projected
                .snapshot
                .as_ref()
                .is_none_or(|previous| previous.retained_roots() != next.retained_roots()))
        .then(|| {
            ReadScopeCx::at(&scope, &next)
                .checkpoints()
                .filter_map(octoii_core::agent::retained_turn_id)
                .collect()
        });

        if projected
            .snapshot
            .as_ref()
            .is_some_and(|current| current.ref_hash() == next.ref_hash())
        {
            store.project_durable(source, &[], proposals, None, retained_turns)?;
        } else if let Some(changes) = changes {
            let relevant = |key: &[u8]| match source {
                Source::Catalog => {
                    catalog_key(key)
                        && projected
                            .catalog_receipts
                            .get(key)
                            .is_none_or(|receipt| position >= Some(receipt.position))
                }
                Source::Secrets => key.starts_with(SECRET_NAMES),
                Source::Thread(thread) => {
                    thread_key_is_projected(key, projection.threads.get(thread).map(AsRef::as_ref))
                }
            };
            let changes = changes.into_iter().filter(|change| relevant(change.key()));
            let diffs = if matches!(source, Source::Secrets) {
                changes
                    .map(|change| match change {
                        KeyChange::Put(key) => KeyDiff::Put {
                            key,
                            value: Bytes::new(),
                        },
                        KeyChange::Delete(key) => KeyDiff::Delete { key },
                    })
                    .collect()
            } else {
                stream::iter(changes)
                    .map(|change| changed_value(&scope, &next, change))
                    .buffered(8)
                    .try_collect::<Vec<_>>()
                    .await?
            };
            store.project_durable(source, &diffs, proposals, None, retained_turns)?;
        } else {
            let mut history = None;
            let rows = match source {
                Source::Catalog => {
                    let mut rows = catalog_rows(&scope, &next).await?;
                    // Operation replies can publish a receipt while the watch
                    // still has earlier verified catalog transitions queued.
                    rows.extend(
                        projected
                            .catalog_receipts
                            .iter()
                            .filter(|(_, receipt)| position < Some(receipt.position))
                            .map(|(key, receipt)| (key.clone(), receipt.value.clone())),
                    );
                    rows
                }
                Source::Secrets => scope.range(&next, KeyRange::prefix(SECRET_NAMES)).await?,
                Source::Thread(_) => {
                    let read = ReadScopeCx::at(&scope, &next);
                    history = Some(reset_history(&read, thread).await?);
                    thread_rows(&read).await?
                }
            };
            store.reset_durable(source, rows, proposals, history, retained_turns)?;
        }
        if let Some(revision) = revision {
            watermarks.insert(id, revision);
        }
        projected.snapshot = Some(next);
        projected.integrated_inbox_proposal = integrated;
        projected
            .catalog_receipts
            .retain(|_, receipt| position < Some(receipt.position));
        Ok(())
    }

    pub(crate) async fn refresh_proposals(
        &self,
        id: ScopeId,
        thread: &str,
        projected: &mut ProjectedScope,
        store: &ReactiveStore,
    ) -> Result<()> {
        let scope = self.scope(id)?;
        let mut integrated = projected.integrated_inbox_proposal;
        let proposals = self
            .proposed_message_inputs(&scope, &mut integrated)
            .await?;
        store.project_durable(
            &Source::Thread(thread.into()),
            &[],
            Some(proposals),
            None,
            None,
        )?;
        projected.integrated_inbox_proposal = integrated;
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
        history_page(
            &ReadScopeCx::at(&scope, snapshot),
            before.saturating_sub(1),
            None,
        )
        .await
    }

    pub(crate) async fn bookmark_window(
        &self,
        id: ScopeId,
        projected: &ProjectedScope,
        anchor: u64,
        previous: &Arc<EventHistory>,
    ) -> Result<HistoricalWindow> {
        let snapshot = projected
            .snapshot
            .as_ref()
            .filter(|_| projected.is_verified())
            .ok_or(Error::Projection("thread snapshot is unavailable"))?;
        let scope = self.scope(id)?;
        let read = ReadScopeCx::at(&scope, snapshot);
        let end = read.event_cursor().await?;
        let (first, last) = bookmark_bounds(anchor, end);
        read_window(&read, first, last, previous).await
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
                .read_range(&siphon_db::BlobCap(file.blob.clone()), range.0, range.1)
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
    for key in [META, STATE, HANDOFF, PROVIDER_HANDLE_CHAIN] {
        if let Some(value) = read.get(key).await? {
            rows.insert(
                Bytes::from_static(key),
                Bytes::copy_from_slice(value.as_ref()),
            );
        }
    }
    for prefix in [INBOX, VIEWS, ARTIFACTS, ADVISORIES] {
        rows.extend(read.range(KeyRange::prefix(prefix)).await?);
    }
    Ok(rows)
}

async fn watch_scope(
    scope: LocalReader,
    prefix: &'static [u8],
    mut previous: Option<Arc<ScopeSnapshot>>,
    subscription: Rc<()>,
    notices: mpsc::Sender<ScopeNotice>,
    ready: oneshot::Sender<Result<Arc<ScopeSnapshot>>>,
) {
    let mut ready = Some(ready);
    let notice = |update| ScopeNotice {
        id: scope.id(),
        subscription: Rc::clone(&subscription),
        update,
    };
    let result: Result<()> = async {
        'rebase: loop {
            // The key watch gives us deltas and their hashes. The native ref
            // cursor supplies the exact signed heads, which can arrive together.
            let mut refs = scope.refs().watch_refs(WatchFilter::Scope(scope.id()));
            let mut watch = scope.watch_prefix(prefix).await?;
            let mut snapshot = Arc::new(canonical_snapshot(&scope, previous.as_deref()).await?);
            if watch.cursor()?.ref_hash() != snapshot.ref_hash() {
                // A refresh raced subscription. Start both cursors at one base.
                continue;
            }
            if let Some(ready) = ready.take() {
                if ready.send(Ok(Arc::clone(&snapshot))).is_err() {
                    return Ok(());
                }
            } else if notices
                .send(notice(Ok(ScopeUpdate::Reset(Arc::clone(&snapshot)))))
                .await
                .is_err()
            {
                return Ok(());
            }

            while let Some(update) = watch.recv().await? {
                let update = match update {
                    WatchUpdate::Changes { cursor, changes } => {
                        let Some(next) =
                            watch_snapshot(&scope, &mut refs, &snapshot, cursor.ref_hash()).await?
                        else {
                            previous = Some(snapshot);
                            continue 'rebase;
                        };
                        ScopeUpdate::Changes(next, changes)
                    }
                    WatchUpdate::Reset { cursor, snapshot } => {
                        if cursor.ref_hash() != snapshot.ref_hash() {
                            return Err(Error::Projection(
                                "scope reset cursor differs from snapshot",
                            ));
                        }
                        ScopeUpdate::Reset(snapshot)
                    }
                };
                snapshot = Arc::clone(update.snapshot());
                if notices.send(notice(Ok(update))).await.is_err() {
                    return Ok(());
                }
            }
            return Err(Error::Projection("scope watch closed"));
        }
    }
    .await;
    if let Err(error) = result {
        if let Some(ready) = ready {
            let _ = ready.send(Err(error));
        } else {
            let _ = notices.send(notice(Err(error))).await;
        }
    }
}

async fn canonical_snapshot(
    scope: &LocalReader,
    previous: Option<&ScopeSnapshot>,
) -> Result<ScopeSnapshot> {
    let Some(previous) = previous else {
        return Ok(scope.snapshot().await?);
    };
    if let Some(head) = scope.verified_current_head().await? {
        return Ok(scope.snapshot_advance(previous, head).await?);
    }
    if previous.head().is_some() {
        return Err(StoreError::RollbackAttack.into());
    }
    Ok(scope.snapshot_at(None).await?)
}

async fn watch_snapshot(
    scope: &LocalReader,
    refs: &mut RefWatch,
    previous: &ScopeSnapshot,
    hash: Option<RefHash>,
) -> Result<Option<Arc<ScopeSnapshot>>> {
    // RefWatch reads its in-memory journal without performing pack I/O.
    while let Some(Some(update)) = refs.recv().now_or_never() {
        match update {
            RefWatchUpdate::Head(head) if Some(head.hash().map_err(StoreError::from)?) == hash => {
                return match scope
                    .snapshot_advance(previous, Arc::unwrap_or_clone(head))
                    .await
                {
                    Ok(snapshot) => Ok(Some(Arc::new(snapshot))),
                    // A concurrent GC can retire superseded journal chunks.
                    Err(DbError::Store(StoreError::MissingChunk(_))) => Ok(None),
                    Err(error) => Err(error.into()),
                };
            }
            RefWatchUpdate::Head(_) => {}
            RefWatchUpdate::Resync { .. } => break,
        }
    }
    Ok(None)
}

fn history_needs_reset(changes: &[KeyChange], thread: Option<&ThreadProjection>) -> bool {
    let last = thread
        .and_then(|thread| thread.events.last_key_value())
        .map_or(0, |(&seq, _)| seq);
    changes.iter().any(|change| {
        change.key().starts_with(EVENT_ARCHIVE_PREFIX) || matches!(change, KeyChange::Put(key)
            if event_sequence(key).is_some_and(|seq| seq.saturating_sub(last) > HISTORY_EVENT_BUDGET))
    })
}

async fn changed_value(
    scope: &LocalReader,
    snapshot: &ScopeSnapshot,
    change: KeyChange,
) -> Result<KeyDiff> {
    match change {
        KeyChange::Delete(key) => Ok(KeyDiff::Delete { key }),
        KeyChange::Put(key) => {
            let value = scope.get(snapshot, &key).await?.ok_or(Error::Projection(
                "changed key is missing from its snapshot",
            ))?;
            Ok(KeyDiff::Put {
                key,
                value: Bytes::copy_from_slice(value.as_ref()),
            })
        }
    }
}

async fn catalog_rows(
    scope: &LocalReader,
    snapshot: &ScopeSnapshot,
) -> Result<BTreeMap<Bytes, Bytes>> {
    let mut rows = BTreeMap::new();
    if let Some(preferences) = scope.get(snapshot, PREFS).await? {
        rows.insert(
            Bytes::from_static(PREFS),
            Bytes::copy_from_slice(preferences.as_ref()),
        );
    }
    for prefix in [
        THREADS,
        WORKSPACES,
        DEVICES,
        MCP,
        ADVISORIES,
        HARNESS_INSTANCES,
    ] {
        rows.extend(scope.range(snapshot, KeyRange::prefix(prefix)).await?);
    }
    Ok(rows)
}

async fn reset_history(
    read: &ReadScopeCx<'_, impl DurableReader>,
    previous: Option<&ThreadProjection>,
) -> Result<HistoryReset> {
    let end = read.event_cursor().await?;
    let tail = match previous {
        Some(previous) => {
            let first = previous.history_before.unwrap_or(1);
            let last = previous.events.last_key_value().map_or(0, |(&seq, _)| seq);
            if first <= end
                && end - first < HISTORY_HIGH_WATER
                && end.saturating_sub(last) <= HISTORY_EVENT_BUDGET
            {
                let events = read_history_range(read, first, end, &previous.events).await?;
                HistoryPage {
                    before: previous.history_before,
                    events,
                }
            } else {
                history_page(read, end, Some(&previous.events)).await?
            }
        }
        None => history_page(read, end, None).await?,
    };
    let mut historical = BTreeMap::new();
    if let Some(previous) = previous
        && end > 0
    {
        for (&id, browse) in previous.browsing.iter() {
            let range = if let Some(range) = &browse.range
                && range.first <= end
            {
                Some(read_window(read, range.first, range.last.min(end), &range.events).await?)
            } else if browse.anchor < tail.before.unwrap_or(1) {
                let (first, last) = bookmark_bounds(browse.anchor, end);
                Some(read_window(read, first, last, &previous.events).await?)
            } else {
                None
            };
            if let Some(range) = range {
                historical.insert(id, range);
            }
        }
    }
    Ok(HistoryReset { tail, historical })
}

async fn read_window(
    read: &ReadScopeCx<'_, impl DurableReader>,
    first: u64,
    last: u64,
    previous: &Arc<EventHistory>,
) -> Result<HistoricalWindow> {
    let rows = read_history_range(read, first, last, previous).await?;
    let same = rows.len() == previous.len()
        && rows
            .iter()
            .zip(previous.iter())
            .all(|((seq, a), (old, b))| seq == old && Arc::ptr_eq(a, b));
    let events = if same {
        previous.clone()
    } else {
        Arc::new(rows.into_iter().collect())
    };
    Ok(HistoricalWindow {
        first,
        last,
        events,
    })
}

async fn read_history_range(
    read: &ReadScopeCx<'_, impl DurableReader>,
    first: u64,
    end: u64,
    previous: &EventHistory,
) -> Result<BTreeMap<u64, Arc<ThreadEvent>>> {
    let mut events = BTreeMap::new();
    let mut batch_start = first;
    while batch_start <= end {
        let batch_end = end.min(batch_start.saturating_add(HISTORY_READ_BATCH - 1));
        for (seq, value) in read.read_events_range(batch_start..=batch_end).await? {
            events.insert(seq, projected_event(&value, previous.get(&seq))?);
        }
        if batch_end == end {
            break;
        }
        batch_start = batch_end + 1;
    }
    Ok(events)
}

fn projected_event(value: &Bytes, previous: Option<&Arc<ThreadEvent>>) -> Result<Arc<ThreadEvent>> {
    if let Some(previous) = previous
        && octoii_core::schema::encode(previous.as_ref())? == *value
    {
        return Ok(previous.clone());
    }
    Ok(Arc::new(decode(value)?))
}

async fn history_page(
    read: &ReadScopeCx<'_, impl DurableReader>,
    mut end: u64,
    previous: Option<&EventHistory>,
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
            let event = projected_event(&value, previous.and_then(|events| events.get(&seq)))?;
            if matches!(event.as_ref(), ThreadEvent::UserMessage { .. }) {
                turns += 1;
            }
            events.insert(seq, event);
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
    use crate::profile::{DeviceGrant, ScopeGrant, personal_scopes};
    use ed25519_dalek::SigningKey;
    use octoii_core::{agent::UserMessage, schema::encode};
    use siphon_db::{DeltaPolicy, InlineWorkPool, Scope, ScopeConfig};
    use siphon_durable::{TurnCommit, archive_events, claim_and_commit_turn, commit_turn};
    use siphon_store::{
        CipherSuite, Codec, EncryptedChunkAccess, MemStore, PackStoreConfig, Padding, Permission,
        RosterDevice, ScopeKey, ScopeKeyMode, StaticMembership,
    };
    use siphon_tokio::TokioPackStore;
    use std::{
        num::{NonZeroU32, NonZeroU64, NonZeroUsize},
        time::Duration,
    };

    const THREAD_SCOPE: ScopeId = ScopeId([7; 16]);
    type TestWriter =
        Scope<TokioPackStore, TokioPackStore, ScopeVerifier, PersonalMembership, InlineWorkPool>;

    fn write_membership(path: &Path) {
        use crate::profile::{IDENTITY_FILE, MEMBERSHIP_FILE};
        use siphon_store::{KeyEnvelope, MasterRootKey};
        use x25519_dalek::PublicKey;

        let identity = Identity {
            signer: SigningKey::from_bytes(&[5; 32]),
            agreement: [6; 32].into(),
        };
        let device = identity.id();
        let bytes = [identity.signer.to_bytes(), identity.agreement.to_bytes()].concat();
        std::fs::write(path.join(IDENTITY_FILE), bytes).unwrap();
        let scopes = personal_scopes(device)
            .into_iter()
            .chain([THREAD_SCOPE])
            .map(|id| {
                let mut roster = DeviceRoster::new(id, 0, 0, ScopeKeyMode::Enveloped);
                roster.devices.insert(
                    device,
                    RosterDevice {
                        agreement_key: identity.agreement_key(),
                        permissions: [
                            Permission::Read,
                            Permission::Write,
                            Permission::AcquireLease,
                        ]
                        .into(),
                    },
                );
                roster.sign(&identity.signer).unwrap();
                let key = MasterRootKey([7; 32]).derive_scope_key(id, 0);
                let envelope = KeyEnvelope::seal(
                    id,
                    0,
                    &key,
                    &PublicKey::from(&identity.agreement),
                    &identity.signer,
                    &mut rand::rngs::OsRng,
                )
                .unwrap();
                let mut grant = ScopeGrant {
                    rosters: Vec::new(),
                    envelopes: vec![hex::encode(envelope.encode())],
                };
                grant.append(&roster).unwrap();
                grant
            })
            .collect();
        let grant = DeviceGrant {
            authority: device,
            scopes,
        };
        std::fs::write(
            path.join(MEMBERSHIP_FILE),
            serde_json::to_vec(&grant).unwrap(),
        )
        .unwrap();
    }

    fn journal_writer(profile: &ReadProfile, pack: TokioPackStore) -> TestWriter {
        let authority = profile.scope_authority(THREAD_SCOPE).unwrap();
        let mut config = ScopeConfig::new(THREAD_SCOPE);
        config.auth_ref = Some(authority.roster.id().unwrap());
        config.deltas = DeltaPolicy::Journal {
            rollup_threshold: NonZeroU32::new(16).unwrap(),
            max_edits: NonZeroUsize::new(8).unwrap(),
        };
        let access = EncryptedChunkAccess::new(
            pack.clone(),
            authority.membership,
            CipherSuite::XChaCha20Poly1305,
            Codec::Lz4,
            Padding::Padme,
        );
        let reader = ScopeReader::new(
            access,
            pack,
            authority.verifier,
            config,
            profile.cache.clone(),
        );
        Scope::new(reader, profile.identity.signer.clone(), InlineWorkPool)
    }

    #[tokio::test]
    async fn projected_pack_catches_up_and_preserves_history_across_rollover() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let directory = tempfile::tempdir().unwrap();
                let pack_path = directory.path().join("pack");
                write_membership(directory.path());
                let pack = TokioPackStore::open(&pack_path).await.unwrap();
                let profile = ReadProfile::open(directory.path()).await.unwrap();
                let writer = journal_writer(&profile, pack);
                let event = encode(&ThreadEvent::ThreadSignal(serde_json::Value::Null)).unwrap();
                let first = claim_and_commit_turn(
                    &writer,
                    writer.begin().await.unwrap(),
                    1,
                    NonZeroU64::new(1_000).unwrap(),
                    TurnCommit {
                        event_appends: vec![event.clone(); 300],
                        ..TurnCommit::default()
                    },
                )
                .await
                .unwrap();

                let store = ReactiveStore::default();
                let source = Source::Thread("thread".into());
                let mut projected = ProjectedScope::default();
                let mut watermarks = BTreeMap::new();
                let (notices, mut receiver) = mpsc::channel(8);
                profile.refresh().await.unwrap();
                profile
                    .subscribe_scope(
                        THREAD_SCOPE,
                        &source,
                        &mut projected,
                        &notices,
                        &mut watermarks,
                        &store,
                    )
                    .await
                    .unwrap();
                store.focus_thread(Some("thread".into())).unwrap();
                let initial = store.snapshot();
                let before = initial.threads["thread"].history_before.unwrap();
                assert_eq!(before, 45);
                let base = Arc::clone(projected.snapshot.as_ref().unwrap());

                let append = async |writer: &TestWriter, now_ms| {
                    commit_turn(
                        writer,
                        writer.begin().await.unwrap(),
                        first.epoch,
                        now_ms,
                        TurnCommit {
                            event_appends: vec![event.clone()],
                            ..TurnCommit::default()
                        },
                    )
                    .await
                    .unwrap()
                };
                let recv = async |receiver: &mut mpsc::Receiver<ScopeNotice>| {
                    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
                        .await
                        .unwrap()
                        .unwrap()
                        .update
                        .unwrap()
                };

                let a = append(&writer, 2).await;
                let b = append(&writer, 3).await;
                profile.refresh().await.unwrap();
                for (seq, hash) in [(301, a.ref_hash), (302, b.ref_hash)] {
                    let update = recv(&mut receiver).await;
                    assert!(matches!(update, ScopeUpdate::Changes(_, _)));
                    let snapshot = update.snapshot();
                    assert_eq!(snapshot.ref_hash(), Some(hash));
                    assert_eq!(snapshot.root(), base.root());
                    assert!(matches!(
                        profile
                            .scope(THREAD_SCOPE)
                            .unwrap()
                            .get(snapshot, &octoii_core::schema::event_key(seq))
                            .await
                            .unwrap(),
                        Some(siphon_db::Value::Delta(_))
                    ));
                    profile
                        .project_scope(
                            THREAD_SCOPE,
                            &source,
                            &mut projected,
                            update,
                            &mut watermarks,
                            &store,
                        )
                        .await
                        .unwrap();
                    assert_eq!(
                        store.snapshot().threads["thread"]
                            .events
                            .last_key_value()
                            .unwrap()
                            .0,
                        &seq
                    );
                }

                let mut latest = b;
                for time in 4..=70 {
                    latest = append(&writer, time).await;
                }
                profile.refresh().await.unwrap();
                let reset = recv(&mut receiver).await;
                assert!(matches!(reset, ScopeUpdate::Reset(_)));
                assert_eq!(reset.snapshot().ref_hash(), Some(latest.ref_hash));
                assert_ne!(reset.snapshot().root(), base.root());
                profile
                    .project_scope(
                        THREAD_SCOPE,
                        &source,
                        &mut projected,
                        reset,
                        &mut watermarks,
                        &store,
                    )
                    .await
                    .unwrap();

                drop(writer);
                let pack = TokioPackStore::open_with_config(
                    &pack_path,
                    PackStoreConfig {
                        segment_target_bytes: 1,
                        ..PackStoreConfig::default()
                    },
                )
                .await
                .unwrap();
                let writer = journal_writer(&profile, pack);
                archive_events(&writer, 201, first.epoch, 71)
                    .await
                    .unwrap()
                    .unwrap();
                let latest = append(&writer, 72).await;
                profile.refresh().await.unwrap();
                loop {
                    let update = recv(&mut receiver).await;
                    let reached = update.snapshot().ref_hash() == Some(latest.ref_hash);
                    profile
                        .project_scope(
                            THREAD_SCOPE,
                            &source,
                            &mut projected,
                            update,
                            &mut watermarks,
                            &store,
                        )
                        .await
                        .unwrap();
                    if reached {
                        break;
                    }
                }
                assert_eq!(
                    store.snapshot().window(store.window_id()).thread.as_deref(),
                    Some("thread")
                );
                let durable = store.snapshot();
                let thread = &durable.threads["thread"];
                assert_eq!(thread.history_before, Some(before));
                assert!(Arc::ptr_eq(
                    &thread.events[&before],
                    &initial.threads["thread"].events[&before]
                ));
                assert_eq!(
                    thread.events.keys().copied().collect::<Vec<_>>(),
                    (before..=370).collect::<Vec<_>>()
                );
                let cold = profile
                    .older_history(THREAD_SCOPE, &projected, before)
                    .await
                    .unwrap();
                assert_eq!(
                    cold.events.keys().copied().collect::<Vec<_>>(),
                    (1..before).collect::<Vec<_>>()
                );

                // A coalesced append jumps beyond the tail while the reader is near
                // the old archive boundary. The reset keeps that logical anchor.
                let window = store.window_id();
                let second = store.for_window();
                let second_window = second.window_id();
                second.focus_thread(Some("thread".into())).unwrap();
                store.browse_history("thread", 180);
                second.browse_history("thread", 320);
                let bulk = commit_turn(
                    &writer,
                    writer.begin().await.unwrap(),
                    first.epoch,
                    73,
                    TurnCommit {
                        event_appends: vec![event.clone(); 2048],
                        ..TurnCommit::default()
                    },
                )
                .await
                .unwrap();
                profile.refresh().await.unwrap();
                let update = recv(&mut receiver).await;
                assert_eq!(update.snapshot().ref_hash(), Some(bulk.ref_hash));
                profile
                    .project_scope(
                        THREAD_SCOPE,
                        &source,
                        &mut projected,
                        update,
                        &mut watermarks,
                        &store,
                    )
                    .await
                    .unwrap();
                let reading = store.snapshot();
                let thread = &reading.threads["thread"];
                assert_eq!(thread.history_before, Some(2163));
                assert_eq!(thread.events.len() as u64, HISTORY_EVENT_BUDGET);
                assert_eq!(
                    (
                        thread.transcript_before(window),
                        thread.transcript_after(window)
                    ),
                    (Some(52), Some(307))
                );
                assert!(Arc::ptr_eq(
                    &thread.transcript_events(window)[&180],
                    &durable.threads["thread"].events[&180]
                ));

                let sought = profile
                    .bookmark_window(
                        THREAD_SCOPE,
                        &projected,
                        25,
                        thread.transcript_events(window),
                    )
                    .await
                    .unwrap();
                assert_eq!((sought.first, sought.last), (1, 256));
                assert_eq!(sought.events.len(), 256);
                assert!(Arc::ptr_eq(
                    &sought.events[&180],
                    &thread.transcript_events(window)[&180]
                ));

                let delta = append(&writer, 74).await;
                profile.refresh().await.unwrap();
                let update = recv(&mut receiver).await;
                assert_eq!(update.snapshot().ref_hash(), Some(delta.ref_hash));
                profile
                    .project_scope(
                        THREAD_SCOPE,
                        &source,
                        &mut projected,
                        update,
                        &mut watermarks,
                        &store,
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    store.snapshot().threads["thread"]
                        .events
                        .last_key_value()
                        .unwrap()
                        .0,
                    &2419
                );

                archive_events(&writer, 309, first.epoch, 75)
                    .await
                    .unwrap()
                    .unwrap();
                profile.refresh().await.unwrap();
                let update = recv(&mut receiver).await;
                profile
                    .project_scope(
                        THREAD_SCOPE,
                        &source,
                        &mut projected,
                        update,
                        &mut watermarks,
                        &store,
                    )
                    .await
                    .unwrap();
                let durable = store.snapshot();
                let archived = &durable.threads["thread"];
                assert!(Arc::ptr_eq(
                    archived.transcript_events(window),
                    thread.transcript_events(window)
                ));
                assert!(Arc::ptr_eq(
                    archived.transcript_events(second_window),
                    thread.transcript_events(second_window)
                ));
                assert_eq!(archived.transcript_before(second_window), Some(192));
                assert_eq!(archived.transcript_after(second_window), Some(447));
                assert_eq!(archived.transcript_append_revision(window), None);
                assert_eq!(
                    archived
                        .transcript_events(window)
                        .keys()
                        .copied()
                        .collect::<Vec<_>>(),
                    (52..=307).collect::<Vec<_>>()
                );

                let mut fork = projected.snapshot.as_ref().unwrap().head().unwrap().clone();
                fork.parents.clear();
                fork.sign(&profile.identity.signer).unwrap();
                let fork = profile
                    .scope(THREAD_SCOPE)
                    .unwrap()
                    .snapshot_at(Some(fork))
                    .await
                    .unwrap();
                // A cold binding starts without a retained snapshot.
                let mut rebound = ProjectedScope::default();
                for invalid in [base, Arc::new(fork)] {
                    assert!(matches!(
                        profile
                            .project_scope(
                                THREAD_SCOPE,
                                &source,
                                &mut rebound,
                                ScopeUpdate::Reset(invalid),
                                &mut watermarks,
                                &store
                            )
                            .await,
                        Err(Error::Store(StoreError::RollbackAttack))
                    ));
                    assert!(Arc::ptr_eq(&store.snapshot(), &durable));
                }
            })
            .await;
    }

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
        let page = history_page(&read, end, None).await.unwrap();
        let before = page.before.unwrap();
        assert_eq!(before, HISTORY_TURNS as u64 + 1);
        assert_eq!(page.events.len(), HISTORY_EVENT_BUDGET as usize);
        assert_eq!(page.events.first_key_value().unwrap().0, &before);
        assert_eq!(page.events.last_key_value().unwrap().0, &end);

        let oldest = history_page(&read, before - 1, None).await.unwrap();
        assert_eq!(oldest.before, None);
        assert_eq!(oldest.events.len(), HISTORY_TURNS);
        assert_eq!(oldest.events.first_key_value().unwrap().0, &1);
    }
}
