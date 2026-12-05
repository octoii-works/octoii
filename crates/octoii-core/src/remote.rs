use super::{AccessMode, DriverKind, Gate, GateError, ProcKind, ProcRecord, ProcState, WorkMode};

impl Gate {
    /// Enforce the Proc ceiling after the daemon has authenticated the origin
    /// fence, checked the receiver's grant, and loaded the canonical Proc row.
    pub fn authorize_remote_command(
        proc: &ProcRecord,
        caller_ceiling: AccessMode,
        starting: bool,
    ) -> Result<(), GateError> {
        if proc.kind != ProcKind::Command
            || proc.driver != DriverKind::RemoteCommand
            || proc.work_mode != WorkMode::Execute
        {
            return Err(GateError::Unauthorized);
        }
        // This managed pipe driver currently runs with host-native privileges.
        if proc.access_mode != AccessMode::Full || proc.access_mode > caller_ceiling {
            return Err(GateError::AccessEscalation);
        }
        if starting && !matches!(proc.state, ProcState::Starting | ProcState::Running) {
            return Err(GateError::InvalidTransition);
        }
        Ok(())
    }
}
