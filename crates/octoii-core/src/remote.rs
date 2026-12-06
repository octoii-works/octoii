use super::{AccessMode, Gate, GateError, ProcKind, ProcRecord, ProcState, WorkMode};

impl Gate {
    /// Enforce the Proc ceiling after the daemon has authenticated the origin
    /// fence, checked the receiver's grant, and loaded the canonical Proc row.
    pub fn authorize_remote_command(
        proc: &ProcRecord,
        caller_ceiling: AccessMode,
        starting: bool,
    ) -> Result<(), GateError> {
        if proc.kind != ProcKind::Command
            || !proc.driver.is_remote()
            || proc.work_mode != WorkMode::Execute
        {
            return Err(GateError::Unauthorized);
        }
        // Full authorizes a native command within the executor's workspace policy.
        if proc.access_mode != AccessMode::Full || proc.access_mode > caller_ceiling {
            return Err(GateError::AccessEscalation);
        }
        if starting && !matches!(proc.state, ProcState::Starting | ProcState::Running) {
            return Err(GateError::InvalidTransition);
        }
        Ok(())
    }
}
