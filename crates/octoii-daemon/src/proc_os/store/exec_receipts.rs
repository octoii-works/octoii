use bytes::Bytes;
use octoii_core::proc_kernel::{
    DriverKind, GateError, HostId, ProcInstance, ProcRecord, ProcState,
};
use octoii_storage::{InboxEntry, LeaseGuard, ReadView, SessionKey, Volume, WriteOp};
use serde::{Deserialize, Serialize};

use super::{ADMISSION_KEY, ProcStore, Result, StoredAdmission, decode, put};
use crate::exec_protocol::{ExecAuthority, ExecExit, ExecTarget, OriginFence};

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
struct LaunchReservation {
    target: ExecTarget,
    authority: ExecAuthority,
    action_digest: [u8; 32],
}

pub(in crate::proc_os) struct RemoteExitProjection {
    pub(in crate::proc_os) instance: ProcInstance,
    pub(in crate::proc_os) status: ProcState,
    pub(in crate::proc_os) exited_ms: u64,
}

fn launch_key(target: ExecTarget) -> Bytes {
    let mut suffix = b"exec/launch/".to_vec();
    suffix.extend_from_slice(&target.instance.instance_gen.to_be_bytes());
    SessionKey::Driver {
        proc: target.instance.proc_id.0,
        key: &suffix,
    }
    .encode()
}

pub(super) async fn launch_digest(
    view: &impl ReadView,
    target: ExecTarget,
    authority: ExecAuthority,
) -> Result<[u8; 32]> {
    let encoded = view
        .get(&launch_key(target))
        .await?
        .ok_or(GateError::Unauthorized)?;
    let reserved: LaunchReservation = decode(&encoded)?;
    if reserved.target != target || reserved.authority != authority {
        return Err(GateError::Unauthorized.into());
    }
    Ok(reserved.action_digest)
}

fn exit_key(target: ExecTarget) -> Bytes {
    let mut suffix = b"exec/exit/".to_vec();
    suffix.extend_from_slice(&target.instance.instance_gen.to_be_bytes());
    SessionKey::Driver {
        proc: target.instance.proc_id.0,
        key: &suffix,
    }
    .encode()
}

impl ProcStore {
    /// Reserve the exact outbound action while its canonical Proc and writer epoch agree.
    pub(in crate::proc_os) async fn reserve_remote_launch(
        &self,
        fence: OriginFence,
        action_digest: [u8; 32],
        lease: &LeaseGuard,
    ) -> Result<()> {
        let target = fence.target;
        if lease.volume.0 != target.volume
            || lease.epoch != fence.authority.lease_epoch
            || lease.holder.0 != fence.authority.writer.0
        {
            return Err(GateError::Expired.into());
        }
        let volume = Volume::Session(target.session.0);
        let view = self.volumes.open_view(volume).await?;
        let authority = view
            .get(&SessionKey::Authority.encode())
            .await?
            .ok_or(GateError::Unauthorized)?;
        if decode::<ExecAuthority>(&authority)? != fence.authority {
            return Err(GateError::Expired.into());
        }
        let record = view
            .get(&SessionKey::Proc(target.instance.proc_id.0).encode())
            .await?
            .ok_or(GateError::UnknownProc)?;
        let record: ProcRecord = decode(&record)?;
        if record.instance() != target.instance
            || record.host != target.executor
            || record.driver != DriverKind::RemoteCommand
            || record.state != ProcState::Starting
        {
            return Err(GateError::StaleInstance.into());
        }

        let key = launch_key(target);
        let reservation = LaunchReservation {
            target,
            authority: fence.authority,
            action_digest,
        };
        self.volumes
            .commit(
                volume,
                lease,
                Some(view.cursor()),
                vec![
                    WriteOp::ExpectAbsent { key: key.clone() },
                    put(key, &reservation)?,
                ],
            )
            .await?;
        Ok(())
    }
}

/// Validate one detached exit and stage it for the same commit as the exact head acknowledgement.
pub(super) async fn consume_exit(
    view: &impl ReadView,
    lease: &LeaseGuard,
    sender: HostId,
    entry: &InboxEntry,
    now_ms: u64,
    writes: &mut Vec<WriteOp>,
    exits: &mut Vec<RemoteExitProjection>,
) -> Result<bool> {
    let Ok(event) = ExecExit::verify(&entry.payload, sender) else {
        return Ok(false);
    };
    let target = event.target;
    if entry.sender.0 != sender.0
        || !entry.blobs.is_empty()
        || target.volume != lease.volume.0
        || entry.id != target.effect_key(event.authority.lease_epoch).effect_id
        || event.authority.lease_epoch > lease.epoch
    {
        return Ok(false);
    }
    let Some(reservation) = view.get(&launch_key(target)).await? else {
        return Ok(false);
    };
    let reservation: LaunchReservation = decode(&reservation)?;
    if reservation.target != target
        || reservation.authority != event.authority
        || reservation.action_digest != event.action_digest
    {
        return Ok(false);
    }
    let receipt = exit_key(target);
    if let Some(stored) = view.get(&receipt).await? {
        return Ok(stored.as_ref() == entry.payload.as_ref());
    }
    let key = SessionKey::Proc(target.instance.proc_id.0).encode();
    let Some(record) = view.get(&key).await? else {
        return Ok(false);
    };
    let mut record: ProcRecord = decode(&record)?;
    if record.instance() != target.instance
        || record.host != sender
        || record.session_id != target.session
        || record.driver != DriverKind::RemoteCommand
    {
        return Ok(false);
    }
    if !record.state.is_terminal() {
        let admission_key = SessionKey::Driver {
            proc: record.id.0,
            key: ADMISSION_KEY,
        }
        .encode();
        let encoded = view
            .get(&admission_key)
            .await?
            .ok_or(GateError::StaleInstance)?;
        let mut admission: StoredAdmission = decode(&encoded)?;
        if admission.policy.instance != target.instance {
            return Ok(false);
        }
        let status = ProcState::Exited { code: event.code };
        let exited_ms = now_ms.max(record.created_ms);
        record.state = status.clone();
        record.exited_ms = Some(exited_ms);
        admission.policy.verified_caps = None;
        admission.stopping = false;
        writes.push(put(key, &record)?);
        writes.push(put(admission_key, &admission)?);
        exits.push(RemoteExitProjection {
            instance: target.instance,
            status,
            exited_ms,
        });
    }
    writes.push(WriteOp::ExpectAbsent {
        key: receipt.clone(),
    });
    writes.push(WriteOp::Put {
        key: receipt,
        value: entry.payload.clone(),
        blobs: Vec::new(),
    });
    Ok(true)
}
