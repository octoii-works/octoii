use crate::error::DaemonError;
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use bytes::Bytes;
use octoii_protocol::window::{MountedBlock, PaneRef, RecordedFile};
use octoii_storage::grant::{
    PACK_DIR, PROFILE_DIR, READER_DIR, RECIPIENT_FILE, ReadGrant, ScopedVolume,
};
use octoii_storage::{
    AdvanceOutcome, Alarm, HostId as StoreHostId, OctoiiStore, OutboxMessage, ReadView, ScanOrder,
    ScanPage, StoreError, Volume, VolumeId, VolumePrivacy, WriteOp,
    codec::{RecordSchema, VersionedRecord, decode_record, encode_record},
    keys::{ADMISSION_KEY, CATALOG_SESSION_INDEX, PENDING_DISPATCH_KEY, StoreKey},
    native::{
        AuthenticatedHubTransport, NativeSiphon, NativeVolumeStore, VolumeReadAccess,
        load_pack_library,
    },
};
use octoii_term::TermCheckpoint;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use {
    crate::exec::LocalProcState,
    octoii_core::{
        BlockKind, BlockRef, DiffLineKind, DiffRef, HostId, Kernel, KernelSnapshot, ProcClaims,
        ProcId, ProcInstance, ProcPolicy, ProcRecord, SessionId, SessionRecord,
        WorkspaceRegistration,
    },
    octoii_protocol::syscall::EntryPage,
};

pub(crate) mod files;
use hub_endpoints::HubEndpoints;

mod approvals;
mod schedules;
pub(crate) use schedules::{ActiveScheduleRun, SESSION_SCHEDULE_LIMIT, StoredSchedule};
mod artifacts;
mod browser_evidence;
pub(crate) use browser_evidence::CaptureProvenance;
pub(crate) mod dispatch_log;
mod entries;
mod exec_receipts;
mod host_catalog;
mod memory;
mod operator_approvals;
mod preferences;
pub(crate) mod records;
mod roster_revocation;
mod sessions;
pub(crate) use sessions::SessionProcs;
mod window_scenes;
pub(crate) use exec_receipts::RemoteExitProjection;
pub(crate) mod exec_authority;
pub(crate) use exec_authority::{ExecOrigin, ExecReplicas};
mod pty_snapshots;

type HubRoute = dyn Fn(VolumeId) -> io::Result<Option<HubTransport>>;

pub(crate) struct HubTransport(pub(crate) Box<dyn AuthenticatedHubTransport>);

impl AuthenticatedHubTransport for HubTransport {
    fn exchange(&mut self, request: &[u8]) -> io::Result<Vec<u8>> {
        self.0.exchange(request)
    }
}
mod hub_endpoints;

