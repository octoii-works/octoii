//! Session-fenced scheduling built on the resident delivery poll.

use crate::error::DaemonError;
use octoii_core::schedule::{
    MIN_AGENT_INTERVAL_MS, OverlapPolicy, RECENT_RUNS, Schedule, ScheduleEvent, ScheduleId,
    ScheduleNotice, ScheduleReply, ScheduleRequest, ScheduleRun, ScheduleRunStatus, ScheduleSource,
    ScheduleSpec, ScheduleTarget, ScheduleView, Trigger, Webhook,
};
use octoii_core::{DispatchId, EntryBody, EntryId, EntryKey, ProcEntry, RunId, StatusEntry};
use octoii_storage::{Alarm, HlcTimestamp, OutboxMessage, WriteOp, keys::StoreKey};

use crate::state::{ActiveScheduleRun, QueuedInput, ScheduledInput, StoredSchedule};

use super::*;

const WEBHOOK_WINDOW_LIMIT: usize = 256;

type ScheduleChange = (Option<StoredSchedule>, Option<StoredSchedule>);

pub(crate) struct ScriptSchedulePlan {
    digest: [u8; 32],
    batches: Vec<(SessionId, Vec<ScheduleChange>)>,
}

impl State {
    pub(crate) async fn script_schedule_plan(
        &self,
        checked: &octoii_protocol::config::CheckedConfig,
        now: u64,
    ) -> Result<ScriptSchedulePlan> {
        self.ensure_writer()?;
        let digest = checked.digest;
        let mut desired = BTreeMap::new();
        for declaration in &checked.schedules {
            let row = self.new_schedule(
                &CallerPrincipal::human_root(),
                declaration.spec.clone(),
                ScheduleSource::Script {
                    id: declaration.id.clone(),
                },
                Some(digest),
                now,
            )?;
            let spec = &row.view.schedule;
            if desired.insert((spec.session, spec.id), row).is_some() {
                return Err(GateError::AlreadyExists.into());
            }
        }
        let mut plans = Vec::new();
        for session in self.kernel.sessions() {
            let mut changes = Vec::new();
            let mut kept = 0;
            for previous in self.store.schedules(session.id).await? {
                let coordinate = &previous.view.schedule;
                if coordinate.host != self.kernel.host()
                    || !matches!(coordinate.source, ScheduleSource::Script { .. })
                {
                    kept += 1;
                    continue;
                }
                if let Some(mut next) = desired.remove(&(session.id, coordinate.id)) {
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
            let new_ids: Vec<_> = desired
                .keys()
                .filter(|(id, _)| *id == session.id)
                .copied()
                .collect();
            if kept + new_ids.len() > crate::state::SESSION_SCHEDULE_LIMIT {
                return Err(
                    GateError::InvalidRequest("Session schedule limit reached".into()).into(),
                );
            }
            for key in new_ids {
                changes.push((None, desired.remove(&key)));
            }
            plans.push((session.id, changes));
        }
        Ok(ScriptSchedulePlan {
            digest,
            batches: plans,
        })
    }

    pub(crate) async fn apply_script_schedule_plan(&self, plan: ScriptSchedulePlan) -> Result<()> {
        self.ensure_writer()?;
        if !self
            .store
            .approved_config()
            .await?
            .is_some_and(|approved| approved.digest == plan.digest)
        {
            return Err(GateError::Unauthorized.into());
        }
        // Check the entire plan before publishing any batch.
        for (session, changes) in &plan.batches {
            if changes.is_empty() {
                continue;
            }
            self.ensure_session_writer(*session)?;
            if changes
                .iter()
                .filter_map(|(old, new)| old.as_ref().or(new.as_ref()))
                .any(|row| {
                    self.active_schedules
                        .borrow()
                        .contains(&(*session, row.view.schedule.id))
                })
            {
                return Err(GateError::Stopping.into());
            }
        }
        for (session, changes) in plan.batches {
            if changes.is_empty() {
                continue;
            }
            self.store
                .replace_declared_schedules(session, &changes)
                .await?;
        }
        Ok(())
    }
}

impl LockedState<'_> {
    pub(crate) async fn schedule_command(
        &mut self,
        principal: &CallerPrincipal,
        request: ScheduleRequest,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.schedule_command_exact(principal, request, now_ms, None)
            .await
    }

    pub(super) async fn schedule_command_exact(
        &mut self,
        principal: &CallerPrincipal,
        request: ScheduleRequest,
        now_ms: u64,
        expected: Option<&Schedule>,
    ) -> Result<SyscallReply> {
        if let ScheduleRequest::List { session } = request {
            let sessions = match session {
                Some(session) => {
                    self.kernel
                        .authorize(principal, Operation::ReadSession(session), now_ms)?;
                    self.kernel
                        .session(session)
                        .ok_or(GateError::UnknownSession)?;
                    vec![session]
                }
                None => self
                    .kernel
                    .sessions()
                    .map(|row| row.id)
                    .filter(|session| {
                        self.kernel
                            .authorize(principal, Operation::ReadSession(*session), now_ms)
                            .is_ok()
                    })
                    .collect(),
            };
            let mut visible = Vec::new();
            for session in sessions {
                visible.extend(
                    self.store
                        .schedules(session)
                        .await?
                        .into_iter()
                        .filter(|row| !row.hidden && self.owns_schedule(principal, row))
                        .map(|row| row.view),
                );
            }
            return Ok(SyscallReply::Schedule(ScheduleReply::List(visible)));
        }
        self.ensure_writer()?;
        let result = match request {
            ScheduleRequest::Create { schedule } => {
                let mut row =
                    self.new_schedule(principal, schedule, ScheduleSource::User, None, now_ms)?;
                let coordinate = &row.view.schedule;
                if let Some(existing) = self
                    .store
                    .schedule(coordinate.session, coordinate.id)
                    .await?
                {
                    row = existing;
                } else {
                    self.commit_schedule(None, Some(&row), Vec::new(), Some(notice(&row, None)))
                        .await?;
                }
                ScheduleReply::Item(Box::new(row.view))
            }
            ScheduleRequest::SetEnabled {
                session,
                id,
                enabled,
            } => {
                let previous = self.manage_schedule(principal, session, id, now_ms).await?;
                check_schedule_review(expected, &previous.view.schedule)?;
                let mut next = previous.clone();
                let policy = next.view.schedule.policy;
                if enabled
                    && (policy
                        .expires_at_ms
                        .is_some_and(|expires| now_ms >= expires)
                        || policy.max_runs.is_some_and(|limit| next.view.runs >= limit))
                {
                    return Err(GateError::Expired.into());
                }
                next.view.schedule.enabled = enabled;
                let writes = if enabled {
                    Vec::new()
                } else {
                    self.cancel_unstarted_schedule(&mut next, now_ms).await?
                };
                self.commit_schedule(Some(&previous), Some(&next), writes, None)
                    .await?;
                ScheduleReply::Item(Box::new(next.view))
            }
            ScheduleRequest::Run { session, id } => {
                let previous = self.manage_schedule(principal, session, id, now_ms).await?;
                check_schedule_review(expected, &previous.view.schedule)?;
                let next = previous.clone();
                let row = self
                    .fire_schedule(previous, next, now_ms, now_ms, true)
                    .await?;
                ScheduleReply::Item(Box::new(row.view))
            }
            ScheduleRequest::Remove { session, id } => {
                let previous = self.manage_schedule(principal, session, id, now_ms).await?;
                let mut copy = previous.clone();
                let writes = self.cancel_unstarted_schedule(&mut copy, now_ms).await?;
                if matches!(copy.view.schedule.source, ScheduleSource::Script { .. }) {
                    copy.hidden = true;
                    copy.view.schedule.enabled = false;
                    self.commit_schedule(Some(&previous), Some(&copy), writes, None)
                        .await?;
                } else {
                    self.commit_schedule(Some(&previous), None, writes, None)
                        .await?;
                }
                ScheduleReply::Removed
            }
            ScheduleRequest::SubmitWebhook { webhook } => ScheduleReply::Item(Box::new(
                self.submit_schedule_webhook(principal, webhook, now_ms)
                    .await?
                    .view,
            )),
            ScheduleRequest::List { .. } => unreachable!("list handled without a writer"),
        };
        Ok(SyscallReply::Schedule(result))
    }
}

impl State {
    fn new_schedule(
        &self,
        principal: &CallerPrincipal,
        spec: ScheduleSpec,
        source: ScheduleSource,
        graph: Option<[u8; 32]>,
        now: u64,
    ) -> Result<StoredSchedule> {
        let owner = principal.proc_claims().map(|claims| claims.instance);
        if owner.is_some_and(|instance| {
            self.kernel
                .proc(instance)
                .is_ok_and(|record| record.depth() != 0)
        }) && !matches!(spec.trigger, Trigger::Once { .. })
        {
            return Err(GateError::DelegationDepth.into());
        }
        self.authorize_schedule(principal, spec.session, &spec.trigger, &spec.target, now)?;
        spec.validate(now, owner.is_some())?;
        if spec.policy.overlap == OverlapPolicy::CancelPrevious
            && !matches!(spec.target, ScheduleTarget::Spawn { .. })
        {
            return Err(GateError::Unsupported(
                "cancel-previous requires a scheduled spawn".into(),
            )
            .into());
        }
        let host = spec.host.unwrap_or_else(|| self.kernel.host());
        if host != self.kernel.host() {
            return Err(GateError::Unsupported(
                "this Session has no schedule execution grant on that host".into(),
            )
            .into());
        }
        let generation = self.checkout_generation(spec.session)?;
        let wire = match &source {
            ScheduleSource::User => postcard::to_stdvec(&(&spec, host, owner, generation)),
            ScheduleSource::Script { id } => postcard::to_stdvec(&(host, spec.session, id)),
        }
        .map_err(host_error)?;
        let digest = blake3::derive_key("octoii/v1/schedule", &wire);
        let id = ScheduleId(*digest.first_chunk().expect("schedule digest prefix"));
        let next_at_ms = spec.trigger.first_due(now)?;
        let anchor = owner.or(match &spec.target {
            ScheduleTarget::Wake { target, .. } => Some(*target),
            _ => match spec.trigger {
                Trigger::Event(
                    ScheduleEvent::ProcDone { target } | ScheduleEvent::ProcBlocked { target },
                ) => Some(target),
                _ => None,
            },
        });
        Ok(StoredSchedule {
            view: ScheduleView {
                schedule: Schedule {
                    id,
                    session: spec.session,
                    title: spec.title,
                    host,
                    trigger: spec.trigger,
                    target: spec.target,
                    policy: spec.policy,
                    source,
                    enabled: true,
                },
                next_at_ms,
                runs: 0,
                recent: Vec::new(),
            },
            owner,
            anchor,
            checkout_generation: generation,
            graph,
            hidden: false,
            last_admitted_ms: None,
            active: None,
            queued: None,
            event_watermark: None,
            webhook_nonces: Vec::new(),
        })
    }

