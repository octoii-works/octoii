//! Bounded QuickJS jobs for scheduled actions.

use std::io;

use octoii_core::{
    DispatchId, EnvelopeKind, EnvelopeSender, SystemEvent,
    schedule::{
        RECENT_RUNS, ScheduleId, ScheduleNotice, ScheduleRun, ScheduleRunStatus, ScheduleTarget,
    },
};

use crate::store::{StoredSchedule, mailbox::MailboxInput};

#[cfg(test)]
use std::time::Duration;

pub(crate) async fn start_schedule_vm(
    pool: &crate::automation::worker_pool::WorkerPool,
    source: String,
    time_ms: i64,
    #[cfg(test)] delay: Option<(tokio::sync::oneshot::Sender<()>, Duration)>,
) -> io::Result<(
    crate::automation::worker_pool::ScriptSession,
    crate::automation::worker_pool::ScriptUpdate,
)> {
    use octoii_script::{Host, Limits, Script};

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
        Script::start_typescript(&source, &host, time_ms)
    })
    .await
}

pub(crate) fn remember(row: &mut StoredSchedule, run: ScheduleRun) {
    row.view.recent.retain(|prior| prior.id != run.id);
    row.view.recent.insert(0, run);
    row.view.recent.truncate(RECENT_RUNS);
}

pub(crate) fn cancel_queued(row: &mut StoredSchedule) {
    row.queued = None;
    let Some(active) = row
        .active
        .filter(|active| active.run.status == ScheduleRunStatus::Queued)
    else {
        return;
    };
    row.active = None;
    remember(
        row,
        ScheduleRun {
            status: ScheduleRunStatus::Skipped,
            ..active.run
        },
    );
}

pub(crate) fn wake_input(
    schedule: ScheduleId,
    id: DispatchId,
    body: String,
    now: u64,
) -> MailboxInput {
    MailboxInput {
        from: EnvelopeSender::System,
        kind: EnvelopeKind::System {
            event: SystemEvent::Wakeup {
                source: "schedule".into(),
            },
        },
        body,
        artifacts: Vec::new(),
        correlation: Some(format!("{schedule}/{}", hex::encode(id.0))),
        created_ms: now,
        effect: None,
    }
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