#[derive(Deserialize, Serialize)]
pub(crate) struct QueuedInput {
    pub(crate) target: ProcInstance,
    pub(crate) text: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ScheduledInput {
    pub(crate) id: octoii_core::schedule::ScheduleId,
    pub(crate) fresh: bool,
}

impl VersionedRecord for QueuedInput {
    const SCHEMA_TAG: u16 = 0x1000;
}

impl VersionedRecord for ScheduledInput {
    const SCHEMA_TAG: u16 = 0x1001;
}

use {
    octoii_core::{DispatchId, DriverKind, EntryBody, MessageRole, NoticeKind, ProcEntry},
    octoii_storage::{FenceState, LeaseGuard},
};

const WORKSPACES_FILE: &str = "workspace-registrations.json";
const LEASE_MS: u64 = Duration::from_secs(30).as_millis() as u64;
const WORKSPACE_RECORD_LIMIT: usize = 8 * 1024 * 1024;
const BINDING_RECORD_LIMIT: usize = 16 * 1024 * 1024;
const PAGE: usize = 256;

type Result<T> = std::result::Result<T, DaemonError>;
type ReadIssuer = dyn Fn(&octoii_runtime::ProcVolumeCredentials) -> io::Result<ReadGrant>;

pub(crate) struct StateStore {
    volumes: OctoiiStore<NativeVolumeStore>,
    storage_authority: StoreHostId,
    #[cfg(test)]
    pub(crate) proc_write_fault: std::cell::RefCell<Option<(SessionId, StoreError, bool)>>,
    exec_replicas: Option<Rc<ExecReplicas>>,
    hub_route: Box<HubRoute>,
    hub_approvers: BTreeMap<SessionId, Vec<[u8; 32]>>,
    enrollment: octoii_runtime::profile::NativeEnrollment,
    roster_retry_ms: u64,
    memory: memory::MemoryMaintenance,
    issue_desktop_read: Box<ReadIssuer>,
    read_grants: PathBuf,
    private: PathBuf,
    bindings: PathBuf,
}

pub(crate) struct SessionStore {
    session: SessionId,
    volumes: OctoiiStore<NativeVolumeStore>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ProcCredentialRecord {
    pub(crate) digest: [u8; 32],
    pub(crate) claims: ProcClaims,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct LocalBinding {
    pub(crate) state: LocalProcState,
    pub(crate) pgid: i32,
    pub(crate) credential: Option<ProcCredentialRecord>,
    pub(crate) parser: Option<TermCheckpoint>,
}

impl VersionedRecord for LocalBinding {
    const SCHEMA_TAG: u16 = 0x1002;
}

impl StateStore {
    pub(crate) async fn browser_block(
        &self,
        session: SessionId,
        kind: BlockKind,
        owner: ProcInstance,
        browser: octoii_protocol::browser::BrowserPane,
    ) -> Result<MountedBlock> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        Ok(MountedBlock {
            pane: PaneRef {
                block: BlockRef::for_kind(session, &kind),
                kind,
                owner,
                source_cursor: octoii_client::wire_storage::volume_cursor(view.cursor()),
                recorded: None,
            },
            title: "Browser".into(),
            text: None,
            browser: Some(Box::new(browser)),
            browser_evidence: None,
        })
    }

    pub(crate) async fn record_browser_citation(
        &self,
        target: &ProcRecord,
        text: String,
    ) -> Result<octoii_protocol::window::AnchoredDraft> {
        use octoii_protocol::window::{AnchoredDraft, CiteRange};

        let session = target.session_id;
        let id = format!("browser-cite-{}", hex::encode(rand::random::<[u8; 16]>()));
        let key = StoreKey::Artifact(id.as_bytes()).encode();
        let end = u32::try_from(text.len()).map_err(host_error)?;
        let artifact = HostArtifact {
            owner: target.instance(),
            title: "Browser citation".into(),
            text,
        };
        self.commit(
            Volume::Session(session.0),
            vec![
                WriteOp::ExpectAbsent { key: key.clone() },
                put(key, &artifact)?,
            ],
        )
        .await?;
        let block = self
            .controlled_artifact(session, &id)
            .await?
            .ok_or_else(|| invalid_store("browser citation unavailable"))?;
        AnchoredDraft::cite(&block, CiteRange { start: 0, end })
            .ok_or_else(|| invalid_store("invalid browser citation"))
    }

    pub(crate) async fn controlled_artifact(
        &self,
        session_id: SessionId,
        artifact_id: &str,
    ) -> Result<Option<MountedBlock>> {
        let volume = Volume::Session(session_id.0);
        let view = self.volumes.open_view(volume).await?;
        let key = StoreKey::Artifact(artifact_id.as_bytes()).encode();
        let (owner, title, text) = if let Some(data) = view.get(&key).await? {
            let row: HostArtifact = decode(&data)?;
            (row.owner, row.title, row.text)
        } else {
            let mut digest = [0; 32];
            if hex::decode_to_slice(artifact_id, &mut digest).is_err() {
                return Ok(None);
            }
            let Some(manifest) = self.artifact_manifest(session_id, digest, false).await? else {
                return Ok(None);
            };
            let title = format!("Artifact · {} bytes", manifest.pointer.size);
            let text = format!(
                "octoii proc read {}/artifact:{}",
                manifest.pointer.origin,
                hex::encode(manifest.pointer.digest),
            );
            (manifest.owner, title, text)
        };
        let kind = BlockKind::Artifact(artifact_id.into());
        let block = BlockRef::for_kind(session_id, &kind);
        let browser_evidence = self.browser_evidence(block).await?.map(Box::new);
        Ok(Some(MountedBlock {
            pane: PaneRef {
                block,
                kind,
                owner,
                source_cursor: octoii_client::wire_storage::volume_cursor(view.cursor()),
                recorded: None,
            },
            title,
            text: Some(text),
            browser: None,
            browser_evidence,
        }))
    }

    pub(crate) async fn controlled_proc_block(
        &self,
        proc: &ProcRecord,
        kind: BlockKind,
    ) -> Result<MountedBlock> {
        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        Ok(MountedBlock {
            title: proc
                .name
                .clone()
                .unwrap_or_else(|| proc.display_ref.clone()),
            pane: PaneRef {
                block: BlockRef::for_kind(proc.session_id, &kind),
                kind,
                owner: proc.instance(),
                source_cursor: octoii_client::wire_storage::volume_cursor(view.cursor()),
                recorded: None,
            },
            text: None,
            browser: None,
            browser_evidence: None,
        })
    }

    pub(crate) async fn recorded_message(
        &self,
        proc: &ProcRecord,
        seq: u64,
    ) -> Result<Option<String>> {
        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        let key = StoreKey::Log {
            proc: proc.id.0,
            seq,
        }
        .encode();
        let Some(wire) = view.get(&key).await? else {
            return Ok(None);
        };
        let item = records::PROC_ENTRY.decode(&wire)?;
        Ok(match item.body {
            EntryBody::Message { markdown, .. } => Some(markdown),
            _ => None,
        })
    }

    pub(crate) async fn controlled_recording(
        &self,
        proc: &ProcRecord,
        diff: &RecordedFile,
        render_file: bool,
    ) -> Result<Option<MountedBlock>> {
        use octoii_core::ProcAction;
        use std::fmt::Write;

        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        let key = StoreKey::Log {
            proc: proc.id.0,
            seq: diff.seq,
        }
        .encode();
        let Some(wire) = view.get(&key).await? else {
            return Ok(None);
        };
        let item = records::PROC_ENTRY.decode(&wire)?;
        let EntryBody::Action(ProcAction::FileEdit { files, .. }) = item.body else {
            return Ok(None);
        };
        let Some(file) = files.into_iter().find(|file| file.path == diff.path) else {
            return Ok(None);
        };
        if render_file {
            use octoii_core::FileRef;
            let Some(patch) = file.patch else {
                return Ok(None);
            };
            let kind = BlockKind::File(FileRef {
                path: file.path.clone(),
                revision: Some(format!("{}:{}", proc.id, diff.seq)),
            });
            return Ok(Some(MountedBlock {
                pane: PaneRef {
                    block: BlockRef::for_kind(proc.session_id, &kind),
                    kind,
                    owner: proc.instance(),
                    source_cursor: octoii_client::wire_storage::volume_cursor(view.cursor()),
                    recorded: Some(diff.clone()),
                },
                title: file.path,
                text: Some(patch.after),
                browser: None,
                browser_evidence: None,
            }));
        }
        let mut text = String::new();
        for line in file.lines {
            let prefix = match line.kind {
                DiffLineKind::Added => '+',
                DiffLineKind::Removed => '-',
                DiffLineKind::Context => ' ',
            };
            writeln!(text, "{prefix}{}", line.text).expect("writing to String is infallible");
        }
        if text.is_empty()
            && let Some(patch) = file.patch
        {
            text = patch.after;
        }
        if text.is_empty() {
            return Ok(None);
        }
        let kind = BlockKind::Diff(file.diff.unwrap_or_else(|| DiffRef {
            path: file.path.clone(),
            base_revision: None,
            head_revision: None,
        }));
        Ok(Some(MountedBlock {
            pane: PaneRef {
                block: BlockRef::recorded_diff(proc.session_id, proc.id, diff.seq, &diff.path),
                kind,
                owner: proc.instance(),
                source_cursor: octoii_client::wire_storage::volume_cursor(view.cursor()),
                recorded: Some(diff.clone()),
            },
            title: file.path,
            text: Some(text),
            browser: None,
            browser_evidence: None,
        }))
    }

    pub(crate) fn hub_sessions(&self) -> impl Iterator<Item = (SessionId, bool)> + '_ {
        self.hub_approvers
            .keys()
            .copied()
            .map(|session| (session, false))
            .chain(
                self.exec_replicas
                    .iter()
                    .flat_map(|replicas| replicas.session_ids().map(|session| (session, true))),
            )
    }

