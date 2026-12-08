use octoii_core::{
    DriverKind, GateError, ProcInstance, ProcRecord, PtySnapshot, PtySnapshotPage,
    PtySnapshotReceipt, PtySnapshotTrigger, SessionId,
};
use octoii_storage::{ReadView, ScanOrder, StoreError, Volume, WriteOp, keys::StoreKey};
use octoii_storage::{
    codec::{RecordFamily, VersionedRecord, families},
    keys::{PTY_SNAPSHOT_PREFIX, PTY_SNAPSHOT_WINDOW_KEY},
};
use serde::{Deserialize, Serialize};

use super::{LEASE_MS, Result, StateStore, decode, invalid_store, put, put_typed, records};

const SNAPSHOT_LIMIT: u64 = 512;
const BACKGROUND_WINDOW_MS: u64 = 60_000;
const BACKGROUND_BURST: u8 = 12;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct BackgroundWindow {
    start_ms: u64,
    count: u8,
}

impl VersionedRecord for BackgroundWindow {
    const FAMILY: RecordFamily = families::PTY_SNAPSHOT_BACKGROUND;
}

impl BackgroundWindow {
    fn charge(mut self, now_ms: u64) -> Option<Self> {
        if now_ms.saturating_sub(self.start_ms) >= BACKGROUND_WINDOW_MS {
            self = Self {
                start_ms: now_ms,
                count: 0,
            };
        }
        if self.count >= BACKGROUND_BURST {
            return None;
        }
        self.count += 1;
        Some(self)
    }
}

impl StateStore {
    pub(crate) async fn append_pty_snapshot(
        &self,
        proc: &ProcRecord,
        trigger: PtySnapshotTrigger,
        visible_text: String,
        background_at_ms: Option<u64>,
    ) -> Result<PtySnapshotReceipt> {
        require_pty(proc)?;
        if !PtySnapshot::valid_text(&visible_text) {
            return Err(invalid_store("invalid settled PTY snapshot text"));
        }

        let volume = Volume::Session(proc.session_id.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let key = StoreKey::Proc(proc.id.0).encode();
        let current = view.get(&key).await?.ok_or(GateError::UnknownProc)?;
        let current = records::PROC.decode(&current)?;
        if current.instance() != proc.instance() || current.session_id != proc.session_id {
            return Err(GateError::StaleInstance.into());
        }
        require_pty(&current)?;

        let mut digest_key = PTY_SNAPSHOT_PREFIX.to_vec();
        digest_key.extend_from_slice(&proc.instance_gen.to_be_bytes());
        digest_key.extend_from_slice(blake3::hash(visible_text.as_bytes()).as_bytes());
        let digest_key = StoreKey::Driver {
            proc: proc.id.0,
            key: &digest_key,
        }
        .encode();
        if view.get(&digest_key).await?.is_some() {
            return Ok(PtySnapshotReceipt::Duplicate);
        }

        let prefix = StoreKey::log_prefix(proc.id.0);
        let tail = view.scan_prefix(&prefix, ScanOrder::Desc, None, 1).await?;
        if let Some(blob) = tail.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob }.into());
        }
        let last = tail
            .entries
            .first()
            .map_or(Ok(0), |(key, _)| log_sequence(proc, key))?;
        let exit = trigger == PtySnapshotTrigger::Exit;
        if last >= SNAPSHOT_LIMIT - u64::from(!exit) {
            return Ok(PtySnapshotReceipt::Unavailable);
        }
        let rate = if let Some(now_ms) = background_at_ms.filter(|_| !exit) {
            let key = StoreKey::Driver {
                proc: proc.id.0,
                key: PTY_SNAPSHOT_WINDOW_KEY,
            }
            .encode();
            let current = view
                .get(&key)
                .await?
                .as_deref()
                .map(decode::<BackgroundWindow>)
                .transpose()?
                .unwrap_or_default();
            let Some(next) = current.charge(now_ms) else {
                return Ok(PtySnapshotReceipt::Unavailable);
            };
            Some(put(key, &next)?)
        } else {
            None
        };
        let seq = last
            .checked_add(1)
            .ok_or_else(|| invalid_store("Proc log sequence exhausted"))?;
        let row = PtySnapshot {
            target: proc.instance(),
            trigger,
            visible_text,
        };
        let key = StoreKey::Log {
            proc: proc.id.0,
            seq,
        }
        .encode();
        let mut writes = vec![
            WriteOp::ExpectAbsent { key: key.clone() },
            put_typed(key, records::PTY_SNAPSHOT, &row)?,
            WriteOp::ExpectAbsent {
                key: digest_key.clone(),
            },
            put_typed(digest_key, records::PTY_SNAPSHOT_SEQUENCE, &seq)?,
        ];
        writes.extend(rate);
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await?;
        if seq > u64::from(StoreKey::log_archive_policy().hot_tail_keys)
            && let Err(error) = self
                .volumes
                .seal_entries(proc.session_id.0, proc.id.0, &lease)
                .await
        {
            tracing::warn!(proc = %proc.id, %error, "could not seal settled PTY snapshots");
        }
        Ok(PtySnapshotReceipt::Published)
    }

    pub(crate) async fn pty_snapshots(
        &self,
        proc: &ProcRecord,
        after: Option<u64>,
    ) -> Result<PtySnapshotPage> {
        require_pty(proc)?;
        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        read_pty_snapshots(&view, proc.session_id, proc.instance(), after)
            .await
            .map_err(Into::into)
    }
}

