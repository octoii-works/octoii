use std::{collections::BTreeMap, io, path::PathBuf, sync::Arc, time::Duration};

use bytes::Bytes;
use octoii_client::proc_os::ProcRpcError;
use octoii_client::profile::ScopeVerifier;
use octoii_client::ui_os::{ControlledArtifact, PaneRef};
use octoii_core::proc_kernel::{
    HostId, Kernel, KernelSnapshot, LocalProcState, ProcClaims, ProcId, ProcInstance, ProcPolicy,
    ProcRecord, SessionId, SessionRecord, WorkspaceRegistration,
};
use octoii_storage::{
    AdvanceOutcome, Cursor, HlcTimestamp, HostId as StoreHostId, OctoiiStore, ReadView, ScanOrder,
    SessionKey, SiphonVolumeStore, StoreError, Volume, WriteOp,
};
use octoii_term::TermCheckpoint;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use siphon_durable::Clock;
use siphon_store::{
    ChunkStore, DeviceRoster, Durability, PackStore, Permission, PersonalMembership, RefStore,
    ScopeId,
};

use super::files;

const SESSION_INDEX: &[u8] = b"agent-os/v1/sessions";
const ADMISSION_KEY: &[u8] = b"native-admission";
const WORKSPACES_FILE: &str = "workspace-registrations.json";
const LEASE_MS: u64 = Duration::from_secs(30).as_millis() as u64;
const WORKSPACE_RECORD_LIMIT: usize = 8 * 1024 * 1024;
const BINDING_RECORD_LIMIT: usize = 16 * 1024 * 1024;
const PAGE: usize = 256;

type Result<T> = std::result::Result<T, ProcRpcError>;
type Backend = SiphonVolumeStore<Arc<PackStore>, Arc<PackStore>, ScopeVerifier, PersonalMembership>;
type ScopeOpener =
    dyn Fn(ScopeId) -> octoii_runtime::Result<(octoii_runtime::ProcVolumeScope, DeviceRoster)>;

pub(super) struct ProcStore {
    volumes: OctoiiStore<Backend>,
    open_scope: Box<ScopeOpener>,
    pack: Arc<PackStore>,
    catalog_open: bool,
    private: PathBuf,
    bindings: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ProcCredentialRecord {
    pub(super) digest: [u8; 32],
    pub(super) claims: ProcClaims,
}

#[derive(Deserialize, Serialize)]
pub(super) struct LocalBinding {
    pub(super) state: LocalProcState,
    pub(super) pgid: i32,
    pub(super) credential: Option<ProcCredentialRecord>,
    pub(super) parser: Option<TermCheckpoint>,
}

impl ProcStore {
    pub(super) async fn open(profile: &crate::LocalProfile) -> Result<Self> {
        let private = profile.directory().join("proc.v1");
        files::private_directory(&private).map_err(host_error)?;
        if private
            .join("volumes/volumes.v1")
            .try_exists()
            .map_err(host_error)?
        {
            return Err(invalid_store(
                "the local Proc volume image requires migration before opening the Siphon backend",
            ));
        }
        let bindings = private.join("pty");
        files::private_directory(&bindings).map_err(host_error)?;
        let pack_path = private.join("pack");
        files::private_directory(&pack_path).map_err(host_error)?;
        let pack = Arc::new(PackStore::open(pack_path).map_err(host_error)?);
        let authority = StoreHostId(profile.authority_id().0);
        let clock = profile.clock();
        let node_id = u32::from_be_bytes(*profile.device_id().0.first_chunk().unwrap());
        let mut backend = Backend::daemon_writer(authority, move || HlcTimestamp {
            physical_ms: clock.now_ms(),
            logical: 0,
            node_id,
        });
        backend.attach_local_pack(pack.clone());
        let mut store = Self {
            volumes: OctoiiStore::daemon_writer(backend, authority),
            open_scope: Box::new(
                profile
                    .proc_volume_opener(&private, pack.clone())
                    .map_err(host_error)?,
            ),
            pack,
            catalog_open: false,
            private,
            bindings,
        };
        let catalog = ScopeId(store.volumes.volume_id(Volume::Catalog).0);
        if store
            .pack
            .get_ref(catalog)
            .await
            .map_err(host_error)?
            .is_some()
        {
            store.open_catalog().await?;
        }
        for session in store.load_session_index().await? {
            store.enroll(Volume::Session(session.0)).await?;
        }
        Ok(store)
    }

    async fn open_catalog(&mut self) -> Result<()> {
        if !self.catalog_open {
            self.enroll(Volume::Catalog).await?;
            self.catalog_open = true;
        }
        Ok(())
    }