    pub(crate) fn prepare_session_store(&mut self, session: SessionId) -> Result<SessionStore> {
        let id = self.volumes.volume_id(Volume::Session(session.0));
        let native = self.volumes.substrate_mut().session_volume(id)?;
        Ok(SessionStore {
            session,
            volumes: OctoiiStore::daemon_writer(native, self.storage_authority),
        })
    }

    pub(crate) fn exec_replicas(&self) -> Option<Rc<ExecReplicas>> {
        self.exec_replicas.clone()
    }

    pub(crate) fn prepare_hub_session_refresh(
        &mut self,
        session: SessionId,
        replica: bool,
    ) -> Result<impl Future<Output = Result<()>> + 'static> {
        let refresh = if replica {
            self.exec_replicas
                .as_ref()
                .ok_or_else(|| invalid_store("missing Session replica"))?
                .prepare_refresh(session)?
        } else {
            if !self.hub_approvers.contains_key(&session) {
                return Err(invalid_store("missing Hub Session writer"));
            }
            let id = self.volumes.volume_id(Volume::Session(session.0));
            self.volumes.substrate_mut().refresh_hub(id)
        };
        Ok(async move { Ok(refresh.await?) })
    }

    pub(crate) async fn verifies_cursor(
        &self,
        session: SessionId,
        from: &octoii_protocol::storage::VolumeCursor,
    ) -> Result<bool> {
        let volume = Volume::Session(session.0);
        let from =
            octoii_client::wire_storage::storage_cursor(from, self.volumes.volume_id(volume))?;
        let advanced = self.volumes.advance(volume, &from).await?;
        Ok(matches!(
            advanced,
            AdvanceOutcome::UpToDate | AdvanceOutcome::Advanced(_)
        ))
    }

