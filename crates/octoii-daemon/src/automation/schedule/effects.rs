//! Durable mailbox effects and notices for scheduled occurrences.

use octoii_core::{
    DispatchId, EnvelopeKind, EnvelopeSender, SystemEvent,
    schedule::{
        RECENT_RUNS, ScheduleId, ScheduleNotice, ScheduleRun, ScheduleRunStatus, ScheduleTarget,
    },
};

use crate::store::{StoredSchedule, mailbox::MailboxInput};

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
