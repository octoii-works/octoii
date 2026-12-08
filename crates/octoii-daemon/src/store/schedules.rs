use octoii_core::schedule::{ScheduleId, ScheduleRun, ScheduleRunStatus, ScheduleView};

use super::*;
use octoii_storage::{codec::tags, keys::SCHEDULE_PREFIX};

pub(crate) const SESSION_SCHEDULE_LIMIT: usize = 64;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoredSchedule {
    pub(crate) view: ScheduleView,
    pub(crate) owner: Option<ProcInstance>,
    pub(crate) anchor: Option<ProcInstance>,
    pub(crate) checkout_generation: u64,
    pub(crate) graph: Option<[u8; 32]>,
    pub(crate) hidden: bool,
    pub(crate) last_admitted_ms: Option<u64>,
    pub(crate) active: Option<ActiveScheduleRun>,
    pub(crate) queued: Option<(u64, bool)>,
    pub(crate) event_watermark: Option<[u8; 32]>,
    pub(crate) webhook_nonces: Vec<([u8; 16], u64)>,
}

impl VersionedRecord for StoredSchedule {
    const SCHEMA_TAG: u16 = tags::SCHEDULE;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct ActiveScheduleRun {
    pub(crate) run: ScheduleRun,
    pub(crate) proc: Option<ProcInstance>,
    pub(crate) manual: bool,
}

impl StateStore {
    pub(crate) async fn schedule_delivery(
        &self,
        session: SessionId,
        id: DispatchId,
    ) -> Result<Option<ScheduledInput>> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        view.get(&StoreKey::ScheduleDelivery(id.0).encode())
            .await?
            .as_deref()
            .map(decode)
            .transpose()
    }

    pub(crate) async fn schedules(&self, session: SessionId) -> Result<Vec<StoredSchedule>> {
        read_schedules(&self.volumes, session).await
    }

    pub(crate) async fn schedule(
        &self,
        session: SessionId,
        id: ScheduleId,
    ) -> Result<Option<StoredSchedule>> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let wire = view.get(&StoreKey::Schedule(id.0).encode()).await?;
        let row: Option<StoredSchedule> = wire.as_deref().map(decode).transpose()?;
        if row
            .as_ref()
            .is_some_and(|row| row.view.schedule.session != session || row.view.schedule.id != id)
        {
            return Err(invalid_store("schedule is in the wrong row or Session"));
        }
        Ok(row)
    }

    pub(crate) async fn write_schedule(
        &self,
        previous: Option<&StoredSchedule>,
        next: Option<&StoredSchedule>,
        mut writes: Vec<WriteOp>,
        notice: Option<(&ProcRecord, ProcEntry)>,
    ) -> Result<()> {
        let coordinate = &next
            .or(previous)
            .ok_or_else(|| invalid_store("missing schedule coordinate"))?
            .view
            .schedule;
        let volume = Volume::Session(coordinate.session.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        if previous.is_none() {
            let rows = view
                .scan_prefix(
                    SCHEDULE_PREFIX,
                    ScanOrder::Asc,
                    None,
                    SESSION_SCHEDULE_LIMIT,
                )
                .await?;
            if rows.entries.len() >= SESSION_SCHEDULE_LIMIT {
                return Err(octoii_core::GateError::InvalidRequest(
                    "Session schedule limit reached".into(),
                )
                .into());
            }
        }
        schedule_ops(previous, next, &mut writes)?;
        if let Some((proc, entry)) = notice {
            if proc.session_id != coordinate.session {
                return Err(invalid_store("schedule notice belongs to another Session"));
            }
            self.append_entries(proc, None, &[entry], &view, &mut writes)
                .await?;
        }
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await?;
        Ok(())
    }

    pub(crate) async fn replace_declared_schedules(
        &self,
        session: SessionId,
        changes: &[(Option<StoredSchedule>, Option<StoredSchedule>)],
    ) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let volume = Volume::Session(session.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let mut resulting: std::collections::BTreeSet<_> = scan_schedules(&view, session)
            .await?
            .into_iter()
            .map(|row| row.view.schedule.id)
            .collect();
        let mut writes = Vec::new();
        for (previous, next) in changes {
            if previous
                .iter()
                .chain(next.iter())
                .any(|row| row.view.schedule.session != session)
            {
                return Err(invalid_store("script schedule belongs to another Session"));
            }
            if let Some(active) = previous.as_ref().and_then(|row| row.active)
                && active.run.status == ScheduleRunStatus::Queued
                && next
                    .as_ref()
                    .and_then(|row| row.active)
                    .map(|run| run.run.id)
                    != Some(active.run.id)
            {
                writes.push(WriteOp::Delete {
                    key: StoreKey::Alarm(active.run.id.0).encode(),
                });
                writes.push(WriteOp::Delete {
                    key: StoreKey::ReadyDelivery(active.run.id.0).encode(),
                });
            }
            schedule_ops(previous.as_ref(), next.as_ref(), &mut writes)?;
            if let Some(next) = next {
                resulting.insert(next.view.schedule.id);
            } else if let Some(previous) = previous {
                resulting.remove(&previous.view.schedule.id);
            }
        }
        if resulting.len() > SESSION_SCHEDULE_LIMIT {
            return Err(octoii_core::GateError::InvalidRequest(
                "Session schedule limit reached".into(),
            )
            .into());
        }
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await?;
        Ok(())
    }

    pub(crate) async fn scheduled_dispatch_status(
        &self,
        session: SessionId,
        id: DispatchId,
    ) -> Result<Option<ScheduleRunStatus>> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let Some(encoded) = view.get(&StoreKey::Dispatch(id.0).encode()).await? else {
            return Ok(None);
        };
        let dispatch: DispatchRecord = decode(&encoded)?;
        Ok(Some(match dispatch.status {
            None => ScheduleRunStatus::Running,
            Some(NoticeKind::Completed) => ScheduleRunStatus::Done,
            Some(NoticeKind::Unknown) => ScheduleRunStatus::Unknown,
            Some(_) => ScheduleRunStatus::Failed,
        }))
    }
}

