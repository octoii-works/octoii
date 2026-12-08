use octoii_core::{
    DriverKind, DriverRequirements, ProcId, SpawnRequest, WorkspaceRegistration,
    schedule::SchedulePolicy,
};
use octoii_protocol::config::{PolicyRules, TriggerProc, TriggerSource, TriggerSpec};
use octoii_storage::{
    Alarm, HlcTimestamp, OutboxMessage, StoreError,
    codec::{encode_record, families},
};

use crate::{
    config::ActionOrigin,
    kernel_auth::{config_policy::ConfigPolicy, health::SessionHealth},
    store::{DeclaredSchedule, ScopedEventCursor},
};

use super::*;

impl ExecContext {
    pub(super) async fn reconcile_declarations(
        &mut self,
        session: SessionId,
        now: u64,
        rows: &mut Vec<StoredSchedule>,
    ) -> Result<()> {
        let workspace = self.policy_workspace(session)?;
        let actions = self
            .config
            .active_actions(&self.kernel, &self.store, Some(&workspace))
            .await?;

        for action in actions.triggers {
            let spec = action.declaration;
            if self.trigger_session(&workspace, action.origin, &spec) != Some(session) {
                continue;
            }
            let id = declared_id(self.kernel.host(), workspace.id, session, &spec.id)?;
            let declaration = DeclaredSchedule {
                workspace: workspace.id,
                origin: action.origin,
                name: spec.id.clone(),
                digest: actions.digest,
            };
            let existing = rows.iter().position(|row| row.view.schedule.id == id);
            let previous = existing.map(|index| &rows[index]);
            if let Some(previous) = previous {
                if previous.declaration.is_none() {
                    return Err(GateError::AlreadyExists.into());
                }
                if previous.declaration.as_ref() == Some(&declaration) {
                    continue;
                }
                if previous
                    .active
                    .is_some_and(|active| active.run.status == ScheduleRunStatus::Running)
                {
                    continue;
                }
            }
            let mut row = self.new_schedule(
                &CallerPrincipal::human_root(),
                schedule_spec(session, spec),
                now,
            )?;
            row.view.schedule.id = id;
            row.declaration = Some(declaration);

            let mut writes = Vec::new();
            if let Some(previous) = previous {
                // Leave consumed occurrences and webhook nonces durable when
                // replaying the same timing rule under newly checked bytes.
                if row.view.schedule.trigger == previous.view.schedule.trigger {
                    row.view.next_at_ms = previous.view.next_at_ms;
                    row.event_watermark = previous.event_watermark;
                    row.scoped_event.clone_from(&previous.scoped_event);
                }
                row.view.runs = previous.view.runs;
                row.view.recent.clone_from(&previous.view.recent);
                row.webhook_nonces.clone_from(&previous.webhook_nonces);
                row.active = previous.active;
                row.last_spawned = previous.last_spawned;
                writes = cancel_queued(&mut row);
            }
            self.commit_schedule(previous, Some(&row), writes, None)
                .await?;
            if let Some(index) = existing {
                rows[index] = row;
            } else {
                rows.push(row);
            }
        }
        Ok(())
    }

    fn trigger_session(
        &self,
        workspace: &WorkspaceRegistration,
        origin: ActionOrigin,
        spec: &TriggerSpec,
    ) -> Option<SessionId> {
        let eligible = |session| {
            !matches!(
                self.session_health.observed(session),
                Some(SessionHealth::FenceLost { .. })
            )
        };
        let exact = if let Some(target) = spec.target {
            let proc = self.kernel.proc(target).ok()?;
            if proc.host != self.kernel.host()
                || spec.session.is_some_and(|id| id != proc.session_id)
            {
                return None;
            }
            Some(proc.session_id)
        } else {
            spec.session
        };
        let session = if let Some(exact) = exact {
            exact
        } else {
            if origin == ActionOrigin::Profile && self.kernel.workspaces().count() != 1 {
                return None;
            }
            let mut sessions = self
                .kernel
                .sessions()
                .filter(|row| row.workspace == workspace.id && eligible(row.id));
            let sole = sessions.next()?.id;
            if sessions.next().is_some() {
                return None;
            }
            sole
        };
        (self.kernel.session(session)?.workspace == workspace.id && eligible(session))
            .then_some(session)
    }