    fn authorize_schedule(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        trigger: &Trigger,
        target: &ScheduleTarget,
        now: u64,
    ) -> Result<()> {
        if let ScheduleTarget::Spawn { spec } = target {
            self.kernel.authorize(
                principal,
                Operation::CreateExecutor(ExecutorEntrance::IndependentSchedule(session)),
                now,
            )?;
            if !spec.granted_caps.is_empty()
                || !matches!(spec.context, octoii_core::ContextMode::Fresh)
                || spec.driver.is_remote()
            {
                return Err(GateError::Unauthorized.into());
            }
        } else {
            self.kernel
                .authorize(principal, Operation::ScheduleSession(session), now)?;
        }
        if let ScheduleTarget::Wake { target, fresh, .. } = target {
            self.kernel
                .authorize(principal, Operation::SendProc(*target), now)?;
            self.kernel
                .authorize(principal, Operation::Wake(*target), now)?;
            if self.delivery_target(*target)? != session
                || (*fresh && self.kernel.proc(*target)?.kind != ProcKind::Agent)
            {
                return Err(GateError::Unauthorized.into());
            }
        }
        if let Trigger::Event(
            ScheduleEvent::ProcDone { target } | ScheduleEvent::ProcBlocked { target },
        ) = trigger
        {
            self.kernel
                .authorize(principal, Operation::ReadProc(*target), now)?;
            if self.kernel.proc(*target)?.session_id != session {
                return Err(GateError::Unauthorized.into());
            }
        }
        if matches!(target, ScheduleTarget::Script { .. }) && !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        Ok(())
    }

    fn owns_schedule(&self, principal: &CallerPrincipal, row: &StoredSchedule) -> bool {
        principal.is_human()
            || principal
                .proc_claims()
                .is_some_and(|claims| row.owner == Some(claims.instance))
    }

