use octoii_core::{CallerPrincipal, GateError, Operation};
use octoii_protocol::rpc::{SidecarOperation, SidecarPayload, SidecarTarget};

use crate::mcp::ControlEvents;

use super::{ProcManager, Result, host_error};

impl ProcManager {
    pub(crate) async fn sidecar_control(
        &self,
        caller: &CallerPrincipal,
        target: SidecarTarget,
        operation: SidecarOperation,
        params: &str,
    ) -> Result<(SidecarPayload, Option<ControlEvents>)> {
        if !caller.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let session = match target {
            SidecarTarget::Proc(instance) => {
                self.kernel
                    .authorize(caller, Operation::ReadProc(instance), self.now())?;
                let record = self.kernel.proc(instance)?;
                if record.state.is_terminal() || self.kernel.is_stopping(instance) {
                    return Err(GateError::InvalidTransition.into());
                }
                Some(record.session_id)
            }
            SidecarTarget::Operator(session) => session,
        };
        let scope = self.tool_scope(caller, session)?;
        let actions = self.active_tool_actions(&scope).await?;
        self.check_tool_scope(caller, &scope)?;
        self.mcp
            .control(caller, target, actions.digest, operation, params)
            .await
            .map_err(host_error)
    }
}
