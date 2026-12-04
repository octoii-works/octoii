use std::{collections::BTreeMap, io, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use bytes::Bytes;
use octoii_client::proc_os::ProcRpcError;
use octoii_client::profile::ScopeVerifier;
use octoii_client::ui_os::{ControlledArtifact, PaneRef};
use octoii_core::proc_kernel::{
    HostId, Kernel, KernelSnapshot, LocalProcState, ProcClaims, ProcId, ProcInstance, ProcPolicy,
    ProcRecord, SessionId, SessionRecord, TranscriptPage, WorkspaceRegistration,
};
use octoii_storage::{
    AdvanceOutcome, Alarm, Cursor, HlcTimestamp, HostId as StoreHostId, OctoiiStore, OutboxMessage,
    ReadView, ScanOrder, ScanPage, SessionKey, SiphonVolumeStore, StoreError, Volume,
    VolumePrivacy, WriteOp,
    native::{Engine, NativeSiphon, NativeVolumeStore, VolumeReadAccess},
};
use octoii_term::TermCheckpoint;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use siphon_durable::Clock;
use siphon_store::{
    ChunkStore, DeviceRoster, Durability, PackStore, Permission, PersonalMembership, RefStore,
    ScopeId,
};

use super::files;

use {
    octoii_core::proc_kernel::{
        DispatchId, DriverKind, MessageRole, NoticeKind, TranscriptContent, TranscriptItem,
    },
    octoii_storage::{FenceState, LeaseGuard},
};

const SESSION_INDEX: &[u8] = b"agent-os/v1/sessions";
const ADMISSION_KEY: &[u8] = b"native-admission";
const WORKSPACES_FILE: &str = "workspace-registrations.json";
const LEASE_MS: u64 = Duration::from_secs(30).as_millis() as u64;
const WORKSPACE_RECORD_LIMIT: usize = 8 * 1024 * 1024;
const BINDING_RECORD_LIMIT: usize = 16 * 1024 * 1024;
const PAGE: usize = 256;

type Result<T> = std::result::Result<T, ProcRpcError>;
#[path = "volume_backend.rs"]
mod volume_backend;
use volume_backend::Backend;

type RustBackend =
    SiphonVolumeStore<Arc<PackStore>, Arc<PackStore>, ScopeVerifier, PersonalMembership>;
type ScopeOpener =
    dyn Fn(ScopeId) -> octoii_runtime::Result<(octoii_runtime::ProcVolumeScope, DeviceRoster)>;
type NativeOpener =
    dyn Fn([u8; 16]) -> octoii_runtime::Result<octoii_runtime::ProcVolumeCredentials>;

enum ProcPack {
    Rust {
        pack: Arc<PackStore>,
        open_scope: Box<ScopeOpener>,
    },
    Native {
        engine: Rc<Engine>,
        open_scope: Box<NativeOpener>,
    },
}

pub(super) struct ProcStore {
    volumes: OctoiiStore<Backend>,
    pack: ProcPack,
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
        let native = configured_native_library()?;
        Self::open_with_library(profile, native.as_ref()).await
    }

    async fn open_with_library(
        profile: &crate::LocalProfile,
        native: Option<&NativeSiphon>,
    ) -> Result<Self> {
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
        let authority = StoreHostId(profile.authority_id().0);
        let (backend, pack) = if let Some(native) = native {
            let engine = Rc::new(native.open(&pack_path).map_err(host_error)?);
            let backend = Backend::Native(Box::new(
                NativeVolumeStore::new(engine.clone()).map_err(host_error)?,
            ));
            let open_scope = Box::new(
                profile
                    .proc_native_enrollment(&private)
                    .map_err(host_error)?,
            );
            (backend, ProcPack::Native { engine, open_scope })
        } else {
            let pack = Arc::new(PackStore::open(pack_path).map_err(host_error)?);
            let clock = profile.clock();
            let node_id = u32::from_be_bytes(*profile.device_id().0.first_chunk().unwrap());
            let mut backend = RustBackend::daemon_writer(authority, move || HlcTimestamp {
                physical_ms: clock.now_ms(),
                logical: 0,
                node_id,
            });
            backend.attach_local_pack(pack.clone());
            let open_scope = Box::new(
                profile
                    .proc_volume_opener(&private, pack.clone())
                    .map_err(host_error)?,
            );
            (
                Backend::Rust(Box::new(backend)),
                ProcPack::Rust { pack, open_scope },
            )
        };
        let mut store = Self {
            volumes: OctoiiStore::daemon_writer(backend, authority),
            pack,
            catalog_open: false,
            private,
            bindings,
        };
        let catalog = ScopeId(store.volumes.volume_id(Volume::Catalog).0);
        let catalog_exists = match &store.pack {
            ProcPack::Rust { pack, .. } => {
                pack.get_ref(catalog).await.map_err(host_error)?.is_some()
            }
            ProcPack::Native { engine, .. } => engine
                .head(catalog.0)
                .map_err(host_error)?
                .await
                .map_err(host_error)?
                .is_some(),
        };
        if catalog_exists {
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
        match (&self.pack, self.volumes.substrate_mut()) {
            (ProcPack::Rust { pack, open_scope }, Backend::Rust(backend)) => {
                let (scope, roster) = open_scope(id).map_err(host_error)?;
                let roster_id = roster.id().map_err(host_error)?;
                let encoded = Bytes::from(roster.encode().map_err(host_error)?);
                pack.put_batch(&[(roster_id, encoded)], Durability::FullSync)
                    .await
                    .map_err(host_error)?;
                let inbox_writers = roster
                    .devices
                    .iter()
                    .filter(|(_, device)| device.permissions.contains(&Permission::Write))
                    .map(|(id, _)| *id)
                    .collect();
                backend.enroll(volume, scope, inbox_writers)?;
                backend.update_backup_roster(roster)?;
            }
            (ProcPack::Native { open_scope, .. }, Backend::Native(backend)) => {
                let grant = open_scope(id.0).map_err(host_error)?;
                let spec = volume.spec(StoreHostId(grant.authority));
                backend.enroll(
                    spec.clone(),
                    VolumeReadAccess {
                        volume: spec.id,
                        authority: grant.authority,
                        trusted_roster: grant.trusted_roster,
                        device: grant.device,
                        recipient_secret: &grant.recipient_secret,
                        roster: &grant.roster,
                        envelope: &grant.envelope,
                        strict: spec.privacy == VolumePrivacy::Strict,
                    },
                    Some(&grant.signer),
                )?;
            }
            _ => return Err(invalid_store("Proc pack and storage backend do not match")),
        }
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

    pub(super) async fn reserve_dispatch(
        &self,
        proc: &ProcRecord,
        prompt: &str,
        delivery: Option<&OutboxMessage>,
    ) -> Result<PendingDispatch> {
        let id = delivery.map_or_else(
            || DispatchId(rand::random()),
            |row| DispatchId(row.dispatch_id),
        );
        let volume = Volume::Session(proc.session_id.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let record = DispatchRecord {
            owner: proc.instance(),
            digest: *blake3::hash(prompt.as_bytes()).as_bytes(),
            epoch: lease.epoch,
            status: None,
        };
        let dispatch = SessionKey::Dispatch(id.0).encode();
        let pending = pending_key(proc.id);
        let mut writes = vec![
            WriteOp::ExpectAbsent {
                key: dispatch.clone(),
            },
            WriteOp::ExpectAbsent {
                key: pending.clone(),
            },
            put(dispatch, &record)?,
            put(pending, &id)?,
        ];
        if let Some(delivery) = delivery {
            if delivery.target != proc.session_id.0 || delivery.recipient != proc.id.0 {
                return Err(invalid_store("queued input targets a different Proc"));
            }
            let key = SessionKey::ReadyDelivery(id.0).encode();
            let encoded = postcard::to_stdvec(delivery).map_err(host_error)?;
            writes.push(WriteOp::ExpectHash {
                key: key.clone(),
                blake3: *blake3::hash(&encoded).as_bytes(),
            });
            writes.push(WriteOp::Delete { key });
        }
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await?;
        Ok(PendingDispatch { id, lease })
    }

    pub(super) async fn enqueue_input(&self, message: &OutboxMessage) -> Result<()> {
        let lease = self
            .volumes
            .acquire_lease(Volume::Session(message.source), LEASE_MS)
            .await?;
        self.volumes.enqueue_outbox(&lease, message).await?;
        Ok(())
    }

    pub(super) async fn schedule_wake(&self, alarm: &Alarm) -> Result<()> {
        let lease = self
            .volumes
            .acquire_lease(Volume::Session(alarm.message.source), LEASE_MS)
            .await?;
        self.volumes.schedule_alarm(&lease, alarm).await?;
        Ok(())
    }

    pub(super) async fn fire_alarm(&self, alarm: &Alarm) -> Result<()> {
        let source = alarm.message.source;
        let lease = self
            .volumes
            .acquire_lease(Volume::Session(source), LEASE_MS)
            .await?;
        self.volumes
            .fire_alarm(source, alarm.message.dispatch_id, &lease)
            .await?;
        Ok(())
    }

    pub(super) async fn relay_input(&self, message: &OutboxMessage) -> Result<()> {
        let source = self
            .volumes
            .acquire_lease(Volume::Session(message.source), LEASE_MS)
            .await?;
        let target = self
            .volumes
            .acquire_lease(Volume::Session(message.target), LEASE_MS)
            .await?;
        self.volumes
            .deliver_outbox(message.source, message.dispatch_id, &source, &target)
            .await?;
        Ok(())
    }

    pub(super) async fn scan_delivery_queue(
        &self,
        session: SessionId,
        prefix: &[u8],
        after: Option<&[u8]>,
    ) -> Result<ScanPage> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let page = view.scan_prefix(prefix, ScanOrder::Asc, after, 16).await?;
        if let Some(blob) = page.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob }.into());
        }
        Ok(page)
    }

    pub(super) async fn maintain_dispatch(
        &self,
        dispatch: &mut PendingDispatch,
        now_ms: u64,
    ) -> Result<()> {
        match self.volumes.lease_time(&dispatch.lease).await {
            Ok(_) => {}
            Err(StoreError::EpochFenced(FenceState::Held {
                holder,
                epoch,
                expires_hlc,
            })) if dispatch.lease.epoch == epoch && dispatch.lease.holder == holder => {
                // Another Proc under the same Session renewed the live lease.
                dispatch.lease.expires_hlc = expires_hlc;
            }
            Err(error) => return Err(error.into()),
        }
        if dispatch.lease.expires_hlc.physical_ms <= now_ms.saturating_add(9_000) {
            dispatch.lease = self.volumes.renew_lease(&dispatch.lease, LEASE_MS).await?;
        }
        Ok(())
    }

    pub(super) async fn finish_dispatch(
        &self,
        proc: &ProcRecord,
        dispatch: &PendingDispatch,
        status: NoticeKind,
        items: &[TranscriptItem],
    ) -> Result<()> {
        let volume = Volume::Session(proc.session_id.0);
        let view = self.volumes.open_view(volume).await?;
        self.close_dispatch(proc, dispatch, status, items, &view)
            .await
    }

    pub(super) async fn reconcile_dispatch(&self, proc: &ProcRecord) -> Result<()> {
        let volume = Volume::Session(proc.session_id.0);
        let view = self.volumes.open_view(volume).await?;
        let Some(id) = view.get(&pending_key(proc.id)).await? else {
            return Ok(());
        };
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        self.finish_dispatch(
            proc,
            &PendingDispatch {
                id: decode(&id)?,
                lease,
            },
            NoticeKind::Unknown,
            &[],
        )
        .await
    }

    async fn close_dispatch(
        &self,
        proc: &ProcRecord,
        dispatch: &PendingDispatch,
        status: NoticeKind,
        items: &[TranscriptItem],
        view: &impl ReadView,
    ) -> Result<()> {
        let key = SessionKey::Dispatch(dispatch.id.0).encode();
        let pending = pending_key(proc.id);
        let wire = view
            .get(&key)
            .await?
            .ok_or_else(|| invalid_store("missing Proc dispatch reservation"))?;
        let mut record: DispatchRecord = decode(&wire)?;
        if record.owner != proc.instance()
            || record.status.is_some()
            || (record.epoch != dispatch.lease.epoch && status != NoticeKind::Unknown)
        {
            return Err(invalid_store(
                "Proc dispatch reservation does not authorize this outcome",
            ));
        }
        record.status = Some(status);
        let mut writes = vec![
            WriteOp::ExpectHash {
                key: pending.clone(),
                blake3: *blake3::hash(&postcard::to_stdvec(&dispatch.id).map_err(host_error)?)
                    .as_bytes(),
            },
            WriteOp::ExpectHash {
                key: key.clone(),
                blake3: *blake3::hash(&wire).as_bytes(),
            },
            WriteOp::Delete { key: pending },
            put(key, &record)?,
        ];
        if !items.is_empty() {
            let last_seq =
                Self::append_transcript(proc, dispatch.id, items, view, &mut writes).await?;
            if proc.driver == DriverKind::Builtin && status == NoticeKind::Completed {
                let answer = items
                    .iter()
                    .rev()
                    .find_map(|item| match &item.content {
                        TranscriptContent::Message {
                            role: MessageRole::Assistant,
                            markdown,
                        } => Some(Bytes::copy_from_slice(markdown.as_bytes())),
                        _ => None,
                    })
                    .unwrap_or_default();
                writes.extend(
                    self.volumes
                        .builtin_completion_ops(view, proc.id.0, last_seq, answer)
                        .await?,
                );
            }
        }
        self.volumes
            .commit(
                Volume::Session(proc.session_id.0),
                &dispatch.lease,
                Some(view.cursor()),
                writes,
            )
            .await?;
        Ok(())
    }

    async fn append_transcript(
        proc: &ProcRecord,
        id: DispatchId,
        items: &[TranscriptItem],
        view: &impl ReadView,
        writes: &mut Vec<WriteOp>,
    ) -> Result<u64> {
        let prefix = SessionKey::log_prefix(proc.id.0);
        let tail = view.scan_prefix(&prefix, ScanOrder::Desc, None, 1).await?;
        if let Some(blob) = tail.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob }.into());
        }
        let mut seq = match tail.entries.first() {
            Some((key, _)) => match SessionKey::decode(key) {
                Some(SessionKey::Log { proc: id, seq }) if id == proc.id.0 => seq,
                _ => return Err(invalid_store("invalid Proc transcript tail")),
            },
            None => 0,
        };
        for item in items {
            if item.dispatch_id != Some(id) {
                return Err(invalid_store("transcript item belongs to another dispatch"));
            }
            seq = seq
                .checked_add(1)
                .ok_or_else(|| invalid_store("Proc log sequence exhausted"))?;
            writes.push(put(
                SessionKey::Log {
                    proc: proc.id.0,
                    seq,
                }
                .encode(),
                item,
            )?);
        }
        Ok(seq)
    }

    pub(super) async fn can_read_session(&self, session: SessionId) -> bool {
        self.volumes
            .open_view(Volume::Session(session.0))
            .await
            .is_ok()
    }

    pub(super) async fn builtin_context(&self, proc: &ProcRecord) -> Result<Option<String>> {
        self.volumes
            .builtin_context(proc.session_id.0, proc.id.0)
            .await?
            .map(|bytes| String::from_utf8(bytes.to_vec()).map_err(host_error))
            .transpose()
    }

    pub(super) async fn rewind_builtin(&self, proc: &ProcRecord, checkpoint: u64) -> Result<()> {
        let lease = self
            .volumes
            .acquire_lease(Volume::Session(proc.session_id.0), LEASE_MS)
            .await?;
        self.volumes
            .rewind_builtin(proc.session_id.0, proc.id.0, checkpoint, &lease)
            .await?;
        Ok(())
    }

    pub(super) async fn transcript(
        &self,
        proc: &ProcRecord,
        after: Option<u64>,
    ) -> Result<TranscriptPage> {
        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        let prefix = SessionKey::log_prefix(proc.id.0);
        let after = after.map(|seq| {
            SessionKey::Log {
                proc: proc.id.0,
                seq,
            }
            .encode()
        });
        let page = view
            .scan_prefix(&prefix, ScanOrder::Asc, after.as_deref(), 16)
            .await?;
        let items = page
            .entries
            .into_iter()
            .map(|(key, value)| {
                let Some(SessionKey::Log { proc: id, seq }) = SessionKey::decode(&key) else {
                    return Err(invalid_store("invalid Proc transcript key"));
                };
                if id != proc.id.0 {
                    return Err(invalid_store("transcript key belongs to another Proc"));
                }
                Ok((seq, decode(&value)?))
            })
            .collect::<Result<Vec<_>>>()?;
        let cold_gap = page.cold_gap.is_some();
        let next_after = if page.next_cursor.is_some() || cold_gap {
            items.last().map(|(seq, _)| *seq)
        } else {
            None
        };
        Ok(TranscriptPage {
            items,
            next_after,
            cold_gap,
        })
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

fn configured_native_library() -> Result<Option<NativeSiphon>> {
    match (
        std::env::var_os("OCTOII_SIPHON_LIBRARY"),
        std::env::var_os("OCTOII_SIPHON_SHA256"),
    ) {
        (None, None) => Ok(None),
        (Some(path), Some(digest)) => {
            let digest = digest
                .to_str()
                .ok_or_else(|| invalid_store("native Siphon digest must be hexadecimal"))?;
            let mut sha256 = [0; 32];
            hex::decode_to_slice(digest, &mut sha256).map_err(host_error)?;
            NativeSiphon::load_verified(std::path::Path::new(&path), sha256)
                .map(Some)
                .map_err(host_error)
        }
        _ => Err(invalid_store(
            "configure both OCTOII_SIPHON_LIBRARY and OCTOII_SIPHON_SHA256",
        )),
    }
}

pub(super) struct PendingDispatch {
    pub(super) id: DispatchId,
    lease: LeaseGuard,
}

#[derive(Deserialize, Serialize)]
struct DispatchRecord {
    owner: ProcInstance,
    digest: [u8; 32],
    epoch: u64,
    status: Option<NoticeKind>,
}

fn pending_key(proc: ProcId) -> Bytes {
    SessionKey::Driver {
        proc: proc.0,
        key: b"pending-dispatch",
    }
    .encode()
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

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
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
        let ProcPack::Rust { pack, .. } = &store.pack else {
            panic!("expected a Rust pack")
        };
        let head = pack.get_ref(scope).await.unwrap().unwrap();
        assert_eq!(head.writer, profile.device_id());
        assert!(head.auth_ref.is_some());
        assert!(head.lease.is_some());
        assert_eq!(profile.current_rosters().unwrap(), thread_rosters);
        drop(store);
        drop(profile);

        let profile = crate::LocalProfile::open(directory.path()).await.unwrap();
        let store = ProcStore::open(&profile).await.unwrap();
        let ProcPack::Rust { pack, .. } = &store.pack else {
            panic!("expected a Rust pack")
        };
        assert_eq!(pack.get_ref(scope).await.unwrap(), Some(head));
        let kernel = store.load_kernel(host).await.unwrap();
        assert_eq!(kernel.sessions().collect::<Vec<_>>(), [&session]);
    }

    #[tokio::test]
    #[ignore = "requires a built siphon-ffi shared library"]
    async fn native_proc_store_reads_and_updates_an_existing_signed_pack() {
        use sha2::{Digest, Sha256};

        let file = std::path::PathBuf::from(std::env::var_os("SIPHON_FFI_TEST_LIBRARY").unwrap());
        let digest = Sha256::digest(std::fs::read(&file).unwrap()).into();
        let library = NativeSiphon::load_verified(&file, digest).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let host = HostId(profile.device_id().0);
        let workspace = WorkspaceRegistration {
            id: WorkspaceId([81; 16]),
            root: directory.path().into(),
            generation: 1,
            identity: WorkspaceIdentity {
                device: 1,
                inode: 2,
            },
        };
        let original = SessionRecord {
            id: SessionId([82; 16]),
            workspace: workspace.id,
            title: "Rust pack".into(),
            created_ms: 1,
        };
        let added = SessionRecord {
            id: SessionId([83; 16]),
            workspace: workspace.id,
            title: "Native ABI".into(),
            created_ms: 2,
        };
        let mut legacy = ProcStore::open_with_library(&profile, None).await.unwrap();
        legacy.write_workspaces(&[workspace]).unwrap();
        legacy.write_session(&original).await.unwrap();
        drop(legacy);

        let mut native = ProcStore::open_with_library(&profile, Some(&library))
            .await
            .unwrap();
        assert_eq!(
            native
                .load_kernel(host)
                .await
                .unwrap()
                .sessions()
                .collect::<Vec<_>>(),
            [&original]
        );
        native.write_session(&added).await.unwrap();
        drop(native);

        let legacy = ProcStore::open_with_library(&profile, None).await.unwrap();
        assert_eq!(
            legacy
                .load_kernel(host)
                .await
                .unwrap()
                .sessions()
                .collect::<Vec<_>>(),
            [&original, &added]
        );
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