    async fn manage_schedule(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        id: ScheduleId,
        now: u64,
    ) -> Result<StoredSchedule> {
        self.kernel
            .authorize(principal, Operation::ScheduleSession(session), now)?;
        let row = self
            .store
            .schedule(session, id)
            .await?
            .ok_or(GateError::Unauthorized)?;
        if row.hidden
            || row.view.schedule.host != self.kernel.host()
            || !self.owns_schedule(principal, &row)
        {
            return Err(GateError::Unauthorized.into());
        }
        self.ensure_session_writer(session)?;
        if self.active_schedules.borrow().contains(&(session, id)) {
            return Err(GateError::Stopping.into());
        }
        Ok(row)
    }
}

impl LockedState<'_> {
    async fn submit_schedule_webhook(
        &mut self,
        principal: &CallerPrincipal,
        webhook: Webhook,
        now: u64,
    ) -> Result<StoredSchedule> {
        self.kernel
            .authorize(principal, Operation::ReadSession(webhook.session), now)?;
        let previous = self
            .store
            .schedule(webhook.session, webhook.id)
            .await?
            .ok_or(GateError::Unauthorized)?;
        let schedule = &previous.view.schedule;
        let Trigger::Event(ScheduleEvent::Webhook { signer }) = schedule.trigger else {
            return Err(GateError::Unauthorized.into());
        };
        if schedule.host != self.kernel.host() || !schedule.enabled {
            return Err(GateError::Unauthorized.into());
        }
        webhook.verify(signer, now)?;
        let mut next = previous.clone();
        next.webhook_nonces
            .retain(|(_, issued)| now.saturating_sub(*issued) < Webhook::MAX_AGE_MS);
        if next.webhook_nonces.len() >= WEBHOOK_WINDOW_LIMIT
            || next
                .webhook_nonces
                .iter()
                .any(|(nonce, _)| *nonce == webhook.nonce)
        {
            return Err(GateError::AlreadyExists.into());
        }
        next.webhook_nonces.push((webhook.nonce, webhook.issued_ms));
        self.fire_schedule(previous, next, webhook.issued_ms, now, false)
            .await
    }
}

impl State {
    async fn commit_schedule(
        &self,
        previous: Option<&StoredSchedule>,
        next: Option<&StoredSchedule>,
        writes: Vec<octoii_storage::WriteOp>,
        update: Option<ScheduleNotice>,
    ) -> Result<()> {
        let row = next.or(previous).expect("schedule commit has a row");
        self.ensure_session_writer(row.view.schedule.session)?;
        let proc = row
            .anchor
            .and_then(|anchor| self.kernel.proc(anchor).ok())
            .or_else(|| {
                self.kernel.processes().find(|proc| {
                    proc.session_id == row.view.schedule.session
                        && proc.host == row.view.schedule.host
                })
            });
        let entry = proc.zip(update).map(|(proc, update)| {
            (
                proc,
                ProcEntry {
                    key: EntryKey {
                        run_id: RunId(hex::encode(rand::random::<[u8; 16]>())),
                        entry_id: EntryId("schedule".into()),
                    },
                    dispatch_id: None,
                    revision: 1,
                    body: EntryBody::Status(StatusEntry::Schedule(update)),
                },
            )
        });
        self.store
            .write_schedule(previous, next, writes, entry)
            .await
    }

    fn schedule_principal(&self, row: &StoredSchedule, now: u64) -> Result<CallerPrincipal> {
        let schedule = &row.view.schedule;
        if self.checkout_generation(schedule.session)? != row.checkout_generation {
            return Err(GateError::StaleWorkspace.into());
        }
        let principal = if let Some(owner) = row.owner {
            CallerPrincipal::from_proc_claims(
                self.kernel.proc_claims(owner, now.saturating_add(1_000))?,
            )
        } else {
            CallerPrincipal::human_root()
        };
        self.authorize_schedule(
            &principal,
            schedule.session,
            &schedule.trigger,
            &schedule.target,
            now,
        )?;
        Ok(principal)
    }
}

