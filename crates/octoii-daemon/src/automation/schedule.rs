//! Bounded QuickJS jobs for scheduled actions.

use std::{collections::BTreeMap, io};

use octoii_core::{
    DispatchId, GateError, HostId, ProcInstance,
    schedule::{
        RECENT_RUNS, ScheduleId, ScheduleNotice, ScheduleRun, ScheduleRunStatus, ScheduleSource,
        ScheduleTarget,
    },
};
use octoii_storage::{Alarm, HlcTimestamp, OutboxMessage, WriteOp, keys::StoreKey};

use crate::{
    error::DaemonError,
    store::{QueuedInput, SESSION_SCHEDULE_LIMIT, StoredSchedule},
};

type Result<T> = std::result::Result<T, DaemonError>;

pub(crate) type ScheduleChange = (Option<StoredSchedule>, Option<StoredSchedule>);

pub(crate) fn declaration_changes(
    host: HostId,
    digest: [u8; 32],
    current: Vec<StoredSchedule>,
    mut desired: BTreeMap<ScheduleId, StoredSchedule>,
) -> Result<Vec<ScheduleChange>> {
    let mut changes = Vec::new();
    let mut kept = 0;
    for previous in current {
        let coordinate = &previous.view.schedule;
        if coordinate.host != host || !matches!(coordinate.source, ScheduleSource::Script { .. }) {
            kept += 1;
            continue;
        }
        if let Some(mut next) = desired.remove(&coordinate.id) {
            next.view.schedule.enabled = coordinate.enabled;
            if next.view.schedule == *coordinate
                && next.checkout_generation == previous.checkout_generation
            {
                next = StoredSchedule {
                    graph: Some(digest),
                    ..previous.clone()
                };
            }
            kept += 1;
            if next != previous {
                changes.push((Some(previous), Some(next)));
            }
        } else {
            changes.push((Some(previous), None));
        }
    }
    if kept + desired.len() > SESSION_SCHEDULE_LIMIT {
        return Err(GateError::InvalidRequest("Session schedule limit reached".into()).into());
    }
    changes.extend(desired.into_values().map(|next| (None, Some(next))));
    Ok(changes)
}

#[cfg(test)]
use std::time::Duration;

pub(crate) async fn start_schedule_vm(
    pool: &super::worker_pool::WorkerPool,
    source: String,
    time_ms: i64,
    #[cfg(test)] delay: Option<(tokio::sync::oneshot::Sender<()>, Duration)>,
) -> io::Result<(
    super::worker_pool::ScriptSession,
    super::worker_pool::ScriptUpdate,
)> {
    use octoii_script::{Host, Limits, RunOptions, Script, SourceFormat};

    pool.start_script(move || {
        #[cfg(test)]
        if let Some((started, duration)) = delay {
            let _ = started.send(());
            std::thread::sleep(duration);
        }
        let host = Host {
            namespace: "tools",
            functions: &["proc.status", "proc.spawn"],
            search: None,
            seed: rand::random(),
            limits: Limits {
                memory_max: 16 << 20,
                steps_max: 100_000,
            },
        };
        Script::start_configured(
            &source,
            &host,
            RunOptions {
                format: SourceFormat::TypeScript,
                ..RunOptions::default()
            },
            time_ms,
        )
    })
    .await
}

pub(crate) fn remember(row: &mut StoredSchedule, run: ScheduleRun) {
    row.view.recent.retain(|prior| prior.id != run.id);
    row.view.recent.insert(0, run);
    row.view.recent.truncate(RECENT_RUNS);
}

pub(crate) fn cancel_queued(row: &mut StoredSchedule) -> Vec<WriteOp> {
    row.queued = None;
    let Some(active) = row
        .active
        .filter(|active| active.run.status == ScheduleRunStatus::Queued)
    else {
        return Vec::new();
    };
    row.active = None;
    remember(
        row,
        ScheduleRun {
            status: ScheduleRunStatus::Skipped,
            ..active.run
        },
    );
    vec![
        WriteOp::Delete {
            key: StoreKey::Alarm(active.run.id.0).encode(),
        },
        WriteOp::Delete {
            key: StoreKey::ReadyDelivery(active.run.id.0).encode(),
        },
    ]
}

pub(crate) fn wake_alarm(
    row: &StoredSchedule,
    target: ProcInstance,
    text: Option<String>,
    now: u64,
    id: DispatchId,
) -> Result<Alarm> {
    let schedule = &row.view.schedule;
    let input = QueuedInput { target, text };
    Ok(Alarm {
        due: HlcTimestamp {
            physical_ms: now,
            logical: 0,
            node_id: 0,
        },
        message: OutboxMessage {
            dispatch_id: id.0,
            source: schedule.session.0,
            target: schedule.session.0,
            recipient: target.proc_id.0,
            payload: octoii_storage::codec::encode_record(&input)?.into(),
        },
    })
}

pub(crate) fn notice(row: &StoredSchedule, run: Option<ScheduleRun>) -> ScheduleNotice {
    let schedule = &row.view.schedule;
    let (title, body) = match &schedule.target {
        ScheduleTarget::Notify { title, body } if run.is_some() => {
            (title.clone(), Some(body.clone()))
        }
        _ => (schedule.title.clone(), None),
    };
    ScheduleNotice {
        session: schedule.session,
        id: schedule.id,
        title,
        host: schedule.host,
        kind: schedule.target.kind(),
        at_ms: run.map(|run| run.scheduled_ms).or(row.view.next_at_ms),
        status: run.map(|run| run.status),
        body,
    }
}