    pub(super) async fn check_declaration(&self, row: &StoredSchedule) -> Result<()> {
        if let Some(declaration) = &row.declaration {
            self.declared_policy(row.view.schedule.session, declaration)
                .await?;
            self.ensure_session_writer(row.view.schedule.session)?;
        }
        Ok(())
    }

    pub(crate) async fn declared_policy(
        &self,
        session: SessionId,
        declaration: &DeclaredSchedule,
    ) -> Result<PolicyRules> {
        let workspace = self.policy_workspace(session)?;
        if workspace.id != declaration.workspace {
            return Err(GateError::StaleWorkspace.into());
        }
        let actions = self
            .config
            .active_actions(&self.kernel, &self.store, Some(&workspace))
            .await?;
        if actions.digest != declaration.digest
            || !actions.triggers.iter().any(|action| {
                action.origin == declaration.origin
                    && action.declaration.id == declaration.name
                    && self.trigger_session(&workspace, action.origin, &action.declaration)
                        == Some(session)
            })
        {
            return Err(GateError::Unauthorized.into());
        }
        let policy = ConfigPolicy::new(actions.policy.clone(), None);
        policy.check_tool("schedule.request", &[])?;
        Ok(actions.policy)
    }

    // The dispatch reservation already holds the Session publication permit.
    // Recheck the exact declaration without trying to acquire it again.
    pub(crate) async fn recheck_declared_prompt(
        &self,
        session: SessionId,
        proc: ProcInstance,
        dispatch: DispatchId,
    ) -> Result<()> {
        let Some(ScheduledInput::TriggerPrompt { id, digest }) =
            self.store.schedule_delivery(session, dispatch).await?
        else {
            return Err(GateError::Unauthorized.into());
        };
        let row = self
            .read_schedule(session, id)
            .await?
            .ok_or(GateError::Unauthorized)?;
        let declaration = row
            .declaration
            .filter(|binding| binding.digest == digest)
            .ok_or(GateError::Unauthorized)?;
        if !row.active.is_some_and(|run| {
            run.proc == Some(proc) && run.run.id == dispatch && run.prompt_queued
        }) {
            return Err(GateError::Unauthorized.into());
        }
        let rules = self.declared_policy(session, &declaration).await?;
        ConfigPolicy::new(rules, None).check_tool("proc.send", &[])
    }

    pub(super) async fn queue_declared_spawn(
        &mut self,
        previous: StoredSchedule,
        mut row: StoredSchedule,
        mut run: ScheduleRun,
        now: u64,
    ) -> Result<StoredSchedule> {
        let schedule = &row.view.schedule;
        let payload = ScheduledInput::Spawn {
            id: schedule.id,
            digest: row.declaration.as_ref().expect("declared spawn").digest,
        };
        let alarm = Alarm {
            due: HlcTimestamp {
                physical_ms: now,
                logical: 0,
                node_id: 0,
            },
            message: OutboxMessage {
                dispatch_id: run.id.0,
                source: schedule.session.0,
                target: schedule.session.0,
                recipient: schedule.id.0,
                payload: encode_record(&payload)?.into(),
            },
        };
        let key = StoreKey::Alarm(run.id.0).encode();
        run.status = ScheduleRunStatus::Queued;
        row.active = Some(ActiveScheduleRun {
            run,
            proc: None,
            manual: false,
            prompt_queued: false,
        });
        remember(&mut row, run);
        self.commit_schedule(
            Some(&previous),
            Some(&row),
            vec![
                WriteOp::ExpectAbsent { key: key.clone() },
                WriteOp::Put {
                    key,
                    value: encode_record(&alarm)?.into(),
                    blobs: Vec::new(),
                },
            ],
            Some(notice(&row, Some(run))),
        )
        .await?;
        Ok(row)
    }

