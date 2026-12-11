//! Versioned Ring 0 persistence layer built on `octoii_storage::codec::RecordSchema`.
//!
//! Persists `Session` (including `FsScope` & `SessionLayout` metadata) and
//! `RevocationTable` snapshots atomically with `0600` permissions under `profile.storage_dir()`,
//! and optionally mounts an encrypted Siphon `Volume::Catalog` via [`SiphonVolumeHandle`]
//! (`NativeVolumeStore` in production, `MemVolumeStore` in tests).
//! All records are wrapped in `octoii_storage`'s `O1` magic + `(tag, version)` envelopes so
//! schema evolution and Siphon volume migration share a single binary format.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use octoii_core::{
    ActorId, ArtifactMeta, AskId, AskRecord, GrantId, QueueItem, RevocationTable, Session,
    SessionId, validate_artifact_hash,
};
use octoii_runtime::node::{ensure_private_dir, write_private_file};
use octoii_storage::codec::{RecordSchema, families};
use octoii_storage::{
    DaemonWriter, LeaseGuard, OctoiiStore, ReadView, ScanOrder, StoreError, SyncConfig,
    SyncStatus, UnsupportedOperation, Volume, VolumeAdmin, VolumeStore, WriteOp,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use zeroize::Zeroizing;

const SESSION_SCHEMA: RecordSchema<Session> = RecordSchema::for_family(families::SESSION);
const REVOCATION_SCHEMA: RecordSchema<RevocationSnapshot> =
    RecordSchema::for_family(families::REVOCATION);
const ASK_SCHEMA: RecordSchema<AskRecord> = RecordSchema::for_family(families::ASK_REQUEST);
const ARTIFACT_SCHEMA: RecordSchema<ArtifactMeta> = RecordSchema::for_family(families::ARTIFACT);
const QUEUE_SCHEMA: RecordSchema<QueueItem> = RecordSchema::for_family(families::QUEUE_ITEM);

const SESSIONS_DIR: &str = "sessions";
const ASKS_DIR: &str = "asks";
const ARTIFACTS_DIR: &str = "artifacts";
const QUEUE_DIR: &str = "queue";
const REVOCATIONS_FILE: &str = "revocations.o1";

const CATALOG_SESSIONS_PREFIX: &[u8] = b"v1/sessions/";
const CATALOG_REVOCATIONS_KEY: &[u8] = b"v1/revocations";
const CATALOG_LEASE_TTL_MS: u64 = 30_000;
const CATALOG_SCAN_PAGE_LIMIT: usize = 256;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct RevocationSnapshot {
    revoked_grants: Vec<GrantId>,
    revoked_actors: Vec<ActorId>,
}

/// Authority-issued X-Wing / roster enrollment material for opening Siphon `Volume::Catalog`.
#[derive(Clone)]
pub struct SiphonCatalogEnrollment {
    pub authority: octoii_storage::HostId,
    pub trusted_roster: [u8; 32],
    pub device: [u8; 32],
    pub recipient_seed: Zeroizing<[u8; 32]>,
    pub rosters: Vec<Vec<u8>>,
    pub envelopes: Vec<Vec<u8>>,
}

enum VolumeCmd {
    LoadSessions {
        reply: SyncSender<io::Result<BTreeMap<SessionId, Session>>>,
    },
    SaveSession {
        key: Bytes,
        encoded: Bytes,
        reply: SyncSender<io::Result<()>>,
    },
    LoadRevocations {
        reply: SyncSender<io::Result<RevocationTable>>,
    },
    SaveRevocations {
        encoded: Bytes,
        reply: SyncSender<io::Result<()>>,
    },
    ConfigureSync {
        peers: Vec<octoii_storage::HostId>,
        reply: SyncSender<io::Result<()>>,
    },
    SyncStatus {
        reply: SyncSender<io::Result<SyncStatus>>,
    },
    Shutdown,
}

struct VolumeWorker {
    tx: Mutex<Option<mpsc::Sender<VolumeCmd>>>,
    wake: Arc<Notify>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for VolumeWorker {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(VolumeCmd::Shutdown);
            self.wake.notify_one();
        }
        if let Ok(mut guard) = self.thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

/// Thread-safe synchronous handle bridging callers to an executor-local Siphon `VolumeStore`
/// running on a dedicated `"octoii-siphon-vol"` OS thread with a `LocalSet`.
#[derive(Clone)]
pub struct SiphonVolumeHandle {
    worker: Arc<VolumeWorker>,
}

struct WorkerState<S> {
    store: OctoiiStore<S, DaemonWriter>,
    lease: Option<LeaseGuard>,
}

impl SiphonVolumeHandle {
    /// Spawns the dedicated `"octoii-siphon-vol"` worker thread and opens `Volume::Catalog`.
    pub fn spawn_with_store<S, F>(
        authority: octoii_storage::HostId,
        build_store: F,
    ) -> io::Result<Self>
    where
        S: VolumeStore + 'static,
        F: FnOnce() -> Result<S, StoreError> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<VolumeCmd>();
        let wake = Arc::new(Notify::new());
        let worker_wake = Arc::clone(&wake);
        let (init_tx, init_rx) = mpsc::sync_channel::<io::Result<()>>(1);

        let handle = thread::Builder::new()
            .name("octoii-siphon-vol".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(&rt, async move {
                    let substrate = match build_store() {
                        Ok(s) => s,
                        Err(err) => {
                            let _ = init_tx.send(Err(store_err_to_io(err)));
                            return;
                        }
                    };
                    let store = OctoiiStore::daemon_writer(substrate, authority);
                    match store.open_volume(Volume::Catalog).await {
                        Ok(()) | Err(StoreError::Unsupported { .. }) => {}
                        Err(err) => {
                            let _ = init_tx.send(Err(store_err_to_io(err)));
                            return;
                        }
                    }

                    let mut state = WorkerState { store, lease: None };
                    if init_tx.send(Ok(())).is_err() {
                        return;
                    }

                    loop {
                        match rx.try_recv() {
                            Ok(VolumeCmd::Shutdown) | Err(TryRecvError::Disconnected) => break,
                            Ok(cmd) => handle_volume_cmd(&mut state, cmd).await,
                            Err(TryRecvError::Empty) => {
                                worker_wake.notified().await;
                            }
                        }
                    }
                });
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                worker: Arc::new(VolumeWorker {
                    tx: Mutex::new(Some(tx)),
                    wake,
                    thread: Mutex::new(Some(handle)),
                }),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "siphon volume worker exited during initialization",
                ))
            }
        }
    }

    /// Opens a packaged native Siphon pack directory and enrolls `Volume::Catalog` as writer.
    #[cfg(any(unix, windows))]
    pub fn open_native(
        executable: PathBuf,
        pack_dir: PathBuf,
        enrollment: SiphonCatalogEnrollment,
        signer: [u8; 32],
        sync_peers: Vec<octoii_storage::HostId>,
    ) -> io::Result<Self> {
        let authority = enrollment.authority;
        let signer = Zeroizing::new(signer);
        let handle = Self::spawn_with_store(authority, move || {
            let library = octoii_storage::native::load_pack_library(&executable)
                .map_err(|e| StoreError::Persistence {
                    operation: "load_pack_library".to_string(),
                    detail: e.to_string(),
                })?;
            let engine = library.open(&pack_dir).map_err(|e| StoreError::Persistence {
                operation: "open_pack".to_string(),
                detail: e.to_string(),
            })?;
            let mut native =
                octoii_storage::native::NativeVolumeStore::new(std::rc::Rc::new(engine))
                    .map_err(|e| StoreError::Persistence {
                        operation: "new_native_volume_store".to_string(),
                        detail: e.to_string(),
                    })?;
            let access = octoii_storage::native::VolumeReadAccess {
                volume: Volume::Catalog.id(authority),
                authority: authority.0,
                trusted_roster: enrollment.trusted_roster,
                device: enrollment.device,
                recipient_seed: &enrollment.recipient_seed,
                rosters: &enrollment.rosters,
                envelopes: &enrollment.envelopes,
                strict: false,
            };
            native.enroll(Volume::Catalog.spec(authority), access, Some(&signer))?;
            Ok(native)
        })?;

        if !sync_peers.is_empty() {
            handle.configure_sync(sync_peers)?;
        }
        Ok(handle)
    }

    pub fn load_sessions(&self) -> io::Result<BTreeMap<SessionId, Session>> {
        self.call(|reply| VolumeCmd::LoadSessions { reply })
    }

    pub fn save_session(&self, session: &Session) -> io::Result<()> {
        let encoded = SESSION_SCHEMA
            .encode(session)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let key = catalog_session_key(session.id);
        self.call(|reply| VolumeCmd::SaveSession {
            key,
            encoded: Bytes::from(encoded),
            reply,
        })
    }

    pub fn load_revocations(&self) -> io::Result<RevocationTable> {
        self.call(|reply| VolumeCmd::LoadRevocations { reply })
    }

    pub fn save_revocations(
        &self,
        revoked_grants: &[GrantId],
        revoked_actors: &[ActorId],
    ) -> io::Result<()> {
        let snap = RevocationSnapshot {
            revoked_grants: revoked_grants.to_vec(),
            revoked_actors: revoked_actors.to_vec(),
        };
        let encoded = REVOCATION_SCHEMA
            .encode(&snap)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.call(|reply| VolumeCmd::SaveRevocations {
            encoded: Bytes::from(encoded),
            reply,
        })
    }

    pub fn sync_status(&self) -> io::Result<SyncStatus> {
        self.call(|reply| VolumeCmd::SyncStatus { reply })
    }

    fn configure_sync(&self, peers: Vec<octoii_storage::HostId>) -> io::Result<()> {
        self.call(|reply| VolumeCmd::ConfigureSync { peers, reply })
    }

    fn call<T>(&self, build: impl FnOnce(SyncSender<io::Result<T>>) -> VolumeCmd) -> io::Result<T> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let cmd = build(reply_tx);
        {
            let guard = self
                .worker
                .tx
                .lock()
                .map_err(|_| io::Error::other("siphon worker lock poisoned"))?;
            let tx = guard
                .as_ref()
                .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "siphon worker closed"))?;
            tx.send(cmd).map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "siphon worker disconnected")
            })?;
        }
        self.worker.wake.notify_one();
        reply_rx.recv().map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "siphon worker dropped reply")
        })?
    }
}

