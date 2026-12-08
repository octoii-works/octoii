//! Dispatch reserved schedule actions to the execution and QuickJS workers.

use crate::{automation::worker_pool::ScriptSettlement, exec::Start};
use octoii_core::{SessionRecord, SpawnRequest};

use super::effects::start_schedule_vm;

use super::*;

impl ExecContext {
    pub(super) async fn execute_scheduled_spawn(
        &mut self,
        row: &StoredSchedule,
        spec: SpawnRequest,
        now: u64,
    ) -> Result<Option<ProcInstance>> {
        let active = row.active.ok_or(GateError::InvalidTransition)?;
        if !self.can_dispatch_schedule(row, active, now).await? {
            return Err(GateError::Expired.into());
        }
        let session = self.schedule_spawn_session(row, now).await?;
        if !self.can_dispatch_schedule(row, active, now).await? {
            return Err(GateError::Expired.into());
        }
        let now = now.max(self.clock.now_ms());
        let principal = if row.owner.is_none() {
            CallerPrincipal::host_schedule()
        } else {
            self.schedule_principal(row, now)?
        };
        let socket = self.tool_socket.clone();
        let entry = if let Some(declaration) = &row.declaration {
            Start::DeclaredSchedule {
                session,
                binding: declaration.clone(),
                proc_id: active.proc.ok_or(GateError::InvalidTransition)?.proc_id,
            }
        } else {
            Start::Existing(ExecutorEntrance::IndependentSchedule(session))
        };
        let response = Box::pin(self.spawn(&principal, entry, spec, &socket, now)).await?;
        let SyscallReply::Spawned(proc) = response else {
            return Err(host_error("scheduled spawn did not return a Proc"));
        };
        Ok(Some(proc.instance()))
    }
}

impl ExecContext {
    async fn schedule_spawn_session(
        &mut self,
        row: &StoredSchedule,
        now: u64,
    ) -> Result<SessionId> {
        let schedule = &row.view.schedule;
        // Managed spawns are bound to the caller's Session by the executor Gate.
        if row.declaration.is_some()
            || row.owner.is_some()
            || matches!(schedule.trigger, Trigger::Once { .. })
        {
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

impl ExecContext {
    pub(super) async fn execute_schedule_script(
        &mut self,
        row: &StoredSchedule,
        source: &str,
        now: u64,
    ) -> Result<Option<ProcInstance>> {
        use octoii_script::Progress;

        let pool = self.automation.workers.clone();
        #[cfg(test)]
        let delay = self.automation.schedule_vm_delay.take();
        let time_ms = i64::try_from(now).unwrap_or(i64::MAX);
        let (mut script, mut update) = start_schedule_vm(
            &pool,
            source.to_owned(),
            time_ms,
            #[cfg(test)]
            delay,
        )
        .await
        .map_err(host_error)?;
        let mut proc = None;
        let mut remaining_calls = 16;
        loop {
            match update.progress {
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
                            proc = self.execute_scheduled_spawn(row, spec, now).await?;
                            serde_json::to_string(&proc).map_err(host_error)?
                        }
                        _ => return Err(GateError::Unauthorized.into()),
                    };
                    let outcomes = vec![ScriptSettlement {
                        id: call.id,
                        result: Ok(value),
                    }];
                    match script.settle(outcomes, time_ms).await {
                        Ok(next) => (script, update) = next,
                        Err(error) => {
                            return proc
                                .map_or_else(|| Err(host_error(error)), |proc| Ok(Some(proc)));
                        }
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
}
