use octoii_core::proc_kernel::{
    DriverKind, GateError, ProcRecord, PtySnapshot, PtySnapshotPage, PtySnapshotReceipt,
    PtySnapshotTrigger,
};
use octoii_storage::{ReadView, ScanOrder, SessionKey, StoreError, Volume, WriteOp};

use super::{LEASE_MS, ProcStore, Result, decode, invalid_store, put};

impl ProcStore {
    pub(in crate::proc_os) async fn append_pty_snapshot(
        &self,
        proc: &ProcRecord,
        trigger: PtySnapshotTrigger,
        visible_text: String,
    ) -> Result<PtySnapshotReceipt> {
        require_pty(proc)?;
        if !PtySnapshot::valid_text(&visible_text) {
            return Err(invalid_store("invalid settled PTY snapshot text"));
        }

        let volume = Volume::Session(proc.session_id.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let key = SessionKey::Proc(proc.id.0).encode();
        let current = view.get(&key).await?.ok_or(GateError::UnknownProc)?;
        let current: ProcRecord = decode(&current)?;
        if current.instance() != proc.instance() || current.session_id != proc.session_id {
            return Err(GateError::StaleInstance.into());
        }
        require_pty(&current)?;

        let mut digest_key = b"pty-snapshot/".to_vec();
        digest_key.extend_from_slice(&proc.instance_gen.to_be_bytes());
        digest_key.extend_from_slice(blake3::hash(visible_text.as_bytes()).as_bytes());
        let digest_key = SessionKey::Driver {
            proc: proc.id.0,
            key: &digest_key,
        }
        .encode();
        if view.get(&digest_key).await?.is_some() {
            return Ok(PtySnapshotReceipt::Duplicate);
        }

        let prefix = SessionKey::log_prefix(proc.id.0);
        let tail = view.scan_prefix(&prefix, ScanOrder::Desc, None, 1).await?;
        if let Some(blob) = tail.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob }.into());
        }
        let last = tail
            .entries
            .first()
            .map_or(Ok(0), |(key, _)| log_sequence(proc, key))?;
        let seq = last
            .checked_add(1)
            .ok_or_else(|| invalid_store("Proc log sequence exhausted"))?;
        let row = PtySnapshot {
            target: proc.instance(),
            trigger,
            visible_text,
        };
        let key = SessionKey::Log {
            proc: proc.id.0,
            seq,
        }
        .encode();
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![
                    WriteOp::ExpectAbsent { key: key.clone() },
                    put(key, &row)?,
                    WriteOp::ExpectAbsent {
                        key: digest_key.clone(),
                    },
                    put(digest_key, &seq)?,
                ],
            )
            .await?;
        if seq > u64::from(SessionKey::log_archive_policy().hot_tail_keys)
            && let Err(error) = self
                .volumes
                .seal_transcript(proc.session_id.0, proc.id.0, &lease)
                .await
        {
            tracing::warn!(proc = %proc.id, %error, "could not seal settled PTY snapshots");
        }
        Ok(PtySnapshotReceipt::Published)
    }

    pub(in crate::proc_os) async fn pty_snapshots(
        &self,
        proc: &ProcRecord,
        after: Option<u64>,
    ) -> Result<PtySnapshotPage> {
        require_pty(proc)?;
        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        octoii_client::projection::read_pty_snapshots(
            &view,
            proc.session_id,
            proc.instance(),
            after,
        )
        .await
        .map_err(Into::into)
    }
}

fn require_pty(proc: &ProcRecord) -> Result<()> {
    if !matches!(proc.driver, DriverKind::Pty { .. }) {
        return Err(GateError::Unsupported("settled snapshots require a PTY Proc".into()).into());
    }
    Ok(())
}

fn log_sequence(proc: &ProcRecord, key: &[u8]) -> Result<u64> {
    match SessionKey::decode(key) {
        Some(SessionKey::Log { proc: id, seq }) if id == proc.id.0 => Ok(seq),
        _ => Err(invalid_store("invalid settled PTY snapshot key")),
    }
}
