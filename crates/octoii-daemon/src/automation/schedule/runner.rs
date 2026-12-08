//! Dispatch reserved schedules through the ordinary Proc launch path.

use crate::exec::Start;
use octoii_core::{SessionRecord, SpawnRequest};

use super::*;

impl ExecContext {
    pub(super) async fn execute_scheduled_spawn(
        &mut self,
        row: &StoredSchedule,
        spec: SpawnRequest,
        now: u64,
    ) -> Result<ProcInstance> {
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
        Ok(proc.instance())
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