    async fn enroll(&mut self, volume: Volume) -> Result<()> {
        let id = ScopeId(self.volumes.volume_id(volume).0);
        let (scope, roster) = (self.open_scope)(id).map_err(host_error)?;
        let roster_id = roster.id().map_err(host_error)?;
        let encoded = Bytes::from(roster.encode().map_err(host_error)?);
        self.pack
            .put_batch(&[(roster_id, encoded)], Durability::FullSync)
            .await
            .map_err(host_error)?;
        let inbox_writers = roster
            .devices
            .iter()
            .filter(|(_, device)| device.permissions.contains(&Permission::Write))
            .map(|(id, _)| *id)
            .collect();
        let backend = self.volumes.substrate_mut();
        backend.enroll(volume, scope, inbox_writers)?;
        backend.update_backup_roster(roster)?;
        self.volumes.open_volume(volume).await?;
        Ok(())
    }

    pub(super) fn load_workspaces(&self) -> Result<Vec<WorkspaceRegistration>> {
        files::read(&self.private.join(WORKSPACES_FILE), WORKSPACE_RECORD_LIMIT)
            .map_err(host_error)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(host_error))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub(super) fn write_workspaces(&self, workspaces: &[WorkspaceRegistration]) -> Result<()> {
        let bytes = serde_json::to_vec(workspaces).map_err(host_error)?;
        files::publish(&self.private.join(WORKSPACES_FILE), &bytes).map_err(host_error)
    }

