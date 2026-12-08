use std::{collections::BTreeMap, path::Path, rc::Rc};

use bytes::Bytes;
use octoii_core::{GateError, ProcPolicy, ProcRecord, SessionId, SessionRecord};
use octoii_runtime::{DeviceApprover, ExecReplicaGrant};
use octoii_storage::{
    InboxEntry, InboxStore, ReadView, StoreError, Volume, VolumeId, VolumeReader, VolumeWriter,
    keys::StoreKey,
};

use crate::exec_protocol::{ExecAuthority, ExecExit, ExecTarget};

use super::{
    ADMISSION_KEY, FenceState, HubRoute, LEASE_MS, LeaseGuard, NativeSiphon, NativeVolumeStore,
    Result, StateStore, StoreHostId, StoredAdmission, VolumeReadAccess, decode, files, host_error,
    invalid_store, put,
};

const REPLICA_CONFIG: &str = "exec-replicas.json";
// Allow a full v2 roster and envelope chain with hex and JSON overhead.
const CONFIG_LIMIT: usize = 6 * 1024 * 1024;
const MAX_REPLICAS: usize = 32;

pub(crate) struct ExecReplicas {
    volumes: BTreeMap<SessionId, VolumeId>,
    store: NativeVolumeStore,
    approver: DeviceApprover,
}

impl ExecReplicas {
    pub(crate) fn open(
        profile: &crate::LocalProfile,
        native: &NativeSiphon,
        private: &Path,
        hub_route: &HubRoute,
    ) -> Result<Option<Self>> {
        let Some(bytes) =
            files::read(&private.join(REPLICA_CONFIG), CONFIG_LIMIT).map_err(host_error)?
        else {
            return Ok(None);
        };
        let grants: Vec<ExecReplicaGrant> = serde_json::from_slice(&bytes).map_err(host_error)?;
        if grants.is_empty() {
            return Ok(None);
        }
        if grants.len() > MAX_REPLICAS {
            return Err(invalid_store("too many exec replicas"));
        }
        let root = private.join("exec-replica-pack");
        files::private_directory(&root).map_err(host_error)?;
        let engine = Rc::new(native.open(&root).map_err(host_error)?);
        let mut store = NativeVolumeStore::new(engine).map_err(host_error)?;
        let mut volumes = BTreeMap::new();
        for grant in grants {
            let mut authority = [0; 32];
            hex::decode_to_slice(&grant.authority, &mut authority).map_err(host_error)?;
            let authority = StoreHostId(authority);
            let volume = Volume::Session(grant.session.0);
            let id = volume.id(authority);
            if volumes.insert(grant.session, id).is_some() {
                return Err(invalid_store("duplicate Session exec replica"));
            }
            let grant = profile
                .exec_replica_credentials(&grant, id.0)
                .map_err(host_error)?;
            let access = VolumeReadAccess {
                volume: id,
                authority: grant.authority,
                trusted_roster: grant.trusted_roster,
                device: grant.device,
                recipient_seed: &grant.recipient_seed,
                rosters: &grant.rosters,
                envelopes: &grant.envelopes,
                strict: false,
            };
            let transport = hub_route(id)
                .map_err(host_error)?
                .ok_or_else(|| invalid_store("exec replica requires a Hub route"))?;
            store.enroll_hub_writer(volume.spec(authority), access, &grant.signer, transport)?;
        }
        Ok(Some(Self {
            volumes,
            store,
            approver: DeviceApprover::new(profile.exec_device_signer()),
        }))
    }

    pub(super) fn prepare_refresh(
        &self,
        session: SessionId,
    ) -> Result<octoii_storage::LocalFuture<'static, std::result::Result<(), StoreError>>> {
        let (volume, store, _) = self.approval_scope(session)?;
        Ok(store.refresh_hub(volume))
    }

    pub(super) fn session_ids(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.volumes.keys().copied()
    }

    pub(super) fn approval_scope(
        &self,
        session: SessionId,
    ) -> Result<(VolumeId, &NativeVolumeStore, &DeviceApprover)> {
        let id = self
            .volumes
            .get(&session)
            .copied()
            .ok_or(GateError::Unauthorized)?;
        Ok((id, &self.store, &self.approver))
    }

    fn volume(&self, target: ExecTarget) -> Result<VolumeId> {
        self.volumes
            .get(&target.session)
            .copied()
            .filter(|volume| volume.0 == target.volume)
            .ok_or_else(|| GateError::Unauthorized.into())
    }
}

pub(crate) struct ExecOrigin {
    pub(crate) authority: ExecAuthority,
    pub(crate) expires_ms: u64,
    pub(crate) session: SessionRecord,
    pub(crate) proc: ProcRecord,
    pub(crate) policy: ProcPolicy,
    pub(crate) stopping: bool,
    pub(crate) launch_epoch: u64,
    pub(crate) action_digest: [u8; 32],
}