impl LockedState<'_> {
    async fn fire_schedule(
        &mut self,
        previous: StoredSchedule,
        mut row: StoredSchedule,
        at: u64,
        now: u64,
        manual: bool,
    ) -> Result<StoredSchedule> {
        let coordinate = (row.view.schedule.session, row.view.schedule.id);
        self.ensure_session_writer(coordinate.0)?;
        let active = self.active_schedules.clone();
        if !active.borrow_mut().insert(coordinate) {
            return Err(GateError::Stopping.into());
        }
        let _reservation = ScheduleReservation { active, coordinate };
        let schedule = &row.view.schedule;
        let policy = schedule.policy;
        let live = policy.expires_at_ms.is_none_or(|end| now < end)
            && policy.max_runs.is_none_or(|limit| row.view.runs < limit);
        if !live || !manual && !schedule.enabled {
            row.view.schedule.enabled = false;
            row.view.next_at_ms = None;
            row.queued = None;
            let writes = self.cancel_unstarted_schedule(&mut row, now).await?;
            self.commit_schedule(Some(&previous), Some(&row), writes, None)
                .await?;
            return Ok(row);
        }
        let execution = self.schedule_principal(&row, now);
        let approved = self.approved_schedule_graph(&row).await?;
        let in_agent_cooldown = row.owner.is_some()
            && !matches!(schedule.trigger, Trigger::Once { .. })
            && row
                .last_admitted_ms
                .is_some_and(|prior| now.saturating_sub(prior) < MIN_AGENT_INTERVAL_MS);
        let mut run = ScheduleRun {
            id: DispatchId(rand::random()),
            scheduled_ms: at,
            observed_ms: now,
            status: ScheduleRunStatus::Skipped,
        };
        let principal = match execution {
            Ok(principal) if approved => principal,
            _ => {
                run.status = ScheduleRunStatus::Blocked;
                remember(&mut row, run);
                self.commit_schedule(
                    Some(&previous),
                    Some(&row),
                    Vec::new(),
                    Some(notice(&row, Some(run))),
                )
                .await?;
                return Ok(row);
            }
        };
        if in_agent_cooldown {
            // Manual and event-triggered agent requests share the recurring rate floor.
        } else if row.active.is_some() {
            match policy.overlap {
                OverlapPolicy::SkipIfRunning => {}
                OverlapPolicy::QueueOne => {
                    row.queued.get_or_insert((at, manual));
                }
                OverlapPolicy::CancelPrevious => {
                    if let Some(proc) = row.active.and_then(|active| active.proc) {
                        let current = self.store.schedule(coordinate.0, coordinate.1).await?;
                        if current.as_ref() != Some(&previous) {
                            return Err(GateError::InvalidTransition.into());
                        }
                        let stop = self
                            .stop(
                                &principal,
                                &ProcRef::local(proc.proc_id.to_string()),
                                Cascade::No,
                                now,
                            )
                            .await;
                        if stop.is_ok()
                            && self
                                .kernel
                                .proc(proc)
                                .is_ok_and(|row| row.state.is_terminal())
                        {
                            row.active = None;
                            row.queued = Some((at, manual));
                        } else {
                            run.status = ScheduleRunStatus::Blocked;
                        }
                    }
                }
            }
        } else if policy.overlap == OverlapPolicy::SkipIfRunning
            && let ScheduleTarget::Wake { target, .. } = schedule.target
            && self.kernel.proc(target)?.state != ProcState::Idle
        {
            // A turn outside this schedule also occupies the wake target.
        } else {
            row.last_admitted_ms = Some(now);
            row.view.runs = row.view.runs.checked_add(1).ok_or_else(|| {
                GateError::InvalidRequest("schedule run counter exhausted".into())
            })?;
            if policy.max_runs == Some(row.view.runs) {
                row.view.next_at_ms = None;
                row.queued = None;
            }
            match row.view.schedule.target.clone() {
                ScheduleTarget::Notify { .. } => {
                    run.status = ScheduleRunStatus::Done;
                    if policy.max_runs == Some(row.view.runs) {
                        row.view.schedule.enabled = false;
                    }
                }
                ScheduleTarget::Wake {
                    target,
                    message,
                    fresh,
                } => {
                    run.status = ScheduleRunStatus::Queued;
                    row.active = Some(ActiveScheduleRun {
                        run,
                        proc: Some(target),
                        manual,
                    });
                    remember(&mut row, run);
                    let alarm = wake_alarm(&row, target, message, now, run.id)?;
                    let key = StoreKey::Alarm(run.id.0).encode();
                    let reference = StoreKey::ScheduleDelivery(run.id.0).encode();
                    let scheduled = ScheduledInput {
                        id: row.view.schedule.id,
                        fresh,
                    };
                    self.commit_schedule(
                        Some(&previous),
                        Some(&row),
                        vec![
                            WriteOp::ExpectAbsent { key: key.clone() },
                            WriteOp::ExpectAbsent {
                                key: reference.clone(),
                            },
                            WriteOp::Put {
                                key,
                                value: octoii_storage::codec::encode_record(&alarm)?.into(),
                                blobs: Vec::new(),
                            },
                            WriteOp::Put {
                                key: reference,
                                value: octoii_storage::codec::encode_record(&scheduled)?.into(),
                                blobs: Vec::new(),
                            },
                        ],
                        Some(notice(&row, Some(run))),
                    )
                    .await?;
                    return Ok(row);
                }
                ScheduleTarget::Spawn { spec } => {
                    row = self
                        .start_schedule_action(previous, row, run, manual)
                        .await?;
                    let outcome = self
                        .execute_scheduled_spawn(&row, principal, *spec, now)
                        .await;
                    return self.record_schedule_action(row, outcome, now).await;
                }
                ScheduleTarget::Script { source } => {
                    row = self
                        .start_schedule_action(previous, row, run, manual)
                        .await?;
                    let outcome = self.execute_schedule_script(&row, &source, now).await;
                    return self.record_schedule_action(row, outcome, now).await;
                }
            }
        }
        remember(&mut row, run);
        self.commit_schedule(
            Some(&previous),
            Some(&row),
            Vec::new(),
            Some(notice(&row, Some(run))),
        )
        .await?;
        Ok(row)
    }
}

impl State {
    async fn start_schedule_action(
        &self,
        previous: StoredSchedule,
        mut row: StoredSchedule,
        mut run: ScheduleRun,
        manual: bool,
    ) -> Result<StoredSchedule> {
        run.status = ScheduleRunStatus::Running;
        row.active = Some(ActiveScheduleRun {
            run,
            proc: None,
            manual,
        });
        remember(&mut row, run);
        self.commit_schedule(Some(&previous), Some(&row), Vec::new(), None)
            .await?;
        Ok(row)
    }

    async fn record_schedule_action(
        &self,
        previous: StoredSchedule,
        outcome: Result<Option<ProcInstance>>,
        now: u64,
    ) -> Result<StoredSchedule> {
        let mut row = previous.clone();
        let mut active = row.active.take().expect("scheduled action was reserved");
        active.run.observed_ms = now;
        let status = match outcome {
            Ok(Some(proc)) => {
                active.proc = Some(proc);
                row.active = Some(active);
                ScheduleRunStatus::Running
            }
            Ok(None) => ScheduleRunStatus::Done,
            Err(error) => {
                tracing::warn!(%error, "scheduled action did not complete");
                match error {
                    DaemonError::Gate(
                        GateError::Unauthorized
                        | GateError::AccessEscalation
                        | GateError::StaleWorkspace
                        | GateError::Expired,
                    ) => ScheduleRunStatus::Blocked,
                    DaemonError::Gate(GateError::InvalidRequest(_) | GateError::Unsupported(_)) => {
                        ScheduleRunStatus::Failed
                    }
                    _ => ScheduleRunStatus::Unknown,
                }
            }
        };
        active.run.status = status;
        remember(&mut row, active.run);
        self.commit_schedule(
            Some(&previous),
            Some(&row),
            Vec::new(),
            matches!(
                status,
                ScheduleRunStatus::Failed | ScheduleRunStatus::Blocked | ScheduleRunStatus::Unknown
            )
            .then(|| notice(&row, Some(active.run))),
        )
        .await?;
        Ok(row)
    }
}

impl LockedState<'_> {
    async fn execute_scheduled_spawn(
        &mut self,
        row: &StoredSchedule,
        principal: CallerPrincipal,
        spec: SpawnRequest,
        now: u64,
    ) -> Result<Option<ProcInstance>> {
        let session = self.schedule_spawn_session(row, now).await?;
        let principal = if row.owner.is_none() {
            CallerPrincipal::host_schedule()
        } else {
            principal
        };
        let socket = self.tool_socket.clone();
        let response = Box::pin(self.spawn(
            &principal,
            Start::Existing(ExecutorEntrance::IndependentSchedule(session)),
            spec,
            &socket,
            now,
        ))
        .await?;
        let SyscallReply::Spawned(proc) = response else {
            return Err(host_error("scheduled spawn did not return a Proc"));
        };
        Ok(Some(proc.instance()))
    }
}

