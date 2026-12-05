use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use bytes::Bytes;
use octoii_client::ui_os::{ControlledBlock, PaneRef, RecordedFile};
use octoii_client::{
    desktop_reader::{
        DesktopReadGrant, DesktopVolume, PACK_DIR, PROFILE_DIR, READER_DIR, RECIPIENT_FILE,
    },
    proc_os::ProcRpcError,
};
use octoii_core::proc_kernel::{
    BlockKind, BlockRef, DiffLineKind, DiffRef, HostId, Kernel, KernelSnapshot, LocalProcState,
    ProcClaims, ProcId, ProcInstance, ProcPolicy, ProcRecord, SessionId, SessionRecord,
    TranscriptPage, WorkspaceRegistration,
};
use octoii_storage::{
    AdvanceOutcome, Alarm, CATALOG_SESSION_INDEX, Cursor, HostId as StoreHostId, OctoiiStore,
    OutboxMessage, ReadView, ScanOrder, ScanPage, SessionKey, StoreError, Volume, VolumeId,
    VolumePrivacy, WriteOp,
    native::{
        AuthenticatedHubTransport, NativeSiphon, NativeVolumeStore, VolumeReadAccess,
        load_pack_library,
    },
};
use octoii_term::TermCheckpoint;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::files;
use hub_endpoints::HubEndpoints;

mod approvals;
mod display_scenes;
mod exec_receipts;
pub(super) use exec_receipts::RemoteExitProjection;
mod exec_authority;
pub(super) use exec_authority::ExecOrigin;
mod pty_snapshots;

type HubRoute = dyn Fn(VolumeId) -> io::Result<Option<HubTransport>>;

pub(super) struct HubTransport(pub(super) Box<dyn AuthenticatedHubTransport>);

impl AuthenticatedHubTransport for HubTransport {
    fn exchange(&mut self, request: &[u8]) -> io::Result<Vec<u8>> {
        self.0.exchange(request)
    }
}
mod hub_endpoints;

#[derive(Deserialize, Serialize)]
pub(super) struct QueuedInput {
    pub(super) target: ProcInstance,
    pub(super) text: Option<String>,
}

use {
    octoii_core::proc_kernel::{
        DispatchId, DriverKind, MessageRole, NoticeKind, TranscriptContent, TranscriptItem,
    },
    octoii_storage::{FenceState, LeaseGuard},
};

const ADMISSION_KEY: &[u8] = b"native-admission";
const WORKSPACES_FILE: &str = "workspace-registrations.json";
const LEASE_MS: u64 = Duration::from_secs(30).as_millis() as u64;
const WORKSPACE_RECORD_LIMIT: usize = 8 * 1024 * 1024;
const BINDING_RECORD_LIMIT: usize = 16 * 1024 * 1024;
const PAGE: usize = 256;

type Result<T> = std::result::Result<T, ProcRpcError>;
type NativeOpener =
    dyn Fn([u8; 16]) -> octoii_runtime::Result<octoii_runtime::ProcVolumeCredentials>;
type ReadIssuer = dyn Fn(&octoii_runtime::ProcVolumeCredentials) -> io::Result<DesktopReadGrant>;

