use octoii_exec_proto::frame::{ManagedState, RemoteRequest, RemoteResponse};
use {
    octoii_core::{CallerPrincipal, Cascade, GateError, Operation, ProcInstance, ProcState},
    octoii_protocol::syscall::SyscallReply,
};

use crate::exec::{ExecContext, ProcManager, Result, host_error};

use super::remote_origin::exchange_reply;

impl ProcManager {
    pub(crate) async fn stop_proc(
        &self,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        cascade: Cascade,
    ) -> Result<SyscallReply> {
        let mut state = ExecContext::clone(&self.state);
        let now_ms = self.now();
        state
            .kernel
            .authorize(principal, Operation::KillProc(instance), now_ms)?;
        let executor = state.kernel.proc(instance)?.host;
        if executor == state.kernel.host() {
            drop(state);
            let state = self.state.clone();
            let principal = principal.clone();
            return tokio::task::spawn_local(async move {
                let mut state = ExecContext::clone(&state);
                let now = state.clock.now_ms();
                state.stop_exact(&principal, instance, cascade, now).await
            })
            .await
            .map_err(host_error)?;
        }
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        if state.kernel.proc(instance)?.state.is_terminal() {
            return Ok(SyscallReply::Stopped(Vec::new()));
        }
        let endpoint = self
            .exec_endpoint()
            .ok_or_else(|| GateError::Unsupported("remote exec endpoint is unavailable".into()))?;
        state.ensure_session_writer(state.kernel.proc(instance)?.session_id)?;
        let (_, delta) = state.kernel.stage(|tx| {
            let accepted = tx.begin_stop(principal, instance, cascade, now_ms)?;
            if accepted != [instance] {
                return Err(GateError::Unsupported(
                    "remote stop requires a standalone command".into(),
                ));
            }
            Ok(accepted)
        })?;
        state.publish(delta).await?;
        drop(state);

        let mut connection = endpoint.dial(executor).await.map_err(host_error)?;
        let (fence, request) = {
            let mut state = ExecContext::clone(&self.state);
            let record = state.kernel.proc(instance)?;
            if matches!(record.state, ProcState::Exited { .. }) {
                return Ok(SyscallReply::Stopped(vec![instance]));
            }
            if !state.kernel.is_stopping(instance) || record.state.is_terminal() {
                return Err(GateError::InvalidTransition.into());
            }
            let fence = state.remote_fence(instance, self.now()).await?;
            let (epoch, action_digest) = state.store.reserved_remote_launch(fence).await?;
            let request = RemoteRequest::Stop {
                key: fence.target.effect_key(epoch),
                action_digest,
            };
            (fence, request)
        };
        let reply = exchange_reply(endpoint, &mut connection, fence, 1, request).await;
        let mut state = ExecContext::clone(&self.state);
        if matches!(state.kernel.proc(instance)?.state, ProcState::Exited { .. }) {
            return Ok(SyscallReply::Stopped(vec![instance]));
        }
        let RemoteResponse::Managed(status) = reply? else {
            return Err(host_error("invalid remote stop response"));
        };
        let ManagedState::Exited { exit, .. } = status.state else {
            return Err(host_error("remote stop did not verify a process exit"));
        };
        state
            .publish_remote_state(
                fence.target,
                ProcState::Exited { code: exit.code },
                self.now(),
            )
            .await?;
        Ok(SyscallReply::Stopped(vec![instance]))
    }
}