    async fn commit(&self, volume: Volume, writes: Vec<WriteOp>) -> Result<()> {
        self.commit_with_epoch(volume, writes).await.map(drop)
    }

    async fn commit_with_epoch(&self, volume: Volume, writes: Vec<WriteOp>) -> Result<u64> {
        let lease = self
            .volumes
            .acquire_lease(volume, LEASE_MS)
            .await
            .map_err(DaemonError::Store)?;
        let view = self
            .volumes
            .open_view(volume)
            .await
            .map_err(DaemonError::Store)?;
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await
            .map_err(DaemonError::Store)?;
        Ok(lease.epoch)
    }

    pub(crate) fn binding_path(&self, proc: ProcId) -> PathBuf {
        self.bindings.join(proc.to_string())
    }

    pub(crate) fn load_binding(&self, proc: ProcId) -> Result<Option<LocalBinding>> {
        files::read(&self.binding_path(proc), BINDING_RECORD_LIMIT)
            .map_err(host_error)?
            .map(|bytes| decode(&bytes))
            .transpose()
    }

    pub(crate) fn write_binding_at(path: &Path, binding: &LocalBinding) -> Result<()> {
        let bytes = encode_record(binding)?;
        files::publish(path, &bytes).map_err(host_error)
    }
}

fn configured_native_library() -> Result<NativeSiphon> {
    load_pack_library(&std::env::current_exe().map_err(host_error)?)
        .map_err(|error| host_error(format_args!("cannot load pinned Siphon library: {error}")))
}