async fn handle_volume_cmd<S: VolumeStore>(state: &mut WorkerState<S>, cmd: VolumeCmd) {
    match cmd {
        VolumeCmd::LoadSessions { reply } => {
            let _ = reply.send(load_catalog_sessions(&state.store).await);
        }
        VolumeCmd::SaveSession {
            key,
            encoded,
            reply,
        } => {
            let res = commit_catalog_put(state, key, encoded).await;
            let _ = reply.send(res);
        }
        VolumeCmd::LoadRevocations { reply } => {
            let _ = reply.send(load_catalog_revocations(&state.store).await);
        }
        VolumeCmd::SaveRevocations { encoded, reply } => {
            let res =
                commit_catalog_put(state, Bytes::from_static(CATALOG_REVOCATIONS_KEY), encoded)
                    .await;
            let _ = reply.send(res);
        }
        VolumeCmd::ConfigureSync { peers, reply } => {
            let res = VolumeAdmin::configure_sync(state.store.substrate_mut(), SyncConfig { peers })
                .await
                .map_err(store_err_to_io);
            let _ = reply.send(res);
        }
        VolumeCmd::SyncStatus { reply } => {
            let res = match VolumeAdmin::sync_status(state.store.substrate_mut()).await {
                Ok(status) => Ok(status),
                Err(StoreError::Unsupported {
                    operation: UnsupportedOperation::Sync,
                }) => Ok(SyncStatus {
                    connected: Vec::new(),
                }),
                Err(err) => Err(store_err_to_io(err)),
            };
            let _ = reply.send(res);
        }
        VolumeCmd::Shutdown => {}
    }
}