/// Pages an exact PTY instance from a verified Session read view.
async fn read_pty_snapshots(
    view: &impl ReadView,
    session: SessionId,
    instance: ProcInstance,
    after: Option<u64>,
) -> std::result::Result<PtySnapshotPage, StoreError> {
    let key = StoreKey::Proc(instance.proc_id.0).encode();
    let proc = records::PROC.decode(&view.get(&key).await?.ok_or(StoreError::Unauthorized)?)?;
    if proc.session_id != session
        || proc.instance() != instance
        || !matches!(proc.driver, DriverKind::Pty { .. })
    {
        return Err(StoreError::Unauthorized);
    }
    let prefix = StoreKey::log_prefix(instance.proc_id.0);
    let after = after.map(|seq| {
        StoreKey::Log {
            proc: instance.proc_id.0,
            seq,
        }
        .encode()
    });
    let page = view
        .scan_prefix(&prefix, ScanOrder::Asc, after.as_deref(), 16)
        .await?;
    let mut snapshots = Vec::with_capacity(page.entries.len());
    let mut scanned = None;
    for (key, value) in page.entries {
        let Some(StoreKey::Log { proc, seq }) = StoreKey::decode(&key) else {
            return Err(invalid("invalid settled PTY snapshot key"));
        };
        let row = records::PTY_SNAPSHOT.decode(&value)?;
        if proc != instance.proc_id.0
            || row.target.proc_id != instance.proc_id
            || !PtySnapshot::valid_text(&row.visible_text)
        {
            return Err(invalid("invalid settled PTY snapshot row"));
        }
        if row.target == instance {
            snapshots.push((seq, row));
        }
        scanned = Some(seq);
    }
    let cold_gap = page.cold_gap.is_some();
    let next_after = (page.next_cursor.is_some() || cold_gap)
        .then_some(scanned)
        .flatten();
    Ok(PtySnapshotPage {
        snapshots,
        next_after,
        cold_gap,
    })
}

fn invalid(reason: &str) -> StoreError {
    StoreError::InvalidOperation {
        reason: reason.into(),
    }
}

fn require_pty(proc: &ProcRecord) -> Result<()> {
    if !matches!(proc.driver, DriverKind::Pty { .. }) {
        return Err(GateError::Unsupported("settled snapshots require a PTY Proc".into()).into());
    }
    Ok(())
}

fn log_sequence(proc: &ProcRecord, key: &[u8]) -> Result<u64> {
    match StoreKey::decode(key) {
        Some(StoreKey::Log { proc: id, seq }) if id == proc.id.0 => Ok(seq),
        _ => Err(invalid_store("invalid settled PTY snapshot key")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pty_pages_advance_past_old_rows_without_granting_the_old_instance() {
        use octoii_core::{ProcId, ProcKind, ProcState, SessionRecord, WorkspaceId};

        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let mut store = StateStore::open(&profile).await.unwrap();
        let session_id = SessionId([42; 16]);
        store
            .write_session(&SessionRecord {
                id: session_id,
                workspace: WorkspaceId([1; 16]),
                title: "Terminal history".into(),
                created_ms: 1,
            })
            .await
            .unwrap();
        let proc = ProcRecord {
            id: ProcId([43; 16]),
            instance_gen: 2,
            display_ref: "p1".into(),
            name: None,
            session_id,
            kind: ProcKind::Command,
            spawned_by: None,
            depth: 0,
            budget: Default::default(),
            isolation: Default::default(),
            host: profile.host_id(),
            driver: DriverKind::default(),
            provider_binding: None,
            account_source: Default::default(),
            access_mode: Default::default(),
            work_mode: Default::default(),
            state: ProcState::Running,
            cwd_hint: String::new(),
            created_ms: 1,
            exited_ms: None,
        };
        let old = ProcRecord {
            instance_gen: 1,
            ..proc.clone()
        };
        let proc_key = StoreKey::Proc(proc.id.0).encode();
        let mut operations = vec![put_typed(proc_key, records::PROC, &proc).unwrap()];
        for seq in 1..=17 {
            let key = StoreKey::Log {
                proc: proc.id.0,
                seq,
            }
            .encode();
            let row = PtySnapshot {
                target: if seq <= 16 {
                    old.instance()
                } else {
                    proc.instance()
                },
                trigger: PtySnapshotTrigger::Manual,
                visible_text: format!("line {seq}"),
            };
            operations.push(put_typed(key, records::PTY_SNAPSHOT, &row).unwrap());
        }
        store
            .write_session_procs(session_id, operations)
            .await
            .unwrap();
        let page = store.pty_snapshots(&proc, None).await.unwrap();
        assert!(page.snapshots.is_empty());
        assert_eq!(page.next_after, Some(16));
        let tail = store.pty_snapshots(&proc, page.next_after).await.unwrap();
        assert_eq!(tail.snapshots.len(), 1);
        assert_eq!(tail.snapshots[0].0, 17);
        assert_eq!(tail.snapshots[0].1.target, proc.instance());
        assert_eq!(tail.snapshots[0].1.visible_text, "line 17");
        assert_eq!(tail.next_after, None);
        assert!(matches!(
            store.pty_snapshots(&old, None).await,
            Err(crate::error::DaemonError::Store(StoreError::Unauthorized))
        ));
    }

    #[test]
    fn unattended_snapshots_cannot_exceed_the_durable_window() {
        let mut window = BackgroundWindow::default();
        for _ in 0..BACKGROUND_BURST {
            window = window.charge(100_000).unwrap();
        }
        let bytes = super::super::encode_record(&window).unwrap();
        let window = decode::<BackgroundWindow>(&bytes).unwrap();
        assert!(window.charge(159_999).is_none());
        assert!(window.charge(160_000).is_some());
        assert!(window.charge(90_000).is_none());
    }
}