#[derive(Clone)]
pub(crate) struct PendingDispatch {
    pub(crate) id: DispatchId,
    lease: LeaseGuard,
    pub(crate) approved_until: Option<u64>,
}

#[derive(Deserialize, Serialize)]
struct DispatchRecord {
    owner: ProcInstance,
    digest: [u8; 32],
    epoch: u64,
    status: Option<NoticeKind>,
    objective: String,
    prior_taint: bool,
}

impl VersionedRecord for DispatchRecord {
    const SCHEMA_TAG: u16 = 0x1003;
}

fn pending_key(proc: ProcId) -> Bytes {
    StoreKey::Driver {
        proc: proc.0,
        key: PENDING_DISPATCH_KEY,
    }
    .encode()
}

#[derive(Deserialize, Serialize)]
struct HostArtifact {
    owner: ProcInstance,
    title: String,
    text: String,
}

impl VersionedRecord for HostArtifact {
    const SCHEMA_TAG: u16 = 0x1004;
}

#[derive(Deserialize, Serialize)]
struct StoredAdmission {
    policy: ProcPolicy,
    stopping: bool,
}

impl VersionedRecord for StoredAdmission {
    const SCHEMA_TAG: u16 = 0x1005;
}

fn policies(snapshot: &KernelSnapshot) -> BTreeMap<ProcInstance, &ProcPolicy> {
    snapshot
        .policies
        .iter()
        .map(|policy| (policy.instance, policy))
        .collect()
}

fn put(key: Bytes, value: &impl VersionedRecord) -> Result<WriteOp> {
    Ok(put_bytes(key, encode_record(value)?))
}

fn put_typed<T: Serialize + DeserializeOwned>(
    key: Bytes,
    schema: RecordSchema<T>,
    value: &T,
) -> Result<WriteOp> {
    Ok(put_bytes(key, schema.encode(value)?))
}

fn put_bytes(key: Bytes, value: Vec<u8>) -> WriteOp {
    WriteOp::Put {
        key,
        value: Bytes::from(value),
        blobs: Vec::new(),
    }
}

pub(crate) fn decode<T: VersionedRecord>(bytes: &[u8]) -> Result<T> {
    Ok(decode_record(bytes)?)
}

fn invalid_store(reason: &str) -> DaemonError {
    DaemonError::Store(StoreError::InvalidOperation {
        reason: reason.into(),
    })
}

pub(crate) fn host_error(error: impl std::fmt::Display) -> DaemonError {
    DaemonError::Host {
        message: error.to_string(),
    }
}