impl ExecReplicas {
    pub(crate) async fn publish_exec_exit(
        &self,
        exit: ExecExit,
        payload: bytes::Bytes,
    ) -> Result<()> {
        let volume = self.volume(exit.target)?;
        let key = exit.target.effect_key(exit.authority.lease_epoch);
        self.store
            .enqueue(
                volume,
                InboxEntry {
                    id: key.effect_id,
                    sender: StoreHostId(exit.target.executor.0),
                    hlc_ms: exit.observed_ms,
                    base_cursor: None,
                    expires_ms: None,
                    payload,
                    blobs: Vec::new(),
                },
                Vec::new(),
            )
            .await?;
        match self.store.rebase_inbox(volume, 0).await {
            Err(StoreError::GcPublicationFenced { cutoff_ms }) => {
                self.store.rebase_inbox(volume, cutoff_ms).await?;
            }
            result => result?,
        }
        Ok(())
    }

    /// Use the verified canonical Hub head and report its actual live lease
    /// holder. The receiver never acquires or renews the origin's lease.
    pub(crate) async fn observe_exec_origin(
        &self,
        target: ExecTarget,
        claimed: ExecAuthority,
    ) -> Result<ExecOrigin> {
        let id = self.volume(target)?;
        let view = self.store.open_view(id).await?;
        let authority: ExecAuthority = decode(&read_row(&view, StoreKey::Authority).await?)?;
        if authority != claimed || authority.lease_epoch != view.cursor().epoch() {
            return Err(GateError::Expired.into());
        }
        let session = super::records::SESSION.decode(&read_row(&view, StoreKey::Meta).await?)?;
        let (launch_epoch, action_digest) =
            super::exec_receipts::remote_launch(&view, target, authority).await?;
        let instance = target.instance;
        let proc = super::records::PROC
            .decode(&read_row(&view, StoreKey::Proc(instance.proc_id.0)).await?)?;
        let admission: StoredAdmission = decode(
            &read_row(
                &view,
                StoreKey::Driver {
                    proc: instance.proc_id.0,
                    key: ADMISSION_KEY,
                },
            )
            .await?,
        )?;
        // The native SDK returns the verified live holder in the fence state
        // when this host asks about another writer. The empty deadline is a
        // probe and cannot match a live lease or perform any mutation.
        let expires_ms =
            observe_replica_lease(&self.store, id, authority.writer, authority.lease_epoch).await?;
        let current = self.store.open_view(id).await?;
        if current.cursor() != view.cursor() {
            return Err(GateError::Expired.into());
        }
        Ok(ExecOrigin {
            authority,
            expires_ms,
            session,
            proc,
            policy: admission.policy,
            stopping: admission.stopping,
            launch_epoch,
            action_digest,
        })
    }
}

impl StateStore {
    /// Publish the writer generation only while holding the canonical Session
    /// lease. Ordinary renewals retain both the writer generation and epoch.
    pub(crate) async fn publish_exec_authority(
        &self,
        session: SessionId,
    ) -> Result<(ExecAuthority, LeaseGuard)> {
        let volume = Volume::Session(session.0);
        if !self.hub_approvers.contains_key(&session) {
            return Err(GateError::Unauthorized.into());
        }
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        if view.cursor().epoch() != lease.epoch {
            return Err(GateError::Expired.into());
        }
        let writer = octoii_core::HostId(lease.holder.0);
        let key = StoreKey::Authority.encode();
        let previous: Option<ExecAuthority> =
            view.get(&key).await?.as_deref().map(decode).transpose()?;
        let writer_generation = match previous {
            None => 1,
            Some(prior) if prior.writer == writer && prior.lease_epoch == lease.epoch => {
                return Ok((prior, lease));
            }
            Some(prior) if prior.lease_epoch < lease.epoch && prior.writer == writer => {
                prior.writer_generation
            }
            Some(_) => return Err(GateError::Unauthorized.into()),
        };
        let authority = ExecAuthority {
            writer,
            writer_generation,
            lease_epoch: lease.epoch,
        };
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![put(key, &authority)?],
            )
            .await?;
        Ok((authority, lease))
    }
}

pub(super) async fn observe_replica_lease(
    store: &NativeVolumeStore,
    volume: VolumeId,
    writer: octoii_core::HostId,
    epoch: u64,
) -> Result<u64> {
    let probe = LeaseGuard {
        volume,
        epoch,
        holder: StoreHostId(writer.0),
        expires_hlc: Default::default(),
    };
    match store.lease_time(&probe).await {
        Err(StoreError::EpochFenced(FenceState::Held {
            holder,
            epoch,
            expires_hlc,
        })) if holder == probe.holder && epoch == probe.epoch => Ok(expires_hlc.physical_ms),
        Err(StoreError::EpochFenced(_)) | Ok(_) => Err(GateError::Expired.into()),
        Err(error) => Err(error.into()),
    }
}

async fn read_row(view: &impl ReadView, key: StoreKey<'_>) -> Result<Bytes> {
    view.get(&key.encode())
        .await?
        .ok_or_else(|| GateError::Unauthorized.into())
}