impl State {
    async fn schedule_spawn_session(
        &mut self,
        row: &StoredSchedule,
        now: u64,
    ) -> Result<SessionId> {
        let schedule = &row.view.schedule;
        // Managed spawns are bound to the caller's Session by the executor Gate.
        if row.owner.is_some() || matches!(schedule.trigger, Trigger::Once { .. }) {
            return Ok(schedule.session);
        }

        let workspace = self
            .kernel
            .session(schedule.session)
            .ok_or(GateError::UnknownSession)?
            .workspace;
        let coordinate =
            postcard::to_stdvec(&(schedule.host, workspace, schedule.session, schedule.id))
                .map_err(host_error)?;
        let digest = blake3::derive_key("octoii/v1/schedule/session", &coordinate);
        let id = SessionId(
            *digest
                .first_chunk()
                .expect("schedule Session digest prefix"),
        );
        if let Some(existing) = self.kernel.session(id) {
            if existing.workspace != workspace {
                return Err(GateError::Unauthorized.into());
            }
        } else {
            let destination = SessionRecord {
                id,
                workspace,
                title: schedule.title.clone(),
                created_ms: now,
            };
            self.persist_new_session(&CallerPrincipal::human_root(), &destination, now)
                .await?;
        }
        Ok(id)
    }
}

impl LockedState<'_> {
    async fn execute_schedule_script(
        &mut self,
        row: &StoredSchedule,
        source: &str,
        now: u64,
    ) -> Result<Option<ProcInstance>> {
        use octoii_script::Progress;

        let worker_limit = self.schedule_workers.clone();
        let permit = self
            .unlocked(worker_limit.acquire_owned())
            .await
            .map_err(host_error)?;
        #[cfg(test)]
        let delay = self.schedule_vm_delay.take();
        let (mut updates, settlements) = start_schedule_vm(
            source.to_owned(),
            now,
            permit,
            #[cfg(test)]
            delay,
        );
        let mut proc = None;
        let mut remaining_calls = 16;
        loop {
            let progress = self
                .unlocked(updates.recv())
                .await
                .ok_or_else(|| host_error("scheduled script worker ended"))?
                .map_err(host_error)?;
            match progress {
                Progress::Returned(_) => return Ok(proc),
                Progress::Waiting(calls)
                    if proc.is_none() && calls.len() == 1 && remaining_calls > 0 =>
                {
                    remaining_calls -= 1;
                    let now = self.clock.now_ms();
                    let active = row.active.ok_or(GateError::InvalidTransition)?;
                    if !self.can_dispatch_schedule(row, active, now).await? {
                        return Err(GateError::Expired.into());
                    }
                    let call = &calls[0];
                    let value = match call.function.as_str() {
                        "proc.status" => {
                            let target: ProcInstance =
                                serde_json::from_str(&call.arguments).map_err(host_error)?;
                            let target = self.kernel.proc(target)?;
                            if target.session_id != row.view.schedule.session
                                || target.host != self.kernel.host()
                            {
                                return Err(GateError::Unauthorized.into());
                            }
                            serde_json::to_string(&target.state).map_err(host_error)?
                        }
                        "proc.spawn" => {
                            let spec: SpawnRequest =
                                serde_json::from_str(&call.arguments).map_err(host_error)?;
                            self.authorize_schedule(
                                &CallerPrincipal::human_root(),
                                row.view.schedule.session,
                                &row.view.schedule.trigger,
                                &ScheduleTarget::Spawn {
                                    spec: Box::new(spec.clone()),
                                },
                                now,
                            )?;
                            proc = self
                                .execute_scheduled_spawn(
                                    row,
                                    CallerPrincipal::human_root(),
                                    spec,
                                    now,
                                )
                                .await?;
                            serde_json::to_string(&proc).map_err(host_error)?
                        }
                        _ => return Err(GateError::Unauthorized.into()),
                    };
                    if settlements.try_send((call.id, value)).is_err() {
                        return proc.map_or_else(
                            || Err(host_error("scheduled script worker stopped")),
                            |proc| Ok(Some(proc)),
                        );
                    }
                }
                Progress::Threw(error) if proc.is_none() => {
                    return Err(GateError::InvalidRequest(error.message).into());
                }
                _ if proc.is_some() => return Ok(proc),
                _ => {
                    return Err(GateError::InvalidRequest(
                        "scheduled script exhausted its execution or spawn budget".into(),
                    )
                    .into());
                }
            }
        }
    }

    pub(super) async fn poll_schedules(&mut self, session: SessionId, now: u64) -> Result<()> {
        self.ensure_session_writer(session)?;
        let store = self.store.prepare_session_store(session)?;
        let rows = self.unlocked(store.schedules()).await?;
        self.ensure_session_writer(session)?;
        for row in rows {
            if !row.hidden
                && !self
                    .active_schedules
                    .borrow()
                    .contains(&(session, row.view.schedule.id))
                && row.view.schedule.host == self.kernel.host()
                && let Err(error) = self.poll_schedule(row, now).await
            {
                tracing::debug!(%error, "scheduled work could not advance");
            }
        }
        Ok(())
    }

    async fn poll_schedule(&mut self, mut prior: StoredSchedule, now: u64) -> Result<()> {
        if let Some(active) = prior.active {
            let status = match &prior.view.schedule.target {
                ScheduleTarget::Wake { .. } => {
                    let status = self
                        .store
                        .scheduled_dispatch_status(prior.view.schedule.session, active.run.id)
                        .await?;
                    if status.is_none() && !self.can_dispatch_schedule(&prior, active, now).await? {
                        let mut next = prior.clone();
                        let writes = cancel_queued(&mut next);
                        self.commit_schedule(Some(&prior), Some(&next), writes, None)
                            .await?;
                        return Ok(());
                    }
                    status.unwrap_or(ScheduleRunStatus::Queued)
                }
                _ => match active
                    .proc
                    .and_then(|instance| self.kernel.proc(instance).ok())
                    .map(|row| &row.state)
                {
                    Some(ProcState::Exited { code: Some(0) }) => ScheduleRunStatus::Done,
                    Some(ProcState::Exited { .. } | ProcState::Failed { .. }) => {
                        ScheduleRunStatus::Failed
                    }
                    Some(ProcState::Unknown | ProcState::Lost) | None => ScheduleRunStatus::Unknown,
                    _ => ScheduleRunStatus::Running,
                },
            };
            if status != active.run.status {
                let mut next = prior.clone();
                let run = ScheduleRun {
                    status,
                    observed_ms: now,
                    ..active.run
                };
                next.active = matches!(
                    status,
                    ScheduleRunStatus::Queued | ScheduleRunStatus::Running
                )
                .then_some(ActiveScheduleRun { run, ..active });
                remember(&mut next, run);
                let visible = status == ScheduleRunStatus::Done && active.proc.is_some()
                    || matches!(
                        status,
                        ScheduleRunStatus::Failed
                            | ScheduleRunStatus::Blocked
                            | ScheduleRunStatus::Unknown
                    );
                self.commit_schedule(
                    Some(&prior),
                    Some(&next),
                    Vec::new(),
                    visible.then(|| notice(&next, Some(run))),
                )
                .await?;
                prior = next;
            }
        }
        let mut next = prior.clone();
        let policy = next.view.schedule.policy;
        let exhausted =
            policy.max_runs.is_some_and(|limit| next.view.runs >= limit) && next.active.is_none();
        let expired = policy.expires_at_ms.is_some_and(|expires| now >= expires);
        if (exhausted || expired) && next.view.schedule.enabled {
            next.view.schedule.enabled = false;
            next.view.next_at_ms = None;
            let writes = cancel_queued(&mut next);
            self.commit_schedule(Some(&prior), Some(&next), writes, None)
                .await?;
            return Ok(());
        }
        if let Some((at, manual)) = next.queued.filter(|_| next.active.is_none()) {
            next.queued = None;
            self.fire_schedule(prior, next, at, now, manual).await?;
            return Ok(());
        }
        if !prior.view.schedule.enabled {
            return Ok(());
        }
        if let Some(at) = next.view.next_at_ms.filter(|at| *at <= now) {
            let schedule = &next.view.schedule;
            next.view.next_at_ms = schedule.trigger.next_after(at, now)?;
            if schedule.trigger.should_fire(at, now, schedule.policy) {
                self.fire_schedule(prior, next, at, now, false).await?;
            } else {
                remember(
                    &mut next,
                    ScheduleRun {
                        id: DispatchId(rand::random()),
                        scheduled_ms: at,
                        observed_ms: now,
                        status: ScheduleRunStatus::Skipped,
                    },
                );
                self.commit_schedule(Some(&prior), Some(&next), Vec::new(), None)
                    .await?;
            }
            return Ok(());
        }
        let event = self.schedule_event_time(&prior, now)?;
        let watermark = event.map(|(digest, _)| digest);
        if watermark != prior.event_watermark {
            next.event_watermark = watermark;
            if let Some((_, at)) = event {
                self.fire_schedule(prior, next, at, now, false).await?;
            } else {
                self.commit_schedule(Some(&prior), Some(&next), Vec::new(), None)
                    .await?;
            }
        }
        Ok(())
    }
}