    // Route on the validated record tag. Only the exact queued-input tag is
    // handled by the ordinary Proc input delivery path.
    pub(crate) async fn dispatch_declared_delivery(
        &mut self,
        session: SessionId,
        coordinate: [u8; 16],
        message: &OutboxMessage,
        value: &[u8],
        now: u64,
    ) -> Result<bool> {
        let delivery =
            match octoii_storage::codec::decode_record::<ScheduledInput>(&message.payload) {
                Ok(delivery) => delivery,
                Err(StoreError::SchemaMismatch { found, .. })
                    if found == families::QUEUED_INPUT.tag() =>
                {
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
            };
        let ScheduledInput::Spawn { id, digest } = delivery else {
            return Err(GateError::InvalidTransition.into());
        };
        if message.source != session.0
            || message.target != session.0
            || message.dispatch_id != coordinate
            || message.recipient != id.0
        {
            return Err(GateError::Unauthorized.into());
        }
        let _reservation =
            ScheduleReservation::acquire(&self.automation.active_schedules, (session, id))?;
        let Some(previous) = self.read_schedule(session, id).await? else {
            return Ok(true);
        };
        let Some(active) = previous.active.filter(|active| {
            active.run.id.0 == coordinate
                && active.run.status == ScheduleRunStatus::Queued
                && active.proc.is_none()
                && !active.manual
        }) else {
            return Ok(true);
        };
        let ScheduleTarget::Spawn { spec } = previous.view.schedule.target.clone() else {
            return Err(GateError::InvalidTransition.into());
        };
        let mut row = previous.clone();
        let mut run = active.run;
        let key = StoreKey::ReadyDelivery(coordinate).encode();
        let writes = vec![
            WriteOp::ExpectHash {
                key: key.clone(),
                blake3: *blake3::hash(value).as_bytes(),
            },
            WriteOp::Delete { key },
        ];
        let allowed = previous
            .declaration
            .as_ref()
            .is_some_and(|binding| binding.digest == digest)
            && self.can_dispatch_schedule(&previous, active, now).await?;
        run.observed_ms = self.clock.now_ms().max(now);
        run.status = if allowed {
            ScheduleRunStatus::Running
        } else {
            ScheduleRunStatus::Blocked
        };
        row.active = allowed.then(|| {
            let digest = blake3::derive_key("octoii/v1/declared-schedule-occurrence", &coordinate);
            let proc = ProcInstance {
                proc_id: ProcId(*digest.first_chunk().expect("Proc ID digest prefix")),
                instance_gen: 1,
            };
            row.last_spawned = Some(proc);
            ActiveScheduleRun {
                run,
                proc: Some(proc),
                ..active
            }
        });
        remember(&mut row, run);
        self.commit_schedule(
            Some(&previous),
            Some(&row),
            writes,
            Some(notice(&row, Some(run))),
        )
        .await?;
        if allowed {
            // The Ready record and the exact Queued occurrence were consumed
            // together. Recovery can report Unknown but cannot launch it twice.
            let outcome = self.execute_scheduled_spawn(&row, *spec, now).await;
            self.record_schedule_action(row, outcome, now).await?;
        }
        Ok(true)
    }
}

impl ExecContext {
    pub(super) async fn reconcile_declared_run(
        &mut self,
        row: &StoredSchedule,
        mut active: ActiveScheduleRun,
        spec: &SpawnRequest,
    ) -> Result<Option<(ScheduleRunStatus, Vec<WriteOp>)>> {
        let schedule = &row.view.schedule;
        let proc = active
            .proc
            .and_then(|instance| self.kernel.proc(instance).ok());
        if let Some(target) = active.proc
            && let Some(prompt) = &spec.initial_input
            && (active.prompt_queued
                || proc.as_ref().is_some_and(|proc| {
                    proc.session_id == schedule.session
                        && proc.host == schedule.host
                        && proc.kind == ProcKind::Agent
                        && proc.driver.has_entries()
                        && proc.state == ProcState::Idle
                }))
        {
            let binding = row.declaration.as_ref().expect("declared Agent schedule");
            let ready = StoreKey::ReadyDelivery(active.run.id.0).encode();
            let reference = StoreKey::ScheduleDelivery(active.run.id.0).encode();
            if active.prompt_queued
                && let Some(status) = self
                    .dispatch_status(schedule.session, active.run.id, Some(target))
                    .await?
            {
                let writes = if status == ScheduleRunStatus::Running {
                    Vec::new()
                } else {
                    vec![WriteOp::Delete { key: reference }]
                };
                return Ok(Some((status, writes)));
            }

            let message = OutboxMessage {
                dispatch_id: active.run.id.0,
                source: schedule.session.0,
                target: schedule.session.0,
                recipient: target.proc_id.0,
                payload: encode_record(&QueuedInput {
                    target,
                    text: Some(prompt.clone()),
                })?
                .into(),
            };
            let value = encode_record(&message)?;
            let allowed = match self.declared_policy(schedule.session, binding).await {
                Ok(rules) => ConfigPolicy::new(rules, None)
                    .check_tool("proc.send", &[])
                    .is_ok(),
                Err(DaemonError::Gate(_)) => false,
                Err(error) => return Err(error),
            };
            if !allowed
                || proc
                    .as_ref()
                    .is_none_or(|proc| proc.state.is_terminal() || proc.state == ProcState::Unknown)
            {
                let writes = if active.prompt_queued {
                    vec![
                        WriteOp::ExpectHash {
                            key: ready.clone(),
                            blake3: *blake3::hash(&value).as_bytes(),
                        },
                        WriteOp::Delete { key: ready },
                        WriteOp::Delete { key: reference },
                    ]
                } else {
                    Vec::new()
                };
                return Ok(Some((ScheduleRunStatus::Blocked, writes)));
            }
            if !active.prompt_queued {
                let mut next = row.clone();
                active.prompt_queued = true;
                next.active = Some(active);
                self.commit_schedule(
                    Some(row),
                    Some(&next),
                    vec![
                        WriteOp::ExpectAbsent { key: ready.clone() },
                        WriteOp::ExpectAbsent {
                            key: reference.clone(),
                        },
                        WriteOp::Put {
                            key: ready,
                            value: value.into(),
                            blobs: Vec::new(),
                        },
                        WriteOp::Put {
                            key: reference,
                            value: encode_record(&ScheduledInput::TriggerPrompt {
                                id: schedule.id,
                                digest: binding.digest,
                            })?
                            .into(),
                            blobs: Vec::new(),
                        },
                    ],
                    None,
                )
                .await?;
                return Ok(None);
            }
        }
        let status = match proc.map(|proc| proc.state) {
            Some(ProcState::Exited { code: Some(0) }) => ScheduleRunStatus::Done,
            Some(ProcState::Exited { .. } | ProcState::Failed { .. }) => ScheduleRunStatus::Failed,
            Some(ProcState::Unknown | ProcState::Lost) | None => ScheduleRunStatus::Unknown,
            _ => ScheduleRunStatus::Running,
        };
        Ok(Some((status, Vec::new())))
    }