async fn load_catalog_sessions<S: VolumeStore>(
    store: &OctoiiStore<S, DaemonWriter>,
) -> io::Result<BTreeMap<SessionId, Session>> {
    let view = store
        .open_view(Volume::Catalog)
        .await
        .map_err(store_err_to_io)?;
    let mut sessions = BTreeMap::new();
    let mut cursor: Option<Bytes> = None;

    loop {
        let page = view
            .scan_prefix(
                CATALOG_SESSIONS_PREFIX,
                ScanOrder::Asc,
                cursor.as_deref(),
                CATALOG_SCAN_PAGE_LIMIT,
            )
            .await
            .map_err(store_err_to_io)?;
        for (_key, value) in page.entries {
            let session = SESSION_SCHEMA
                .decode(&value)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            sessions.insert(session.id, session);
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(sessions)
}

async fn load_catalog_revocations<S: VolumeStore>(
    store: &OctoiiStore<S, DaemonWriter>,
) -> io::Result<RevocationTable> {
    let view = store
        .open_view(Volume::Catalog)
        .await
        .map_err(store_err_to_io)?;
    let Some(bytes) = view
        .get(CATALOG_REVOCATIONS_KEY)
        .await
        .map_err(store_err_to_io)?
    else {
        return Ok(RevocationTable::default());
    };
    decode_revocation_table(&bytes)
}

async fn commit_catalog_put<S: VolumeStore>(
    state: &mut WorkerState<S>,
    key: Bytes,
    value: Bytes,
) -> io::Result<()> {
    for attempt in 0..2 {
        if state.lease.is_none() {
            let guard = state
                .store
                .acquire_lease(Volume::Catalog, CATALOG_LEASE_TTL_MS)
                .await
                .map_err(store_err_to_io)?;
            state.lease = Some(guard);
        }
        let lease = state.lease.as_ref().expect("lease just acquired");
        let ops = vec![WriteOp::Put {
            key: key.clone(),
            value: value.clone(),
            blobs: Vec::new(),
        }];
        match state.store.commit(Volume::Catalog, lease, None, ops).await {
            Ok(_) => return Ok(()),
            Err(StoreError::EpochFenced(_) | StoreError::NotFound | StoreError::Expired)
                if attempt == 0 =>
            {
                state.lease = None;
            }
            Err(err) => return Err(store_err_to_io(err)),
        }
    }
    unreachable!("loop always returns within 2 attempts")
}

fn catalog_session_key(id: SessionId) -> Bytes {
    let mut key = Vec::with_capacity(CATALOG_SESSIONS_PREFIX.len() + id.0.len());
    key.extend_from_slice(CATALOG_SESSIONS_PREFIX);
    key.extend_from_slice(&id.0);
    Bytes::from(key)
}

fn decode_revocation_table(bytes: &[u8]) -> io::Result<RevocationTable> {
    let snap = REVOCATION_SCHEMA
        .decode(bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let mut table = RevocationTable::default();
    for g in snap.revoked_grants {
        table.revoke_grant(g);
    }
    for a in snap.revoked_actors {
        table.revoke_actor(a);
    }
    Ok(table)
}

fn store_err_to_io(err: StoreError) -> io::Error {
    let kind = match &err {
        StoreError::NotFound | StoreError::UnknownVolume { .. } => io::ErrorKind::NotFound,
        StoreError::Unauthorized => io::ErrorKind::PermissionDenied,
        StoreError::Corrupt { .. }
        | StoreError::SchemaMismatch { .. }
        | StoreError::UnsupportedSchemaVersion { .. }
        | StoreError::IntegrityViolation(_) => io::ErrorKind::InvalidData,
        StoreError::InvalidOperation { .. } => io::ErrorKind::InvalidInput,
        StoreError::Unsupported { .. } => io::ErrorKind::Unsupported,
        StoreError::EngineClosed => io::ErrorKind::BrokenPipe,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, err.to_string())
}

/// Durable versioned store for Ring 0 sessions and revocation lists.
#[derive(Clone)]
pub struct KernelPersistence {
    root: PathBuf,
    siphon: Option<SiphonVolumeHandle>,
}

impl KernelPersistence {
    pub fn open(storage_dir: impl AsRef<Path>) -> io::Result<Self> {
        let root = storage_dir.as_ref().to_path_buf();
        ensure_private_dir(&root)?;
        ensure_private_dir(&root.join(SESSIONS_DIR))?;
        ensure_private_dir(&root.join(ASKS_DIR))?;
        ensure_private_dir(&root.join(ARTIFACTS_DIR))?;
        ensure_private_dir(&root.join(QUEUE_DIR))?;
        Ok(Self { root, siphon: None })
    }

    pub fn with_siphon_volume(mut self, siphon: SiphonVolumeHandle) -> Self {
        self.siphon = Some(siphon);
        self
    }

    pub fn sync_status(&self) -> io::Result<Option<SyncStatus>> {
        self.siphon
            .as_ref()
            .map(SiphonVolumeHandle::sync_status)
            .transpose()
    }

    pub fn load_sessions(&self) -> io::Result<BTreeMap<SessionId, Session>> {
        let mut sessions = self.load_local_sessions()?;
        if let Some(siphon) = &self.siphon {
            for (id, remote_session) in siphon.load_sessions()? {
                match sessions.get(&id) {
                    Some(local) if local.rev >= remote_session.rev => {}
                    _ => {
                        sessions.insert(id, remote_session);
                    }
                }
            }
        }
        Ok(sessions)
    }

    pub fn save_session(&self, session: &Session) -> io::Result<()> {
        let encoded = SESSION_SCHEMA
            .encode(session)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let target = self
            .root
            .join(SESSIONS_DIR)
            .join(format!("{}.o1", session.id));
        atomic_write_private(&target, &encoded)?;
        if let Some(siphon) = &self.siphon {
            siphon.save_session(session)?;
        }
        Ok(())
    }

    pub fn load_revocations(&self) -> io::Result<RevocationTable> {
        let mut table = self.load_local_revocations()?;
        if let Some(siphon) = &self.siphon {
            let remote = siphon.load_revocations()?;
            for g in remote.revoked_grants() {
                table.revoke_grant(g);
            }
            for a in remote.revoked_actors() {
                table.revoke_actor(a);
            }
        }
        Ok(table)
    }

    pub fn save_revocations(
        &self,
        revoked_grants: &[GrantId],
        revoked_actors: &[ActorId],
    ) -> io::Result<()> {
        let snap = RevocationSnapshot {
            revoked_grants: revoked_grants.to_vec(),
            revoked_actors: revoked_actors.to_vec(),
        };
        let encoded = REVOCATION_SCHEMA
            .encode(&snap)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        atomic_write_private(&self.root.join(REVOCATIONS_FILE), &encoded)?;
        if let Some(siphon) = &self.siphon {
            siphon.save_revocations(revoked_grants, revoked_actors)?;
        }
        Ok(())
    }

    pub fn load_asks(&self) -> io::Result<BTreeMap<AskId, AskRecord>> {
        let dir = self.root.join(ASKS_DIR);
        let mut asks = BTreeMap::new();
        if !dir.exists() {
            return Ok(asks);
        }
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("o1") {
                continue;
            }
            let bytes = fs::read(&path)?;
            let record = ASK_SCHEMA
                .decode(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            asks.insert(record.request.id, record);
        }
        Ok(asks)
    }

    pub fn save_ask(&self, record: &AskRecord) -> io::Result<()> {
        let encoded = ASK_SCHEMA
            .encode(record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let target = self
            .root
            .join(ASKS_DIR)
            .join(format!("{}.o1", record.request.id));
        atomic_write_private(&target, &encoded)
    }

    pub fn load_artifacts(&self) -> io::Result<BTreeMap<(SessionId, String), ArtifactMeta>> {
        let dir = self.root.join(ARTIFACTS_DIR);
        let mut artifacts = BTreeMap::new();
        if !dir.exists() {
            return Ok(artifacts);
        }
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let is_meta = path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| name.ends_with(".meta.o1"));
            if !is_meta {
                continue;
            }
            let bytes = fs::read(&path)?;
            let meta = ARTIFACT_SCHEMA
                .decode(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            validate_artifact_hash(&meta.hash_hex)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            artifacts.insert((meta.session_id, meta.hash_hex.clone()), meta);
        }
        Ok(artifacts)
    }

    pub fn save_artifact(&self, meta: &ArtifactMeta, bytes: &[u8]) -> io::Result<()> {
        validate_artifact_hash(&meta.hash_hex)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let expected_len = u64::try_from(bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "artifact size overflow"))?;
        if meta.size_bytes != expected_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "artifact metadata size_bytes does not match payload length",
            ));
        }
        let dir = self.root.join(ARTIFACTS_DIR);
        let blob_path = dir.join(format!("{}.blob", meta.hash_hex));
        let skip_blob = match fs::metadata(&blob_path) {
            Ok(existing) => existing.is_file() && existing.len() == expected_len,
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(err),
        };
        if !skip_blob {
            atomic_write_private(&blob_path, bytes)?;
        }

        let encoded_meta = ARTIFACT_SCHEMA
            .encode(meta)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let meta_path = dir.join(format!("{}_{}.meta.o1", meta.session_id, meta.hash_hex));
        atomic_write_private(&meta_path, &encoded_meta)
    }

    pub fn read_artifact_bytes(&self, hash_hex: &str) -> io::Result<Vec<u8>> {
        validate_artifact_hash(hash_hex)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let path = self.root.join(ARTIFACTS_DIR).join(format!("{hash_hex}.blob"));
        fs::read(path)
    }

    /// Removes session artifact metadata files and garbage-collects unreferenced content blobs.
    pub fn delete_session_artifacts(
        &self,
        session_id: SessionId,
        removed_hashes: &[String],
        still_referenced: &BTreeSet<String>,
    ) -> io::Result<()> {
        let dir = self.root.join(ARTIFACTS_DIR);
        for hash_hex in removed_hashes {
            if validate_artifact_hash(hash_hex).is_err() {
                continue;
            }
            let meta_path = dir.join(format!("{session_id}_{hash_hex}.meta.o1"));
            match fs::remove_file(&meta_path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            if !still_referenced.contains(hash_hex) {
                let blob_path = dir.join(format!("{hash_hex}.blob"));
                match fs::remove_file(&blob_path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(())
    }

    pub fn load_queue_items(&self) -> io::Result<Vec<QueueItem>> {
        let dir = self.root.join(QUEUE_DIR);
        let mut items = Vec::new();
        if !dir.exists() {
            return Ok(items);
        }
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("o1") {
                continue;
            }
            let bytes = fs::read(&path)?;
            let item = QUEUE_SCHEMA
                .decode(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            items.push(item);
        }
        items.sort_by(|a, b| a.created_ms.cmp(&b.created_ms).then_with(|| a.id.cmp(&b.id)));
        Ok(items)
    }

    pub fn save_queue_item(&self, item: &QueueItem) -> io::Result<()> {
        let encoded = QUEUE_SCHEMA
            .encode(item)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let target = self
            .root
            .join(QUEUE_DIR)
            .join(format!("{}_{}.o1", item.session_id, item.id));
        atomic_write_private(&target, &encoded)
    }

    fn load_local_sessions(&self) -> io::Result<BTreeMap<SessionId, Session>> {
        let dir = self.root.join(SESSIONS_DIR);
        let mut sessions = BTreeMap::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("o1") {
                continue;
            }
            let bytes = fs::read(&path)?;
            let session = SESSION_SCHEMA
                .decode(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            sessions.insert(session.id, session);
        }
        Ok(sessions)
    }

    fn load_local_revocations(&self) -> io::Result<RevocationTable> {
        let path = self.root.join(REVOCATIONS_FILE);
        if !path.exists() {
            return Ok(RevocationTable::default());
        }
        let bytes = fs::read(&path)?;
        decode_revocation_table(&bytes)
    }
}

fn atomic_write_private(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = target.with_extension(format!("tmp.{}", rand::random::<u64>()));
    write_private_file(&tmp, bytes)?;
    fs::rename(&tmp, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{FsScope, MountMode, NodeId, VerifiedMount};
    use octoii_layout::SessionLayout;
    use octoii_storage::{HlcTimestamp, MemVolumeStore};

    #[test]
    fn persistence_roundtrips_sessions_layout_and_revocations_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = KernelPersistence::open(dir.path()).unwrap();

        let sid = SessionId([0x11; 16]);
        let host = NodeId([0x22; 32]);
        let mount =
            VerifiedMount::new(PathBuf::from("/workspace/app"), 1, 2, MountMode::ReadWrite)
                .unwrap();
        let scope = FsScope::new(PathBuf::from("/workspace/app"), vec![mount]).unwrap();
        let mut session = Session::open(sid, host, scope, 1000);
        let mut layout = SessionLayout::new(sid);
        layout.open_tab("shell", octoii_core::ProcId([0x33; 16]));
        session
            .update_metadata(1, layout.to_metadata_bytes().unwrap(), 2000)
            .unwrap();
        store.save_session(&session).unwrap();

        let g1 = GrantId([0xaa; 16]);
        let a1 = ActorId([0xbb; 32]);
        store.save_revocations(&[g1], &[a1]).unwrap();

        // Reopen from disk and verify exact state recovery.
        let reopened = KernelPersistence::open(dir.path()).unwrap();
        let loaded_sessions = reopened.load_sessions().unwrap();
        assert_eq!(loaded_sessions.get(&sid), Some(&session));
        let decoded_layout =
            SessionLayout::from_metadata_bytes(&loaded_sessions[&sid].metadata).unwrap();
        assert_eq!(decoded_layout, layout);

        let rev = reopened.load_revocations().unwrap();
        assert!(rev.is_grant_revoked(g1));
        assert!(rev.is_actor_revoked(a1));
    }

    #[test]
    fn siphon_volume_sync_roundtrips_and_recovers_after_local_wipe() {
        let authority = octoii_storage::HostId([0x22; 32]);
        let shared_mem = MemVolumeStore::new(authority, || HlcTimestamp {
            physical_ms: 10_000,
            logical: 0,
            node_id: 1,
        });

        let mem_for_first = shared_mem.clone();
        let handle1 =
            SiphonVolumeHandle::spawn_with_store(authority, move || Ok(mem_for_first)).unwrap();

        let local_dir1 = tempfile::tempdir().unwrap();
        let persist1 = KernelPersistence::open(local_dir1.path())
            .unwrap()
            .with_siphon_volume(handle1);

        let sid = SessionId([0x51; 16]);
        let host = NodeId([0x22; 32]);
        let mount =
            VerifiedMount::new(PathBuf::from("/workspace/sync"), 1, 9, MountMode::ReadWrite)
                .unwrap();
        let scope = FsScope::new(PathBuf::from("/workspace/sync"), vec![mount]).unwrap();
        let mut session = Session::open(sid, host, scope, 5000);
        let mut layout = SessionLayout::new(sid);
        layout.open_tab("editor", octoii_core::ProcId([0x61; 16]));
        session
            .update_metadata(1, layout.to_metadata_bytes().unwrap(), 6000)
            .unwrap();
        persist1.save_session(&session).unwrap();

        let g1 = GrantId([0xcc; 16]);
        let a1 = ActorId([0xdd; 32]);
        persist1.save_revocations(&[g1], &[a1]).unwrap();

        let status = persist1.sync_status().unwrap();
        assert!(status.is_some());

        // Drop first local persistence + handle, open a completely empty local dir
        // backed by the same shared Siphon MemVolumeStore, and verify full recovery.
        drop(persist1);
        let fresh_dir = tempfile::tempdir().unwrap();
        let handle2 =
            SiphonVolumeHandle::spawn_with_store(authority, move || Ok(shared_mem)).unwrap();
        let persist2 = KernelPersistence::open(fresh_dir.path())
            .unwrap()
            .with_siphon_volume(handle2);

        let recovered_sessions = persist2.load_sessions().unwrap();
        assert_eq!(recovered_sessions.get(&sid), Some(&session));
        let recovered_layout =
            SessionLayout::from_metadata_bytes(&recovered_sessions[&sid].metadata).unwrap();
        assert_eq!(recovered_layout, layout);

        let recovered_rev = persist2.load_revocations().unwrap();
        assert!(recovered_rev.is_grant_revoked(g1));
        assert!(recovered_rev.is_actor_revoked(a1));
    }

    #[test]
    fn siphon_merge_prefers_higher_rev_unions_revocations_and_retries_fenced_lease() {
        let authority = octoii_storage::HostId([0x44; 32]);
        let shared_mem = MemVolumeStore::new(authority, || HlcTimestamp {
            physical_ms: 20_000,
            logical: 0,
            node_id: 1,
        });

        let local_dir = tempfile::tempdir().unwrap();
        let local_only = KernelPersistence::open(local_dir.path()).unwrap();

        let sid = SessionId([0x71; 16]);
        let host = NodeId([0x44; 32]);
        let scope = FsScope::empty(PathBuf::from("/workspace/merge")).unwrap();
        let mut s_v1 = Session::open(sid, host, scope, 1000);
        let g_local = GrantId([0x01; 16]);
        local_only.save_session(&s_v1).unwrap();
        local_only.save_revocations(&[g_local], &[]).unwrap();

        let h1 = SiphonVolumeHandle::spawn_with_store(authority, {
            let m = shared_mem.clone();
            move || Ok(m)
        })
        .unwrap();
        let h2 = SiphonVolumeHandle::spawn_with_store(authority, {
            let m = shared_mem.clone();
            move || Ok(m)
        })
        .unwrap();

        // h1 acquires lease and writes v1
        h1.save_session(&s_v1).unwrap();
        // h2 acquires new lease (fencing h1's cached lease) and writes v2 + remote revocation
        s_v1.archive(2000).unwrap();
        let g_remote = GrantId([0x02; 16]);
        let a_remote = ActorId([0x03; 32]);
        h2.save_session(&s_v1).unwrap();
        h2.save_revocations(&[g_remote], &[a_remote]).unwrap();

        // Mount h1 back onto local_dir (which still has rev 1 and g_local):
        // - load_sessions takes rev 2 from Siphon
        // - load_revocations unions g_local + g_remote + a_remote
        // - save_session on h1 encounters EpochFenced once and automatically re-acquires lease
        let merged = KernelPersistence::open(local_dir.path())
            .unwrap()
            .with_siphon_volume(h1);
        let sessions = merged.load_sessions().unwrap();
        assert_eq!(sessions[&sid].rev, 2);

        let rev = merged.load_revocations().unwrap();
        assert!(rev.is_grant_revoked(g_local));
        assert!(rev.is_grant_revoked(g_remote));
        assert!(rev.is_actor_revoked(a_remote));

        let mut s_v3 = sessions[&sid].clone();
        s_v3.reopen(3000).unwrap();
        merged.save_session(&s_v3).unwrap();
        assert_eq!(h2.load_sessions().unwrap()[&sid].rev, 3);
    }

    #[test]
    fn persistence_roundtrips_content_addressed_artifacts_and_shares_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = KernelPersistence::open(dir.path()).unwrap();

        let payload = b"shared-artifact-payload";
        let hash_hex = blake3::hash(payload).to_hex().to_string();
        let sid_a = SessionId([0x11; 16]);
        let sid_b = SessionId([0x22; 16]);

        let meta_a = ArtifactMeta {
            hash_hex: hash_hex.clone(),
            session_id: sid_a,
            size_bytes: payload.len() as u64,
            mime: "application/octet-stream".to_string(),
            name: Some("a.bin".to_string()),
            created_ms: 1000,
        };
        let meta_b = ArtifactMeta {
            hash_hex: hash_hex.clone(),
            session_id: sid_b,
            size_bytes: payload.len() as u64,
            mime: "text/plain".to_string(),
            name: None,
            created_ms: 2000,
        };

        store.save_artifact(&meta_a, payload).unwrap();
        store.save_artifact(&meta_b, payload).unwrap();

        let artifacts_dir = dir.path().join(ARTIFACTS_DIR);
        let blob_path = artifacts_dir.join(format!("{hash_hex}.blob"));
        let meta_a_path = artifacts_dir.join(format!("{sid_a}_{hash_hex}.meta.o1"));
        let meta_b_path = artifacts_dir.join(format!("{sid_b}_{hash_hex}.meta.o1"));
        assert!(blob_path.is_file());
        assert!(meta_a_path.is_file());
        assert!(meta_b_path.is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&blob_path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(&meta_a_path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        let reopened = KernelPersistence::open(dir.path()).unwrap();
        let loaded = reopened.load_artifacts().unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get(&(sid_a, hash_hex.clone())), Some(&meta_a));
        assert_eq!(loaded.get(&(sid_b, hash_hex.clone())), Some(&meta_b));
        assert_eq!(reopened.read_artifact_bytes(&hash_hex).unwrap(), payload);

        let err = reopened.read_artifact_bytes("../bad").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn persistence_roundtrips_queue_items_ordered_by_created_ms() {
        use octoii_core::{DeliveryMode, ProcId, ProcInstance, QueueItemId, QueueItemStatus};

        let dir = tempfile::tempdir().unwrap();
        let store = KernelPersistence::open(dir.path()).unwrap();

        let sid = SessionId([0x11; 16]);
        let item_later = QueueItem {
            id: QueueItemId([0x02; 16]),
            session_id: sid,
            target: Some(ProcInstance {
                proc_id: ProcId([0x33; 16]),
                instance_gen: 1,
            }),
            sender: ActorId([0x44; 32]),
            text: "second".to_string(),
            mode: DeliveryMode::Enqueue,
            status: QueueItemStatus::Queued,
            created_ms: 2_000,
            delivered_ms: None,
            attribute_sender: false,
        };
        let item_earlier = QueueItem {
            id: QueueItemId([0x01; 16]),
            session_id: sid,
            target: None,
            sender: ActorId([0x44; 32]),
            text: "first".to_string(),
            mode: DeliveryMode::Steer,
            status: QueueItemStatus::Delivered,
            created_ms: 1_000,
            delivered_ms: Some(1_100),
            attribute_sender: false,
        };

        store.save_queue_item(&item_later).unwrap();
        store.save_queue_item(&item_earlier).unwrap();

        let item_path = dir
            .path()
            .join(QUEUE_DIR)
            .join(format!("{}_{}.o1", sid, item_earlier.id));
        assert!(item_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&item_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let reopened = KernelPersistence::open(dir.path()).unwrap();
        let loaded = reopened.load_queue_items().unwrap();
        assert_eq!(loaded, vec![item_earlier, item_later]);
    }
}