    pub(super) async fn load_session_index(&self) -> Result<Vec<SessionId>> {
        if !self.catalog_open {
            return Ok(Vec::new());
        }
        let catalog = self
            .volumes
            .open_view(Volume::Catalog)
            .await
            .map_err(ProcRpcError::Store)?;
        catalog
            .get(SESSION_INDEX)
            .await
            .map_err(ProcRpcError::Store)?
            .map(|bytes| decode(&bytes))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    pub(super) async fn load_sessions(&self) -> Result<Vec<SessionRecord>> {
        let mut sessions = Vec::new();
        for id in self.load_session_index().await? {
            let view = self
                .volumes
                .open_view(Volume::Session(id.0))
                .await
                .map_err(ProcRpcError::Store)?;
            let bytes = view
                .get(&SessionKey::Meta.encode())
                .await
                .map_err(ProcRpcError::Store)?
                .ok_or_else(|| invalid_store("catalog points to a missing Session record"))?;
            let session: SessionRecord = decode(&bytes)?;
            if session.id != id {
                return Err(invalid_store("Session record is in the wrong volume"));
            }
            sessions.push(session);
        }
        Ok(sessions)
    }

    pub(super) async fn load_kernel(&self, host: HostId) -> Result<Kernel> {
        let workspaces = self.load_workspaces()?;
        let sessions = self.load_sessions().await?;
        let mut processes = Vec::new();
        let mut policies = Vec::new();
        let mut stopping = Vec::new();
        let mut next_display = 1;
        for session in &sessions {
            let view = self
                .volumes
                .open_view(Volume::Session(session.id.0))
                .await
                .map_err(ProcRpcError::Store)?;
            let mut after = None;
            loop {
                let page = view
                    .scan_prefix(b"procs/", ScanOrder::Asc, after.as_deref(), PAGE)
                    .await
                    .map_err(ProcRpcError::Store)?;
                for (key, payload) in page.entries {
                    let proc: ProcRecord = decode(&payload)?;
                    if proc.session_id != session.id || key != SessionKey::Proc(proc.id.0).encode()
                    {
                        return Err(invalid_store("Proc record is in the wrong row or volume"));
                    }
                    let key = SessionKey::Driver {
                        proc: proc.id.0,
                        key: ADMISSION_KEY,
                    }
                    .encode();
                    let payload = view
                        .get(&key)
                        .await
                        .map_err(ProcRpcError::Store)?
                        .ok_or_else(|| invalid_store("missing Proc driver admission record"))?;
                    let admission: StoredAdmission = decode(&payload)?;
                    if admission.policy.instance != proc.instance() {
                        return Err(invalid_store(
                            "Proc admission record is for a different instance",
                        ));
                    }
                    if admission.stopping {
                        stopping.push(proc.instance());
                    }
                    if let Some(ordinal) = proc
                        .display_ref
                        .strip_prefix('p')
                        .and_then(|value| value.parse::<u64>().ok())
                    {
                        next_display = next_display.max(
                            ordinal
                                .checked_add(1)
                                .ok_or_else(|| invalid_store("Proc ordinal is exhausted"))?,
                        );
                    }
                    policies.push(admission.policy);
                    processes.push(proc);
                }
                after = page.next_cursor;
                if after.is_none() {
                    break;
                }
            }
        }
        Kernel::rehydrate(KernelSnapshot {
            host,
            next_display,
            workspaces,
            sessions,
            processes,
            policies,
            stopping,
        })
        .map_err(ProcRpcError::Gate)
    }

    pub(super) async fn write_session(&mut self, session: &SessionRecord) -> Result<()> {
        let volume = Volume::Session(session.id.0);
        self.open_catalog().await?;
        self.enroll(volume).await?;
        self.commit(volume, vec![put(SessionKey::Meta.encode(), session)?])
            .await?;
        let mut ids = self.load_session_index().await?;
        if !ids.contains(&session.id) {
            ids.push(session.id);
            self.commit(
                Volume::Catalog,
                vec![put(Bytes::from_static(SESSION_INDEX), &ids)?],
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn write_procs(
        &self,
        old: &KernelSnapshot,
        new: &KernelSnapshot,
    ) -> Result<()> {
        let before: BTreeMap<_, _> = old
            .processes
            .iter()
            .map(|record| (record.instance(), record))
            .collect();
        let before_policies = policies(old);
        let current_policies = policies(new);
        let mut writes = BTreeMap::<SessionId, Vec<WriteOp>>::new();
        // Persist a cascade's spawner fence first. No stop effects start until all writes complete.
        let first = new
            .processes
            .iter()
            .filter(|record| {
                let instance = record.instance();
                new.stopping.contains(&instance) && !old.stopping.contains(&instance)
            })
            .min_by_key(|record| record.depth())
            .map(ProcRecord::instance);
        let mut first_session = None;
        for record in &new.processes {
            let instance = record.instance();
            let policy = current_policies
                .get(&instance)
                .ok_or_else(|| invalid_store("missing Proc admission policy"))?;
            let stopping = new.stopping.contains(&instance);
            let unchanged = before.get(&instance) == Some(&record)
                && before_policies.get(&instance) == Some(policy)
                && old.stopping.contains(&instance) == stopping;
            if unchanged {
                continue;
            }
            if Some(instance) == first {
                first_session = Some(record.session_id);
            }
            let rows = writes.entry(record.session_id).or_default();
            rows.push(put(SessionKey::Proc(record.id.0).encode(), record)?);
            if !before.contains_key(&instance) {
                let artifact_id = record.id.to_string();
                let title = format!("Process {}", record.display_ref);
                let artifact = HostArtifact {
                    owner: instance,
                    title,
                    text: format!(
                        "Process {}\nSession {}\nDriver {:?}\nAccess {:?}\n",
                        record.display_ref, record.session_id, record.driver, record.access_mode
                    ),
                };
                let key = SessionKey::Artifact(artifact_id.as_bytes()).encode();
                rows.push(WriteOp::ExpectAbsent { key: key.clone() });
                rows.push(put(key, &artifact)?);
            }
            rows.push(put(
                SessionKey::Driver {
                    proc: record.id.0,
                    key: ADMISSION_KEY,
                }
                .encode(),
                &StoredAdmission {
                    policy: (*policy).clone(),
                    stopping,
                },
            )?);
        }
        if let Some(session) = first_session
            && let Some(rows) = writes.remove(&session)
        {
            self.commit(Volume::Session(session.0), rows).await?;
        }
        for (session, ops) in writes {
            self.commit(Volume::Session(session.0), ops).await?;
        }
        Ok(())
    }

    pub(super) async fn controlled_artifact(
        &self,
        session_id: SessionId,
        artifact_id: &str,
    ) -> Result<Option<ControlledArtifact>> {
        let volume = Volume::Session(session_id.0);
        let view = self.volumes.open_view(volume).await?;
        let key = SessionKey::Artifact(artifact_id.as_bytes()).encode();
        let Some(data) = view.get(&key).await? else {
            return Ok(None);
        };
        let row: HostArtifact = decode(&data)?;
        Ok(Some(ControlledArtifact {
            pane: PaneRef {
                artifact_id: artifact_id.into(),
                session_id,
                owner: row.owner,
                source_cursor: view.cursor().clone(),
            },
            title: row.title,
            text: row.text,
        }))
    }

    pub(super) async fn verifies_cursor(&self, session: SessionId, from: &Cursor) -> Result<bool> {
        let advanced = self
            .volumes
            .advance(Volume::Session(session.0), from)
            .await?;
        Ok(matches!(
            advanced,
            AdvanceOutcome::UpToDate | AdvanceOutcome::Advanced(_)
        ))
    }

    async fn commit(&self, volume: Volume, writes: Vec<WriteOp>) -> Result<()> {
        let lease = self
            .volumes
            .acquire_lease(volume, LEASE_MS)
            .await
            .map_err(ProcRpcError::Store)?;
        let view = self
            .volumes
            .open_view(volume)
            .await
            .map_err(ProcRpcError::Store)?;
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await
            .map_err(ProcRpcError::Store)?;
        Ok(())
    }

    fn binding_path(&self, proc: ProcId) -> PathBuf {
        self.bindings.join(proc.to_string())
    }

    pub(super) fn load_binding(&self, proc: ProcId) -> Result<Option<LocalBinding>> {
        files::read(&self.binding_path(proc), BINDING_RECORD_LIMIT)
            .map_err(host_error)?
            .map(|bytes| decode(&bytes))
            .transpose()
    }

    pub(super) fn write_binding(&self, binding: &LocalBinding) -> Result<()> {
        let bytes = postcard::to_stdvec(binding).map_err(host_error)?;
        files::publish(&self.binding_path(binding.state.instance.proc_id), &bytes)
            .map_err(host_error)
    }
}

#[derive(Deserialize, Serialize)]
struct HostArtifact {
    owner: ProcInstance,
    title: String,
    text: String,
}

#[derive(Deserialize, Serialize)]
struct StoredAdmission {
    policy: ProcPolicy,
    stopping: bool,
}

fn policies(snapshot: &KernelSnapshot) -> BTreeMap<ProcInstance, &ProcPolicy> {
    snapshot
        .policies
        .iter()
        .map(|policy| (policy.instance, policy))
        .collect()
}

fn put(key: Bytes, value: &impl Serialize) -> Result<WriteOp> {
    let value = postcard::to_stdvec(value).map_err(host_error)?;
    Ok(WriteOp::Put {
        key,
        value: Bytes::from(value),
        blobs: Vec::new(),
    })
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let (value, remaining) = postcard::take_from_bytes(bytes).map_err(host_error)?;
    if !remaining.is_empty() {
        return Err(invalid_store("unexpected trailing Proc data"));
    }
    Ok(value)
}

fn invalid_store(reason: &str) -> ProcRpcError {
    ProcRpcError::Store(StoreError::InvalidOperation {
        reason: reason.into(),
    })
}

pub(super) fn host_error(error: impl std::fmt::Display) -> ProcRpcError {
    ProcRpcError::Host {
        message: error.to_string(),
    }
}

pub(super) fn service_error(error: ProcRpcError) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::proc_kernel::{WorkspaceId, WorkspaceIdentity};

    #[tokio::test]
    async fn proc_store_reopens_catalog_and_sessions_from_the_signed_pack() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let host = HostId(profile.device_id().0);
        let thread_rosters = profile.current_rosters().unwrap();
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
        let mut store = ProcStore::open(&profile).await.unwrap();
        store.write_workspaces(&[workspace]).unwrap();
        store.write_session(&session).await.unwrap();
        let scope = ScopeId(store.volumes.volume_id(Volume::Session(session.id.0)).0);
        let head = store.pack.get_ref(scope).await.unwrap().unwrap();
        assert_eq!(head.writer, profile.device_id());
        assert!(head.auth_ref.is_some());
        assert!(head.lease.is_some());
        assert_eq!(profile.current_rosters().unwrap(), thread_rosters);
        drop(store);
        drop(profile);

        let profile = crate::LocalProfile::open(directory.path()).await.unwrap();
        let store = ProcStore::open(&profile).await.unwrap();
        assert_eq!(store.pack.get_ref(scope).await.unwrap(), Some(head));
        let kernel = store.load_kernel(host).await.unwrap();
        assert_eq!(kernel.sessions().collect::<Vec<_>>(), [&session]);
    }

    #[tokio::test]
    async fn opening_with_a_local_volume_image_preserves_it_and_requires_migration() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let private = profile.directory().join("proc.v1");
        let legacy = private.join("volumes");
        files::private_directory(&private).unwrap();
        files::private_directory(&legacy).unwrap();
        let image = legacy.join("volumes.v1");
        std::fs::write(&image, b"existing image").unwrap();

        assert!(matches!(
            ProcStore::open(&profile).await,
            Err(ProcRpcError::Store(StoreError::InvalidOperation { reason }))
                if reason.contains("requires migration")
        ));
        assert_eq!(std::fs::read(image).unwrap(), b"existing image");
        assert!(!private.join("pack").exists());
    }
}