    pub(super) fn observe_scoped_event(
        &self,
        row: &StoredSchedule,
        now: u64,
    ) -> Result<Option<(ScopedEventCursor, Option<u64>)>> {
        if row.declaration.is_none() {
            return Ok(None);
        }
        let excluded = row.last_spawned;
        let procs = || {
            self.kernel.processes().filter(|proc| {
                proc.session_id == row.view.schedule.session && proc.host == row.view.schedule.host
            })
        };
        let observed = match row.view.schedule.trigger {
            Trigger::Event(ScheduleEvent::SessionIdle) => {
                let running = row.active.and_then(|active| active.proc);
                let idle = procs().all(|proc| {
                    running == Some(proc.instance())
                        || proc.state == ProcState::Idle
                        || proc.state.is_terminal()
                });
                let became_idle = idle && row.scoped_event != Some(ScopedEventCursor::Idle(true));
                (ScopedEventCursor::Idle(idle), became_idle.then_some(now))
            }
            Trigger::Event(ScheduleEvent::AnyProcDone) => {
                let prior = match row.scoped_event {
                    Some(ScopedEventCursor::Done(cursor)) => cursor,
                    _ => None,
                };
                let mut cursor = prior;
                let mut at = None::<u64>;
                for proc in procs() {
                    if !matches!(
                        proc.state,
                        ProcState::Exited { .. } | ProcState::Failed { .. }
                    ) {
                        continue;
                    }
                    let coordinate = (proc.exited_ms.unwrap_or(proc.created_ms), proc.instance());
                    cursor = cursor.max(Some(coordinate));
                    if prior < Some(coordinate) && excluded != Some(proc.instance()) {
                        at = Some(at.unwrap_or_default().max(coordinate.0));
                    }
                }
                (ScopedEventCursor::Done(cursor), at)
            }
            Trigger::Event(ScheduleEvent::AnyProcBlocked) => {
                const MAX_BLOCKED_PROCS: usize = 256;
                let prior = match &row.scoped_event {
                    Some(ScopedEventCursor::Blocked(witnesses)) => witnesses.as_slice(),
                    _ => &[],
                };
                let mut current = Vec::new();
                let mut newly_blocked = false;
                for proc in procs() {
                    if !matches!(proc.state, ProcState::Blocked { .. }) {
                        continue;
                    }
                    if current.len() == MAX_BLOCKED_PROCS {
                        return Err(GateError::InvalidRequest(
                            "too many blocked Procs to observe the trigger".into(),
                        )
                        .into());
                    }
                    let wire =
                        postcard::to_stdvec(&(proc.instance(), &proc.state)).map_err(host_error)?;
                    let witness = *blake3::hash(&wire).as_bytes();
                    newly_blocked |=
                        excluded != Some(proc.instance()) && prior.binary_search(&witness).is_err();
                    current.push(witness);
                }
                current.sort_unstable();
                (
                    ScopedEventCursor::Blocked(current),
                    newly_blocked.then_some(now),
                )
            }
            _ => return Ok(None),
        };
        Ok(Some(observed))
    }
}

fn schedule_spec(session: SessionId, spec: TriggerSpec) -> ScheduleSpec {
    let trigger = spec.core_trigger().unwrap_or_else(|| {
        Trigger::Event(match spec.on {
            TriggerSource::ProcDone => ScheduleEvent::AnyProcDone,
            TriggerSource::ProcBlocked => ScheduleEvent::AnyProcBlocked,
            TriggerSource::SessionIdle => ScheduleEvent::SessionIdle,
            _ => unreachable!("checked trigger source"),
        })
    });
    let request = match spec.proc {
        TriggerProc::Command { program, args } => SpawnRequest {
            program,
            args,
            requirements: DriverRequirements {
                filesystem_isolation: true,
                network_isolation: true,
                ..Default::default()
            },
            ..Default::default()
        },
        TriggerProc::Agent { profile, prompt } => SpawnRequest {
            kind: ProcKind::Agent,
            driver: DriverKind::Builtin,
            profile: Some(profile),
            initial_input: Some(prompt),
            ..Default::default()
        },
    };
    ScheduleSpec {
        session,
        title: spec.id,
        host: None,
        trigger,
        target: ScheduleTarget::Spawn {
            spec: Box::new(request),
        },
        policy: SchedulePolicy {
            misfire: spec.misfire,
            overlap: OverlapPolicy::SkipIfRunning,
            ..Default::default()
        },
    }
}

fn declared_id(
    host: octoii_core::HostId,
    workspace: octoii_core::WorkspaceId,
    session: SessionId,
    name: &str,
) -> Result<ScheduleId> {
    let coordinate = postcard::to_stdvec(&(host, workspace, session, name)).map_err(host_error)?;
    let digest = blake3::derive_key("octoii/v1/declared-schedule", &coordinate);
    Ok(ScheduleId(
        *digest.first_chunk().expect("schedule digest prefix"),
    ))
}

#[cfg(test)]
mod tests;