impl State {
    fn schedule_event_time(
        &self,
        row: &StoredSchedule,
        now: u64,
    ) -> Result<Option<([u8; 32], u64)>> {
        let (target, blocked) = match row.view.schedule.trigger {
            Trigger::Event(ScheduleEvent::ProcDone { target }) => (target, false),
            Trigger::Event(ScheduleEvent::ProcBlocked { target }) => (target, true),
            _ => return Ok(None),
        };
        let Ok(proc) = self.kernel.proc(target) else {
            return Ok(None);
        };
        let at = if blocked && matches!(proc.state, ProcState::Blocked { .. }) {
            now
        } else if !blocked && matches!(proc.state, ProcState::Exited { .. }) {
            proc.exited_ms.unwrap_or(now)
        } else {
            return Ok(None);
        };
        let wire =
            postcard::to_stdvec(&(target, &proc.state, proc.exited_ms)).map_err(host_error)?;
        Ok(Some((*blake3::hash(&wire).as_bytes(), at)))
    }

    async fn can_dispatch_schedule(
        &self,
        row: &StoredSchedule,
        active: ActiveScheduleRun,
        now: u64,
    ) -> Result<bool> {
        Ok((row.view.schedule.enabled || active.manual)
            && row
                .view
                .schedule
                .policy
                .expires_at_ms
                .is_none_or(|expires| now < expires)
            && self.schedule_principal(row, now).is_ok()
            && self.approved_schedule_graph(row).await?)
    }

    pub(super) async fn scheduled_input_fresh(
        &self,
        session: SessionId,
        id: DispatchId,
        input: &QueuedInput,
        now: u64,
    ) -> Result<Option<bool>> {
        let Some(scheduled) = self.store.schedule_delivery(session, id).await? else {
            return Ok(Some(false));
        };
        let Some(row) = self.store.schedule(session, scheduled.id).await? else {
            return Ok(None);
        };
        let Some(active) = row
            .active
            .filter(|active| active.run.id == id && active.proc == Some(input.target))
        else {
            return Ok(None);
        };
        Ok(self
            .can_dispatch_schedule(&row, active, now)
            .await?
            .then_some(scheduled.fresh))
    }

    async fn approved_schedule_graph(&self, row: &StoredSchedule) -> Result<bool> {
        match row.graph {
            None => Ok(true),
            Some(graph) => Ok(self
                .store
                .approved_config()
                .await?
                .is_some_and(|approved| approved.digest == graph)),
        }
    }

    async fn cancel_unstarted_schedule(
        &self,
        row: &mut StoredSchedule,
        now: u64,
    ) -> Result<Vec<WriteOp>> {
        if let Some(mut active) = row
            .active
            .filter(|active| active.run.status == ScheduleRunStatus::Queued)
            && let Some(status) = self
                .store
                .scheduled_dispatch_status(row.view.schedule.session, active.run.id)
                .await?
        {
            active.run.status = status;
            active.run.observed_ms = now;
            row.active = (status == ScheduleRunStatus::Running).then_some(active);
            remember(row, active.run);
        }
        Ok(cancel_queued(row))
    }
}

type ScheduleCoordinates = (SessionId, ScheduleId);

struct ScheduleReservation {
    active: Rc<std::cell::RefCell<std::collections::BTreeSet<ScheduleCoordinates>>>,
    coordinate: ScheduleCoordinates,
}

impl Drop for ScheduleReservation {
    fn drop(&mut self) {
        self.active.borrow_mut().remove(&self.coordinate);
    }
}

type ScriptProgress = std::result::Result<octoii_script::Progress, String>;
type ScriptSettlement = (u32, String);

fn start_schedule_vm(
    source: String,
    now: u64,
    permit: tokio::sync::OwnedSemaphorePermit,
    #[cfg(test)] delay: Option<(tokio::sync::oneshot::Sender<()>, Duration)>,
) -> (
    tokio::sync::mpsc::Receiver<ScriptProgress>,
    tokio::sync::mpsc::Sender<ScriptSettlement>,
) {
    use octoii_script::{
        Host, Limits, Progress, RunOptions, Script, Settlement, SettlementOutcome, SourceFormat,
    };

    let (updates, results) = tokio::sync::mpsc::channel(1);
    let (settlements, mut replies) = tokio::sync::mpsc::channel::<ScriptSettlement>(1);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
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
        let time = i64::try_from(now).unwrap_or(i64::MAX);
        let (mut script, initial) = Script::start_configured(
            &source,
            &host,
            RunOptions {
                format: SourceFormat::TypeScript,
                ..RunOptions::default()
            },
            time,
        );
        let mut progress = Ok(initial);
        loop {
            let waiting = matches!(progress, Ok(Progress::Waiting(_)));
            if updates.blocking_send(progress).is_err() || !waiting {
                return;
            }
            let Some((id, value)) = replies.blocking_recv() else {
                return;
            };
            progress = script
                .settle(
                    &[Settlement {
                        id,
                        outcome: SettlementOutcome::Fulfilled(&value),
                    }],
                    time,
                )
                .map_err(|error| error.to_string());
        }
    });
    (results, settlements)
}