pub(crate) fn service_error(error: DaemonError) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener};

    use super::*;
    use octoii_client::scoped_reader::ScopedReader;
    use octoii_core::{WorkspaceId, WorkspaceIdentity};
    use octoii_storage::VolumeReader;

    #[tokio::test]
    async fn file_and_diff_bind_to_the_exact_committed_recording() {
        use octoii_core::{
            AccessMode, AccountSource, DiffLine, EntryId, EntryKey, ExecState, FileEdit, FilePatch,
            ProcAction, ProcKind, ProcState, RunId, WorkMode,
        };
        use octoii_protocol::window::{AnchoredDraft, CiteRange};

        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let mut store = StateStore::open(&profile).await.unwrap();
        let session = SessionId([8; 16]);
        store
            .write_session(&SessionRecord {
                id: session,
                workspace: WorkspaceId([7; 16]),
                title: "Recording".into(),
                created_ms: 1,
            })
            .await
            .unwrap();
        let proc = ProcRecord {
            id: ProcId([6; 16]),
            instance_gen: 2,
            session_id: session,
            display_ref: "p1".into(),
            name: None,
            depth: 0,
            budget: Default::default(),
            isolation: Default::default(),
            kind: ProcKind::Agent,
            spawned_by: None,
            host: profile.host_id(),
            driver: DriverKind::Builtin,
            provider_binding: None,
            account_source: AccountSource::Default,
            access_mode: AccessMode::Ask,
            work_mode: WorkMode::Execute,
            state: ProcState::Idle,
            cwd_hint: String::new(),
            created_ms: 1,
            exited_ms: None,
        };
        let file = RecordedFile {
            proc: proc.id,
            seq: 1,
            path: "src/widget.rs".into(),
        };
        let item = ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId("edit".into()),
            },
            dispatch_id: None,
            revision: 1,
            body: EntryBody::Action(ProcAction::FileEdit {
                files: vec![FileEdit {
                    path: file.path.clone(),
                    previous_path: None,
                    diff: None,
                    patch: Some(FilePatch {
                        before: Some("before".into()),
                        after: "after\n".into(),
                    }),
                    lines: vec![DiffLine {
                        kind: DiffLineKind::Added,
                        line: 1,
                        text: "after".into(),
                    }],
                }],
                state: ExecState::Completed,
                unified_patch: None,
            }),
        };
        let key = StoreKey::Log {
            proc: proc.id.0,
            seq: file.seq,
        }
        .encode();
        store
            .commit(
                Volume::Session(session.0),
                vec![put_typed(key, records::PROC_ENTRY, &item).unwrap()],
            )
            .await
            .unwrap();
        let diff = store
            .controlled_recording(&proc, &file, false)
            .await
            .unwrap()
            .unwrap();
        let contents = store
            .controlled_recording(&proc, &file, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(diff.text.as_deref(), Some("+after\n"));
        assert_eq!(contents.text.as_deref(), Some("after\n"));
        assert_ne!(contents.pane.block, diff.pane.block);
        let draft = AnchoredDraft::cite(&diff, CiteRange { start: 1, end: 6 }).unwrap();
        assert_eq!(draft.excerpt, "after");
        assert_eq!(draft.pane.recorded.as_ref(), Some(&file));
        let forged = RecordedFile {
            path: "src/other.rs".into(),
            ..file
        };
        assert!(
            store
                .controlled_recording(&proc, &forged, false)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn proc_store_reopens_catalog_and_sessions_from_the_signed_pack() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let host = profile.host_id();
        let workspace = WorkspaceRegistration {
            id: WorkspaceId([61; 16]),
            root: directory.path().into(),
            generation: 1,
            identity: WorkspaceIdentity {
                device: 1,
                inode: 2,
            },
        };
        let session = SessionRecord {
            id: SessionId([67; 16]),
            workspace: workspace.id,
            title: "Restart".into(),
            created_ms: 1,
        };
        let mut store = StateStore::open(&profile).await.unwrap();
        store.write_workspaces(&[workspace]).unwrap();
        store.write_session(&session).await.unwrap();
        let scope = store.volumes.volume_id(Volume::Session(session.id.0));
        let observer = configured_native_library()
            .unwrap()
            .open_read_only(&directory.path().join("proc.v1/pack"))
            .unwrap();
        let wire = observer.head(scope.0).unwrap().await.unwrap().unwrap();
        let head = wire.as_slice().to_vec();
        let credentials = profile.credential_store();
        drop(store);
        drop(profile);

        let profile = crate::LocalProfile::open(directory.path(), credentials)
            .await
            .unwrap();
        let store = StateStore::open(&profile).await.unwrap();
        let wire = observer.head(scope.0).unwrap().await.unwrap().unwrap();
        assert_eq!(wire.as_slice(), head);
        let kernel = store.load_kernel(host).await.unwrap();
        assert_eq!(kernel.sessions().collect::<Vec<_>>(), [&session]);
        drop(store);

        let reader =
            ScopedReader::open(directory.path(), configured_native_library().unwrap()).unwrap();
        let snapshot = reader
            .window_overview(profile.clock().now_ms())
            .await
            .unwrap();
        assert_eq!(snapshot.sessions, std::slice::from_ref(&session));
        assert!(snapshot.pending[&session.id].is_empty());
        let authorized = reader
            .open_volume(ScopedVolume::Session(session.id.0))
            .unwrap();
        assert!(reader.open_volume(ScopedVolume::Memory).is_ok());
        assert!(matches!(
            authorized
                .open_view(authorized.volume_id(Volume::Secrets))
                .await,
            Err(StoreError::Unauthorized)
        ));
        assert!(reader.open_volume(ScopedVolume::Session([99; 16])).is_err());
        let grants = directory.path().join(PROFILE_DIR).join(READER_DIR);
        assert!(!grants.join("secrets").exists());
        let valid = grants.join(ScopedVolume::Session(session.id.0).record());
        files::publish(
            &valid,
            &std::fs::read(grants.join(ScopedVolume::Catalog.record())).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            reader.open_volume(ScopedVolume::Session(session.id.0)),
            Err(octoii_client::scoped_reader::Error::Store(
                StoreError::IntegrityViolation(_)
            ))
        ));
    }

    #[tokio::test]
    async fn unavailable_hub_blocks_daemon_open_but_cached_desktop_grant_still_reads() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let store = StateStore::open(&profile).await.unwrap();
        let catalog = store.volumes.volume_id(Volume::Catalog);
        let sessions = Vec::<SessionId>::new();
        store
            .commit(
                Volume::Catalog,
                vec![
                    put_typed(
                        Bytes::from_static(CATALOG_SESSION_INDEX),
                        records::CATALOG_SESSION_INDEX,
                        &sessions,
                    )
                    .unwrap(),
                ],
            )
            .await
            .unwrap();
        drop(store);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let config = format!(
            r#"{{"{}":"https://{address}/sync"}}"#,
            hex::encode(catalog.0)
        );
        files::publish(
            &directory
                .path()
                .join(PROFILE_DIR)
                .join("hub-endpoints.json"),
            config.as_bytes(),
        )
        .unwrap();

        let error = StateStore::open(&profile)
            .await
            .err()
            .expect("offline Hub must block writer startup");
        assert!(
            matches!(error, DaemonError::Store(StoreError::Transient { .. })),
            "{error:?}"
        );
        let reader =
            ScopedReader::open(directory.path(), configured_native_library().unwrap()).unwrap();
        let cache = reader.open_volume(ScopedVolume::Catalog).unwrap();
        let view = cache.open_view(catalog).await.unwrap();
        let value = view.get(CATALOG_SESSION_INDEX).await.unwrap().unwrap();
        assert_eq!(
            records::CATALOG_SESSION_INDEX.decode(&value).unwrap(),
            sessions
        );
    }

    #[tokio::test]
    async fn opening_with_a_local_volume_image_preserves_it_and_requires_migration() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let private = profile.directory().join("proc.v1");
        let local_image_dir = private.join("volumes");
        files::private_directory(&private).unwrap();
        files::private_directory(&local_image_dir).unwrap();
        let image = local_image_dir.join("volumes.v1");
        std::fs::write(&image, b"existing image").unwrap();

        assert!(matches!(
            StateStore::open(&profile).await,
            Err(DaemonError::Store(StoreError::InvalidOperation { reason }))
                if reason.contains("requires migration")
        ));
        assert_eq!(std::fs::read(image).unwrap(), b"existing image");
        assert!(!private.join("pack").exists());
    }
}