fn schedule_ops(
    previous: Option<&StoredSchedule>,
    next: Option<&StoredSchedule>,
    writes: &mut Vec<WriteOp>,
) -> Result<()> {
    let row = next
        .or(previous)
        .ok_or_else(|| invalid_store("missing schedule row"))?;
    let key = StoreKey::Schedule(row.view.schedule.id.0).encode();
    if let Some(previous) = previous {
        let wire = encode_record(previous)?;
        writes.push(WriteOp::ExpectHash {
            key: key.clone(),
            blake3: *blake3::hash(&wire).as_bytes(),
        });
    } else {
        writes.push(WriteOp::ExpectAbsent { key: key.clone() });
    }
    writes.push(match next {
        Some(next) => put(key, next)?,
        None => WriteOp::Delete { key },
    });
    Ok(())
}

impl super::SessionStore {
    pub(crate) async fn schedules(&self) -> Result<Vec<StoredSchedule>> {
        read_schedules(&self.volumes, self.session).await
    }
}

async fn read_schedules(
    volumes: &octoii_storage::OctoiiStore<octoii_storage::native::NativeVolumeStore>,
    session: SessionId,
) -> Result<Vec<StoredSchedule>> {
    let view = volumes.open_view(Volume::Session(session.0)).await?;
    scan_schedules(&view, session).await
}

async fn scan_schedules(view: &impl ReadView, session: SessionId) -> Result<Vec<StoredSchedule>> {
    let rows = view
        .scan_prefix(
            SCHEDULE_PREFIX,
            ScanOrder::Asc,
            None,
            SESSION_SCHEDULE_LIMIT + 1,
        )
        .await?;
    if rows.entries.len() > SESSION_SCHEDULE_LIMIT || rows.next_cursor.is_some() {
        return Err(invalid_store("Session schedule limit exceeded"));
    }
    rows.entries
        .into_iter()
        .map(|(key, wire)| {
            let schedule: StoredSchedule = decode(&wire)?;
            let row = &schedule.view.schedule;
            if row.session != session || key != StoreKey::Schedule(row.id.0).encode() {
                return Err(invalid_store("schedule is in the wrong row or Session"));
            }
            Ok(schedule)
        })
        .collect()
}