pub(super) async fn dispatch(
    state: Rc<Mutex<State>>,
    principal: CallerPrincipal,
    request: ScheduleRequest,
    now: u64,
    expected: Option<Schedule>,
) -> Result<SyscallReply> {
    tokio::task::spawn_local(async move {
        LockedState::lock(&state)
            .await
            .schedule_command_exact(&principal, request, now, expected.as_ref())
            .await
    })
    .await
    .map_err(host_error)?
}

fn check_schedule_review(expected: Option<&Schedule>, current: &Schedule) -> Result<()> {
    if expected.is_some_and(|expected| expected != current) {
        return Err(GateError::InvalidRequest("The schedule changed after review".into()).into());
    }
    Ok(())
}

fn remember(row: &mut StoredSchedule, run: ScheduleRun) {
    row.view.recent.retain(|prior| prior.id != run.id);
    row.view.recent.insert(0, run);
    row.view.recent.truncate(RECENT_RUNS);
}

fn cancel_queued(row: &mut StoredSchedule) -> Vec<WriteOp> {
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

fn wake_alarm(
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

fn notice(row: &StoredSchedule, run: Option<ScheduleRun>) -> ScheduleNotice {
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

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};
    use octoii_core::{HostId, schedule::SchedulePolicy};

    use super::*;

    #[test]
    fn recurring_spawn_and_script_reuse_dedicated_sessions_across_restart() {
        super::super::test_hub::run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let profile_path = directory.path().join("profile");
            let work = directory.path().join("work");
            std::fs::create_dir(&work).unwrap();
            let profile = crate::LocalProfile::init(&profile_path).await.unwrap();
            let socket = profile_path.join(octoii_protocol::rpc::SOCKET_NAME);
            let runtime = ProcManager::open(&profile, socket.clone(), None)
                .await
                .unwrap();
            let human = CallerPrincipal::human_root();
            let SyscallReply::Workspace(workspace) = runtime
                .call(
                    &human,
                    Syscall::WorkspaceRegister {
                        path: work,
                        id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected workspace")
            };
            let SyscallReply::Session(source) = runtime
                .call(
                    &human,
                    Syscall::SessionCreate {
                        workspace: workspace.id,
                        title: "Recurring fixture source".into(),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected source Session")
            };
            let spec = SpawnRequest {
                kind: ProcKind::Agent,
                driver: DriverKind::Builtin,
                ..Default::default()
            };
            let SyscallReply::Spawned(anchor) = runtime
                .call(
                    &human,
                    Syscall::Spawn {
                        session: source.id,
                        spec: spec.clone(),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected source Proc")
            };
            let now = runtime.now();
            let mut state = LockedState::lock(&runtime.state).await;
            let script = format!(
                "return await tools.proc.spawn({});",
                serde_json::to_string(&spec).unwrap()
            );
            let mut ids = Vec::new();
            for (title, target) in [
                (
                    "Recurring Spawn",
                    ScheduleTarget::Spawn {
                        spec: Box::new(spec),
                    },
                ),
                (
                    "Recurring Script",
                    ScheduleTarget::Script { source: script },
                ),
                (
                    "Silent preflight",
                    ScheduleTarget::Script {
                        source: format!(
                            "const state = await tools.proc.status({});\nif (state == null) throw new Error('missing Proc status');",
                            serde_json::to_string(&anchor.instance()).unwrap(),
                        ),
                    },
                ),
            ] {
                let SyscallReply::Schedule(ScheduleReply::Item(item)) = state
                    .schedule_command(
                        &human,
                        ScheduleRequest::Create {
                            schedule: ScheduleSpec {
                                session: source.id,
                                title: title.into(),
                                host: None,
                                trigger: Trigger::Interval { every_ms: 60_000 },
                                target,
                                policy: SchedulePolicy {
                                    max_runs: Some(2),
                                    ..Default::default()
                                },
                            },
                        },
                        now,
                    )
                    .await
                    .unwrap()
                else {
                    panic!("expected a schedule");
                };
                ids.push(item.schedule.id);
            }
            assert_eq!(state.kernel.sessions().count(), 1);
            let first = run_recurring_schedules(&mut state, source.id, &ids, now).await;
            assert_ne!(first[0].0, first[1].0);
            assert_eq!(state.kernel.sessions().count(), 3);
            let entries = state.store.entries(&anchor, None).await.unwrap().entries;
            assert!(ids.iter().all(|id| entries.iter().any(|(_, entry)| {
                matches!(&entry.body, EntryBody::Status(StatusEntry::Schedule(notice))
                    if notice.id == *id && notice.session == source.id && notice.status.is_none())
            })));
            drop(state);
            drop(runtime);

            let runtime = ProcManager::open(&profile, socket, None).await.unwrap();
            let mut state = LockedState::lock(&runtime.state).await;
            let second = run_recurring_schedules(&mut state, source.id, &ids, now + 1).await;
            for ((first_session, first_proc), (session, proc)) in first.into_iter().zip(second) {
                assert_eq!(first_session, session);
                assert_ne!(first_proc, proc);
                assert_ne!(session, source.id);
                assert_eq!(
                    state.kernel.session(session).unwrap().workspace,
                    workspace.id
                );
                assert!(state.store.schedules(session).await.unwrap().is_empty());
            }
            assert_eq!(state.kernel.sessions().count(), 3);
        });
    }

    async fn run_recurring_schedules(
        state: &mut LockedState<'_>,
        source: SessionId,
        ids: &[ScheduleId],
        now: u64,
    ) -> Vec<(SessionId, ProcInstance)> {
        let human = CallerPrincipal::human_root();
        let mut processes = Vec::new();
        for &id in ids {
            let SyscallReply::Schedule(ScheduleReply::Item(item)) = state
                .schedule_command(
                    &human,
                    ScheduleRequest::Run {
                        session: source,
                        id,
                    },
                    now,
                )
                .await
                .unwrap()
            else {
                panic!("expected schedule history");
            };
            assert_eq!(item.schedule.session, source);
            let row = state.store.schedule(source, id).await.unwrap().unwrap();
            if let Some(instance) = row.active.and_then(|run| run.proc) {
                let proc = state.kernel.proc(instance).unwrap();
                assert!(proc.spawned_by.is_none());
                processes.push((proc.session_id, instance));
                state
                    .stop(
                        &human,
                        &ProcRef::local(instance.proc_id.to_string()),
                        Cascade::No,
                        now,
                    )
                    .await
                    .unwrap();
            } else {
                assert_eq!(item.schedule.title, "Silent preflight");
                assert_eq!(item.recent[0].status, ScheduleRunStatus::Done);
            }
        }
        state.poll_schedules(source, now).await.unwrap();
        assert_eq!(processes.len(), 2);
        processes
    }

    #[test]
    fn schedule_occurrences_and_signed_webhook_dedup_survive_restart() {
        super::super::test_hub::run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let profile_path = directory.path().join("profile");
            let work = directory.path().join("work");
            std::fs::create_dir(&work).unwrap();
            let profile = crate::LocalProfile::init(&profile_path).await.unwrap();
            let socket = profile_path.join(octoii_protocol::rpc::SOCKET_NAME);
            let runtime = ProcManager::open(&profile, socket.clone(), None)
                .await
                .unwrap();
            let human = CallerPrincipal::human_root();
            let SyscallReply::Workspace(workspace) = runtime
                .call(
                    &human,
                    Syscall::WorkspaceRegister {
                        path: work,
                        id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected workspace")
            };
            let SyscallReply::Session(session) = runtime
                .call(
                    &human,
                    Syscall::SessionCreate {
                        workspace: workspace.id,
                        title: "Schedule fixture".into(),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected Session")
            };
            let session = session.id;
            let now = runtime.now();
            let mut state = LockedState::lock(&runtime.state).await;
            let spec = |title: &str, trigger, max_runs| ScheduleSpec {
                session,
                title: title.into(),
                host: None,
                trigger,
                target: ScheduleTarget::Notify {
                    title: title.into(),
                    body: "fixture notification".into(),
                },
                policy: SchedulePolicy {
                    max_runs,
                    ..Default::default()
                },
            };
            let request = ScheduleRequest::Create {
                schedule: spec("One shot", Trigger::Once { at_ms: now + 100 }, Some(1)),
            };
            let SyscallReply::Schedule(ScheduleReply::Item(once)) = state
                .schedule_command(&human, request.clone(), now)
                .await
                .unwrap()
            else {
                panic!("expected a new schedule");
            };
            assert_eq!(once.next_at_ms, Some(now + 100));
            state.poll_schedules(session, now + 99).await.unwrap();
            assert_eq!(
                state
                    .store
                    .schedule(session, once.schedule.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .view
                    .runs,
                0
            );
            state.poll_schedules(session, now + 100).await.unwrap();
            state.poll_schedules(session, now + 1_000).await.unwrap();
            let SyscallReply::Schedule(ScheduleReply::Item(once)) = state
                .schedule_command(&human, request, now + 1_000)
                .await
                .unwrap()
            else {
                panic!("expected the original schedule");
            };
            assert_eq!(once.runs, 1);
            assert!(!once.schedule.enabled);
            assert_eq!(once.recent[0].status, ScheduleRunStatus::Done);

            let issuer = SigningKey::from_bytes(&[82; 32]);
            let signer = HostId::from_verifying_key(&issuer.verifying_key());
            let SyscallReply::Schedule(ScheduleReply::Item(webhook)) = state
                .schedule_command(
                    &human,
                    ScheduleRequest::Create {
                        schedule: spec(
                            "Webhook",
                            Trigger::Event(ScheduleEvent::Webhook { signer }),
                            Some(3),
                        ),
                    },
                    now,
                )
                .await
                .unwrap()
            else {
                panic!("expected webhook schedule")
            };
            let mut envelope = Webhook {
                session,
                id: webhook.schedule.id,
                nonce: [22; 16],
                issued_ms: now,
                payload_digest: [11; 32],
                signature: [[0; 32]; 2],
            };
            let signature = issuer.sign(&envelope.digest()).to_bytes();
            envelope
                .signature
                .as_flattened_mut()
                .copy_from_slice(&signature);
            let forged = Webhook {
                payload_digest: [19; 32],
                ..envelope.clone()
            };
            assert!(matches!(
                state
                    .schedule_command(
                        &human,
                        ScheduleRequest::SubmitWebhook { webhook: forged },
                        now
                    )
                    .await,
                Err(DaemonError::Gate(GateError::Unauthorized))
            ));
            state
                .schedule_command(
                    &human,
                    ScheduleRequest::SubmitWebhook {
                        webhook: envelope.clone(),
                    },
                    now,
                )
                .await
                .unwrap();
            assert_eq!(state.kernel.processes().count(), 0);
            drop(state);
            drop(runtime);

            let runtime = ProcManager::open(&profile, socket, None).await.unwrap();
            let mut state = LockedState::lock(&runtime.state).await;
            assert!(matches!(
                state
                    .schedule_command(
                        &human,
                        ScheduleRequest::SubmitWebhook { webhook: envelope },
                        now + 100
                    )
                    .await,
                Err(DaemonError::Gate(GateError::AlreadyExists))
            ));
            let row = state
                .store
                .schedule(session, webhook.schedule.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.view.runs, 1);
            assert_eq!(row.view.recent[0].status, ScheduleRunStatus::Done);

            let checked = octoii_protocol::config::CheckedConfig {
                digest: [3; 32],
                schedules: vec![octoii_protocol::config::ScheduleRegistration {
                    id: "removable".into(),
                    spec: spec(
                        "Declared notice",
                        Trigger::Once { at_ms: now + 5_000 },
                        Some(1),
                    ),
                    source: octoii_protocol::config::SourceLocation {
                        path: "init.ts".into(),
                        line: 1,
                    },
                }],
                ..Default::default()
            };
            let plan = state.script_schedule_plan(&checked, now).await.unwrap();
            state
                .store
                .approve_config(checked.clone(), now)
                .await
                .unwrap();
            state.apply_script_schedule_plan(plan).await.unwrap();
            let declared = state
                .store
                .schedules(session)
                .await
                .unwrap()
                .into_iter()
                .find(|row| matches!(row.view.schedule.source, ScheduleSource::Script { .. }))
                .unwrap();
            let id = declared.view.schedule.id;
            state
                .schedule_command(&human, ScheduleRequest::Remove { session, id }, now)
                .await
                .unwrap();
            let plan = state.script_schedule_plan(&checked, now).await.unwrap();
            state.apply_script_schedule_plan(plan).await.unwrap();
            let hidden = state.store.schedule(session, id).await.unwrap().unwrap();
            assert!(hidden.hidden);
            assert!(!hidden.view.schedule.enabled);
        });
    }
}