pub(super) struct ProcStore {
    volumes: OctoiiStore<NativeVolumeStore>,
    exec_replicas: Option<exec_authority::ExecReplicas>,
    hub_route: Box<HubRoute>,
    hub_approvers: BTreeMap<SessionId, Vec<[u8; 32]>>,
    open_scope: Box<NativeOpener>,
    issue_desktop_read: Box<ReadIssuer>,
    desktop_grants: PathBuf,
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
        let endpoints =
            HubEndpoints::load(&profile.directory().join(PROFILE_DIR)).map_err(host_error)?;
        Self::open_with_hub_route(
            profile,
            Box::new(move |id| {
                endpoints
                    .transport(id)
                    .map(|route| route.map(|transport| HubTransport(Box::new(transport))))
            }),
        )
        .await
    }

    pub(super) async fn open_with_hub_route(
        profile: &crate::LocalProfile,
        hub_route: Box<HubRoute>,
    ) -> Result<Self> {
        let private = profile.directory().join(PROFILE_DIR);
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
        let native = configured_native_library()?;
        let bindings = private.join("pty");
        files::private_directory(&bindings).map_err(host_error)?;
        let pack_path = private.join(PACK_DIR);
        files::private_directory(&pack_path).map_err(host_error)?;
        let authority = StoreHostId(profile.authority_id().0);
        let engine = Rc::new(native.open(&pack_path).map_err(host_error)?);
        let backend = NativeVolumeStore::new(engine).map_err(host_error)?;
        let exec_replicas =
            exec_authority::ExecReplicas::open(profile, &native, &private, &*hub_route)?;
        let open_scope = Box::new(
            profile
                .proc_native_enrollment(&private)
                .map_err(host_error)?,
        );
        let desktop_grants = private.join(READER_DIR);
        files::private_directory(&desktop_grants).map_err(host_error)?;
        let recipient_path = desktop_grants.join(RECIPIENT_FILE);
        let read_recipient = match files::read(&recipient_path, 64).map_err(host_error)? {
            Some(record) => {
                let ([owner, recipient], []) = record.as_chunks::<32>() else {
                    return Err(invalid_store("invalid desktop reader identity"));
                };
                if owner != &authority.0 {
                    return Err(ProcRpcError::Unauthorized);
                }
                *recipient
            }
            None => {
                let recipient = rand::random::<[u8; 32]>();
                files::publish(&recipient_path, &[authority.0, recipient].concat())
                    .map_err(host_error)?;
                recipient
            }
        };
        let mut store = Self {
            volumes: OctoiiStore::daemon_writer(backend, authority),
            exec_replicas,
            hub_route,
            hub_approvers: BTreeMap::new(),
            open_scope,
            issue_desktop_read: Box::new(profile.desktop_read_issuer(read_recipient)),
            desktop_grants,
            private,
            bindings,
        };
        store.enroll(DesktopVolume::Catalog).await?;
        store.enroll(DesktopVolume::Memory).await?;
        for session in store.load_session_index().await? {
            store.enroll(DesktopVolume::Session(session)).await?;
        }
        Ok(store)
    }

    async fn enroll(&mut self, desktop_volume: DesktopVolume) -> Result<()> {
        let volume = desktop_volume.volume();
        let id = self.volumes.volume_id(volume);
        let grant = (self.open_scope)(id.0).map_err(host_error)?;
        let spec = volume.spec(StoreHostId(grant.authority));
        let access = VolumeReadAccess {
            volume: id,
            authority: grant.authority,
            trusted_roster: grant.trusted_roster,
            device: grant.device,
            recipient_secret: &grant.recipient_secret,
            rosters: &grant.rosters,
            envelopes: &grant.envelopes,
            strict: spec.privacy == VolumePrivacy::Strict,
        };
        let backend = self.volumes.substrate_mut();
        match (self.hub_route)(id).map_err(host_error)? {
            Some(transport) => {
                backend.enroll_hub_writer(spec, access, &grant.signer, transport)?;
                if let DesktopVolume::Session(session) = desktop_volume {
                    self.hub_approvers
                        .insert(session, grant.inbox_signers().map_err(host_error)?);
                }
            }
            None => backend.enroll(spec, access, Some(&grant.signer))?,
        }
        // Opening a Hub writer's volume refreshes its verified replica first.
        self.volumes.open_volume(volume).await?;
        let delegation = (self.issue_desktop_read)(&grant).map_err(host_error)?;
        let bytes = postcard::to_stdvec(&delegation).map_err(host_error)?;
        files::publish(&self.desktop_grants.join(desktop_volume.record()), &bytes)
            .map_err(host_error)?;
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
        let catalog = self
            .volumes
            .open_view(Volume::Catalog)
            .await
            .map_err(ProcRpcError::Store)?;
        catalog
            .get(CATALOG_SESSION_INDEX)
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
        self.enroll(DesktopVolume::Session(session.id)).await?;
        self.commit(volume, vec![put(SessionKey::Meta.encode(), session)?])
            .await?;
        let mut ids = self.load_session_index().await?;
        if !ids.contains(&session.id) {
            ids.push(session.id);
            self.commit(
                Volume::Catalog,
                vec![put(Bytes::from_static(CATALOG_SESSION_INDEX), &ids)?],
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
    ) -> Result<Option<ControlledBlock>> {
        let volume = Volume::Session(session_id.0);
        let view = self.volumes.open_view(volume).await?;
        let key = SessionKey::Artifact(artifact_id.as_bytes()).encode();
        let Some(data) = view.get(&key).await? else {
            return Ok(None);
        };
        let row: HostArtifact = decode(&data)?;
        let kind = BlockKind::Artifact(artifact_id.into());
        Ok(Some(ControlledBlock {
            pane: PaneRef {
                block: BlockRef::for_kind(session_id, &kind),
                kind,
                owner: row.owner,
                source_cursor: view.cursor().clone(),
                recorded: None,
            },
            title: row.title,
            text: Some(row.text),
        }))
    }

    pub(super) async fn controlled_proc_block(
        &self,
        proc: &ProcRecord,
        kind: BlockKind,
    ) -> Result<ControlledBlock> {
        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        Ok(ControlledBlock {
            title: proc
                .alias
                .clone()
                .unwrap_or_else(|| proc.display_ref.clone()),
            pane: PaneRef {
                block: BlockRef::for_kind(proc.session_id, &kind),
                kind,
                owner: proc.instance(),
                source_cursor: view.cursor().clone(),
                recorded: None,
            },
            text: None,
        })
    }

    pub(super) async fn controlled_recording(
        &self,
        proc: &ProcRecord,
        diff: &RecordedFile,
        render_file: bool,
    ) -> Result<Option<ControlledBlock>> {
        use octoii_core::proc_kernel::WorkStep;
        use std::fmt::Write;

        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        let key = SessionKey::Log {
            proc: proc.id.0,
            seq: diff.seq,
        }
        .encode();
        let Some(wire) = view.get(&key).await? else {
            return Ok(None);
        };
        let item: TranscriptItem = decode(&wire)?;
        let TranscriptContent::WorkStep(WorkStep::FileEdit { files, .. }) = item.content else {
            return Ok(None);
        };
        let Some(file) = files.into_iter().find(|file| file.path == diff.path) else {
            return Ok(None);
        };
        if render_file {
            use octoii_core::proc_kernel::FileRef;
            let Some(patch) = file.patch else {
                return Ok(None);
            };
            let kind = BlockKind::File(FileRef {
                path: file.path.clone(),
                revision: Some(format!("{}:{}", proc.id, diff.seq)),
            });
            return Ok(Some(ControlledBlock {
                pane: PaneRef {
                    block: BlockRef::for_kind(proc.session_id, &kind),
                    kind,
                    owner: proc.instance(),
                    source_cursor: view.cursor().clone(),
                    recorded: Some(diff.clone()),
                },
                title: file.path,
                text: Some(patch.after),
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
        Ok(Some(ControlledBlock {
            pane: PaneRef {
                block: BlockRef::recorded_diff(proc.session_id, proc.id, diff.seq, &diff.path),
                kind,
                owner: proc.instance(),
                source_cursor: view.cursor().clone(),
                recorded: Some(diff.clone()),
            },
            title: file.path,
            text: Some(text),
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
        checkout_generation: u64,
    ) -> Result<PendingDispatch> {
        let id = delivery.map_or_else(
            || DispatchId(rand::random()),
            |row| DispatchId(row.dispatch_id),
        );
        let volume = Volume::Session(proc.session_id.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let approved_until = if let Some(delivery) = delivery {
            self.verify_approved_dispatch(
                delivery,
                prompt,
                proc,
                checkout_generation,
                &lease,
                &view,
            )
            .await?
        } else {
            None
        };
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
        Ok(PendingDispatch {
            id,
            lease,
            approved_until,
        })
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

    pub(super) async fn maintain_dispatch(&self, dispatch: &mut PendingDispatch) -> Result<()> {
        let trusted_time = match self.volumes.lease_time(&dispatch.lease).await {
            Ok(now) => now,
            Err(StoreError::EpochFenced(FenceState::Held {
                holder,
                epoch,
                expires_hlc,
            })) if dispatch.lease.epoch == epoch && dispatch.lease.holder == holder => {
                // Another Proc under the same Session renewed the live lease.
                dispatch.lease.expires_hlc = expires_hlc;
                self.volumes.lease_time(&dispatch.lease).await?
            }
            Err(error) => return Err(error.into()),
        };
        if dispatch.lease.expires_hlc.physical_ms <= trusted_time.physical_ms.saturating_add(9_000)
        {
            dispatch.lease = self.volumes.renew_lease(&dispatch.lease, LEASE_MS).await?;
        }
        Ok(())
    }

    pub(super) async fn check_dispatch_start(&self, dispatch: &mut PendingDispatch) -> Result<()> {
        if let Some(deadline) = dispatch.approved_until {
            self.maintain_dispatch(dispatch).await?;
            if self.volumes.lease_time(&dispatch.lease).await?.physical_ms >= deadline {
                return Err(octoii_core::proc_kernel::GateError::Expired.into());
            }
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
        if status == NoticeKind::Expired {
            let mut expired = dispatch.clone();
            expired.lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
            let view = self.volumes.open_view(volume).await?;
            return self
                .close_dispatch(proc, &expired, status, items, &view)
                .await;
        }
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
                approved_until: None,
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
            || (record.epoch != dispatch.lease.epoch
                && !matches!(status, NoticeKind::Unknown | NoticeKind::Expired))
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
        writes.extend(approvals::settlement(view, dispatch.id, proc, status).await?);
        let mut transcript_end = None;
        if !items.is_empty() {
            let last_seq =
                Self::append_transcript(proc, dispatch.id, items, view, &mut writes).await?;
            transcript_end = Some(last_seq);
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
        let hot_tail = u64::from(SessionKey::log_archive_policy().hot_tail_keys);
        if transcript_end.is_some_and(|last_seq| last_seq > hot_tail)
            && let Err(error) = self
                .volumes
                .seal_transcript(proc.session_id.0, proc.id.0, &dispatch.lease)
                .await
        {
            // Dispatch completion already committed. Later runs can retry sealing.
            tracing::warn!(proc = %proc.id, %error, "could not seal the Proc transcript");
        }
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
        if !proc.driver.has_transcript() {
            return Ok(TranscriptPage {
                items: Vec::new(),
                next_after: None,
                cold_gap: false,
            });
        }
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

    pub(super) fn binding_path(&self, proc: ProcId) -> PathBuf {
        self.bindings.join(proc.to_string())
    }

    pub(super) fn load_binding(&self, proc: ProcId) -> Result<Option<LocalBinding>> {
        files::read(&self.binding_path(proc), BINDING_RECORD_LIMIT)
            .map_err(host_error)?
            .map(|bytes| decode(&bytes))
            .transpose()
    }

    pub(super) fn write_binding(&self, binding: &LocalBinding) -> Result<()> {
        Self::write_binding_at(&self.binding_path(binding.state.instance.proc_id), binding)
    }

    pub(super) fn write_binding_at(path: &Path, binding: &LocalBinding) -> Result<()> {
        let bytes = postcard::to_stdvec(binding).map_err(host_error)?;
        files::publish(path, &bytes).map_err(host_error)
    }
}

fn configured_native_library() -> Result<NativeSiphon> {
    load_pack_library(&std::env::current_exe().map_err(host_error)?)
        .map_err(|error| host_error(format_args!("cannot load pinned Siphon library: {error}")))
}

#[derive(Clone)]
pub(super) struct PendingDispatch {
    pub(super) id: DispatchId,
    lease: LeaseGuard,
    pub(super) approved_until: Option<u64>,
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
    use std::net::{Ipv4Addr, TcpListener};

    use super::*;
    use octoii_client::desktop_reader::DesktopReader;
    use octoii_core::proc_kernel::{WorkspaceId, WorkspaceIdentity};
    use octoii_storage::{UnsupportedOperation, VolumeReader};

    #[tokio::test]
    async fn file_and_diff_bind_to_the_exact_committed_recording() {
        use octoii_client::ui_os::{AnchoredDraft, CiteRange};
        use octoii_core::proc_kernel::{
            AccessMode, AccountSource, DiffLine, FileEdit, FilePatch, ItemId, ProcKind, ProcState,
            RunId, StepState, TranscriptKey, WorkMode, WorkStep,
        };

        let directory = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let mut store = ProcStore::open(&profile).await.unwrap();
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
            alias: None,
            kind: ProcKind::Agent,
            spawned_by: None,
            host: HostId(profile.device_id().0),
            driver: DriverKind::Builtin,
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
        let item = TranscriptItem {
            key: TranscriptKey {
                run_id: RunId("run".into()),
                item_id: ItemId("edit".into()),
            },
            dispatch_id: None,
            revision: 1,
            content: TranscriptContent::WorkStep(WorkStep::FileEdit {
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
                state: StepState::Completed,
                unified_patch: None,
            }),
        };
        let key = SessionKey::Log {
            proc: proc.id.0,
            seq: file.seq,
        }
        .encode();
        store
            .commit(Volume::Session(session.0), vec![put(key, &item).unwrap()])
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
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let host = HostId(profile.device_id().0);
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
        let scope = store.volumes.volume_id(Volume::Session(session.id.0));
        let observer = configured_native_library()
            .unwrap()
            .open_read_only(&directory.path().join("proc.v1/pack"))
            .unwrap();
        let wire = observer.head(scope.0).unwrap().await.unwrap().unwrap();
        let head = wire.as_slice().to_vec();
        drop(store);
        drop(profile);

        let profile = crate::LocalProfile::open(directory.path()).await.unwrap();
        let store = ProcStore::open(&profile).await.unwrap();
        let wire = observer.head(scope.0).unwrap().await.unwrap().unwrap();
        assert_eq!(wire.as_slice(), head);
        let kernel = store.load_kernel(host).await.unwrap();
        assert_eq!(kernel.sessions().collect::<Vec<_>>(), [&session]);
        drop(store);

        let reader =
            DesktopReader::open(directory.path(), configured_native_library().unwrap()).unwrap();
        let snapshot = reader.workbench(profile.clock().now_ms()).await.unwrap();
        assert_eq!(snapshot.sessions, std::slice::from_ref(&session));
        assert!(snapshot.pending[&session.id].is_empty());
        let authorized = reader
            .open_volume(DesktopVolume::Session(session.id))
            .unwrap();
        assert!(reader.open_volume(DesktopVolume::Memory).is_ok());
        assert!(matches!(
            authorized
                .open_view(authorized.volume_id(Volume::Secrets))
                .await,
            Err(StoreError::Unauthorized)
        ));
        assert!(
            reader
                .open_volume(DesktopVolume::Session(SessionId([99; 16])))
                .is_err()
        );
        let grants = directory.path().join(PROFILE_DIR).join(READER_DIR);
        assert!(!grants.join("secrets").exists());
        let valid = grants.join(DesktopVolume::Session(session.id).record());
        files::publish(
            &valid,
            &std::fs::read(grants.join(DesktopVolume::Catalog.record())).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            reader.open_volume(DesktopVolume::Session(session.id)),
            Err(octoii_client::desktop_reader::Error::Store(
                StoreError::IntegrityViolation(_)
            ))
        ));
    }

    #[tokio::test]
    async fn unavailable_hub_blocks_daemon_open_but_cached_desktop_grant_still_reads() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let store = ProcStore::open(&profile).await.unwrap();
        let catalog = store.volumes.volume_id(Volume::Catalog);
        let sessions = Vec::<SessionId>::new();
        store
            .commit(
                Volume::Catalog,
                vec![put(Bytes::from_static(CATALOG_SESSION_INDEX), &sessions).unwrap()],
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

        assert!(matches!(
            ProcStore::open(&profile).await,
            Err(ProcRpcError::Store(StoreError::Unsupported {
                operation: UnsupportedOperation::Sync,
            }))
        ));
        let reader =
            DesktopReader::open(directory.path(), configured_native_library().unwrap()).unwrap();
        let cache = reader.open_volume(DesktopVolume::Catalog).unwrap();
        let view = cache.open_view(catalog).await.unwrap();
        let value = view.get(CATALOG_SESSION_INDEX).await.unwrap().unwrap();
        assert_eq!(decode::<Vec<SessionId>>(&value).unwrap(), sessions);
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
