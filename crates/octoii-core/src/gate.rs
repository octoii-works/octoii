use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::secrets::Redacted;

use super::{
    AccessMode, Kernel, ProcInstance, ProcKind, ProcRecord, ProcRef, SessionId, WorkMode,
    WorkspaceId,
};

#[derive(Clone, Debug, Eq, PartialEq, Zeroize)]
pub struct ProcToken(Redacted<[u8; 32]>);

impl ZeroizeOnDrop for ProcToken {}

impl ProcToken {
    /// The trusted host supplies cryptographically random bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Redacted::new(bytes))
    }

    pub fn with_secret<T>(&self, destination: impl FnOnce(&[u8; 32]) -> T) -> T {
        self.0.with(destination)
    }

    /// Encoding for the authorized child environment or the local credential frame.
    pub fn encode_env(&self) -> Redacted<String> {
        self.with_secret(|bytes| Redacted::new(hex::encode(bytes)))
    }

    pub fn parse_env(value: &str) -> Result<Self, GateError> {
        let mut bytes = Zeroizing::new([0; 32]);
        hex::decode_to_slice(value, bytes.as_mut()).map_err(|_| GateError::Unauthorized)?;
        Ok(Self::from_bytes(*bytes))
    }
}

// Durable Proc policy and bearer records assign each grant a stable byte.
// Removing a grant must never reinterpret it as a different authority.
macro_rules! capabilities {
    ($($variant:ident = $tag:literal => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
        #[repr(u8)]
        pub enum Capability {
            $($variant = $tag),+
        }

        impl Serialize for Capability {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if serializer.is_human_readable() {
                    serializer.serialize_str(match self {
                        $(Self::$variant => $name),+
                    })
                } else {
                    serializer.serialize_u8(*self as u8)
                }
            }
        }

        impl<'de> Deserialize<'de> for Capability {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                if deserializer.is_human_readable() {
                    let name = String::deserialize(deserializer)?;
                    match name.as_str() {
                        $($name => Ok(Self::$variant),)+
                        _ => Err(serde::de::Error::custom("unknown capability name")),
                    }
                } else {
                    match u8::deserialize(deserializer)? {
                        $($tag => Ok(Self::$variant),)+
                        _ => Err(serde::de::Error::custom("unknown capability tag")),
                    }
                }
            }
        }
    };
}

capabilities! {
    ReadProcess = 0 => "read_process",
    ReadSession = 1 => "read_session",
    ReadArtifact = 2 => "read_artifact",
    WriteArtifact = 3 => "write_artifact",
    Spawn = 4 => "spawn",
    SendInput = 5 => "send_input",
    ControlTerminal = 6 => "control_terminal",
    KillProcess = 7 => "kill_process",
    Configure = 8 => "configure",
    Schedule = 9 => "schedule",
    ReadProfiles = 10 => "read_profiles",
    CaptureTerminal = 11 => "capture_terminal",
    RequestPeerChange = 12 => "request_peer_change",
    InvokeMcp = 13 => "invoke_mcp",
}

#[cfg(test)]
mod capability_encoding {
    use super::Capability;

    #[test]
    fn initial_grant_tags_are_stable_and_unknown_tags_are_rejected() {
        assert_eq!(
            postcard::from_bytes::<Capability>(&[0]).unwrap(),
            Capability::ReadProcess
        );
        assert_eq!(
            postcard::from_bytes::<Capability>(&[12]).unwrap(),
            Capability::RequestPeerChange
        );
        assert_eq!(
            postcard::to_stdvec(&Capability::RequestPeerChange).unwrap(),
            [12]
        );
        assert_eq!(
            postcard::from_bytes::<Capability>(&[13]).unwrap(),
            Capability::InvokeMcp
        );
        assert!(postcard::from_bytes::<Capability>(&[14]).is_err());
        assert_eq!(
            serde_json::to_string(&Capability::RequestPeerChange).unwrap(),
            r#""request_peer_change""#,
        );
    }
}

impl Capability {
    pub(crate) fn is_mutating(self) -> bool {
        matches!(
            self,
            Self::WriteArtifact
                | Self::Spawn
                | Self::SendInput
                | Self::ControlTerminal
                | Self::KillProcess
                | Self::Configure
                | Self::Schedule
                | Self::RequestPeerChange
                | Self::InvokeMcp
        )
    }
}

/// Metadata stored privately by the host alongside the bearer verifier.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcClaims {
    pub instance: ProcInstance,
    pub session: SessionId,
    pub capabilities: BTreeSet<Capability>,
    pub expires_ms: u64,
}

impl ProcClaims {
    pub fn pty(instance: ProcInstance, session: SessionId, expires_ms: u64) -> Self {
        Self {
            instance,
            session,
            capabilities: BTreeSet::from([
                Capability::ReadProcess,
                Capability::ReadSession,
                Capability::ReadArtifact,
            ]),
            expires_ms,
        }
    }

    pub fn attenuate(
        &mut self,
        record: &ProcRecord,
        additions: impl IntoIterator<Item = Capability>,
    ) {
        self.capabilities.extend(additions);
        self.capabilities.retain(|cap| {
            (record.kind == ProcKind::Agent)
                && (record.budget.max_depth > 0 || *cap != Capability::Spawn)
                && ((record.access_mode != AccessMode::ReadOnly
                    && record.work_mode != WorkMode::Plan)
                    || !cap.is_mutating())
        });
    }
}

/// Constructed after host authentication. It is never accepted as a wire identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallerPrincipal(Principal);

#[derive(Clone, Debug, Eq, PartialEq)]
enum Principal {
    Human,
    HostSchedule,
    Proc(ProcClaims),
}

impl CallerPrincipal {
    pub fn human_root() -> Self {
        Self(Principal::Human)
    }

    pub fn host_schedule() -> Self {
        Self(Principal::HostSchedule)
    }

    pub fn from_proc_claims(claims: ProcClaims) -> Self {
        Self(Principal::Proc(claims))
    }

    pub fn is_human(&self) -> bool {
        self.0 == Principal::Human
    }

    pub fn proc_claims(&self) -> Option<&ProcClaims> {
        match &self.0 {
            Principal::Proc(claims) => Some(claims),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutorEntrance {
    Spawn(SessionId),
    CreateSession(WorkspaceId),
    Fork(SessionId),
    Handoff(ProcInstance),
    IndependentSchedule(SessionId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    ReadPeers,
    RequestPeerChange,
    RegisterWorkspace,
    CreateExecutor(ExecutorEntrance),
    ListProcesses,
    ListSessions,
    ReadProfiles,
    ReadSession(SessionId),
    ReadProc(ProcInstance),
    SendProc(ProcInstance),
    ControlProc(ProcInstance),
    KillProc(ProcInstance),
    Wake(ProcInstance),
    ScheduleSession(SessionId),
    ConfigureProc(ProcInstance),
    ReadArtifact(SessionId),
    WriteArtifact(SessionId),
    CaptureTerminal(SessionId, ProcInstance),
    InvokeMcp(SessionId),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
pub enum GateError {
    #[error("process is blocked (ticket {ticket_id:?})")]
    ProcBlocked { ticket_id: Option<String> },
    #[error("the wait deadline elapsed")]
    WaitTimedOut,
    #[error("the local caller is not authorized for this operation")]
    Unauthorized,
    #[error("this process credential has expired")]
    Expired,
    #[error("the process has no remaining delegation depth")]
    DelegationDepth,
    #[error("the process child quota is exhausted ({active}/{limit})")]
    ChildQuotaExceeded {
        active: u32,
        limit: u32,
        reusable_idle: Vec<ProcRef>,
    },
    #[error("the requested access exceeds the caller's authority")]
    AccessEscalation,
    #[error("the caller's process is being stopped")]
    Stopping,
    #[error("the process reference is invalid")]
    InvalidProcRef,
    #[error("the process reference names an unknown host")]
    UnknownHost,
    #[error("the process was not found")]
    UnknownProc,
    #[error("the process name matches more than one session")]
    AmbiguousProc,
    #[error("the process instance no longer matches")]
    StaleInstance,
    #[error("the process does not accept this transition")]
    InvalidTransition,
    #[error("the session was not found")]
    UnknownSession,
    #[error("the workspace is not registered")]
    UnknownWorkspace,
    #[error("the workspace registration is no longer current")]
    StaleWorkspace,
    #[error("an identity or name is already registered")]
    AlreadyExists,
    #[error("the driver has not verified a native subagent block")]
    NativeSubagentsUnverified,
    #[error("the required process isolation is unavailable")]
    IsolationUnavailable,
    #[error("the requested account has not been authorized")]
    AccountUnauthorized,
    #[error("the process request is invalid: {0}")]
    InvalidRequest(String),
    #[error("the operation is unsupported: {0}")]
    Unsupported(String),
    #[error("the driver operation failed: {0}")]
    Driver(String),
    #[error("the local state could not be persisted: {0}")]
    Persistence(String),
    #[error("the process table failed state verification: {0}")]
    InvalidSnapshot(String),
    #[error("policy requires operator approval for {tool}")]
    PolicyApprovalRequired { tool: String },
    #[error("the process turn budget is exhausted ({used}/{limit})")]
    TurnBudgetExceeded { used: u32, limit: u32 },
    #[error("the process cost budget is exhausted ({spent}/{limit} micros)")]
    CostBudgetExceeded { spent: u64, limit: u64 },
}

pub struct Gate;

impl Gate {
    /// Authorize a structured message. Legacy raw input still uses SendProc.
    pub fn assert_message_route(
        kernel: &Kernel,
        principal: &CallerPrincipal,
        target: ProcInstance,
        now_ms: u64,
    ) -> Result<(), GateError> {
        let target = kernel.proc(target)?;
        match &principal.0 {
            Principal::Human => Ok(()),
            Principal::HostSchedule => Err(GateError::Unauthorized),
            Principal::Proc(claims) => {
                let actor = Self::authenticated_proc(kernel, claims, now_ms)?;
                Self::require(actor, claims, Capability::SendInput)?;
                Self::message_route(kernel, actor, target)
            }
        }
    }

    /// Return the full authorized stop plan before a transaction writes any fence.
    pub fn assert_stoppable(
        kernel: &Kernel,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        cascade: crate::Cascade,
        now_ms: u64,
    ) -> Result<Vec<ProcInstance>, GateError> {
        Self::authorize(kernel, principal, Operation::KillProc(instance), now_ms)?;
        let target = kernel.proc(instance)?;
        let mut plan = Vec::new();
        if !target.state.is_terminal() {
            plan.push(instance);
        }
        if cascade == crate::Cascade::All {
            let mut descendants = kernel
                .descendants(target.id)
                .filter(|row| !row.state.is_terminal())
                .collect::<Vec<_>>();
            descendants.sort_unstable_by_key(|row| (row.depth(), row.id));
            for row in descendants {
                Self::authorize(
                    kernel,
                    principal,
                    Operation::KillProc(row.instance()),
                    now_ms,
                )?;
                plan.push(row.instance());
            }
        }
        Ok(plan)
    }

    pub fn authorize(
        kernel: &Kernel,
        principal: &CallerPrincipal,
        operation: Operation,
        now_ms: u64,
    ) -> Result<(), GateError> {
        if let Operation::CreateExecutor(entrance) = operation {
            return Self::executor(kernel, principal, entrance, now_ms).map(|_| ());
        }
        match &principal.0 {
            Principal::Human => Ok(()),
            Principal::HostSchedule => Err(GateError::Unauthorized),
            Principal::Proc(claims) => {
                let actor = Self::authenticated_proc(kernel, claims, now_ms)?;
                Self::proc_operation(kernel, actor, claims, operation)
            }
        }
    }

    pub(crate) fn executor<'k>(
        kernel: &'k Kernel,
        principal: &CallerPrincipal,
        entrance: ExecutorEntrance,
        now_ms: u64,
    ) -> Result<Option<&'k ProcRecord>, GateError> {
        let actor = match &principal.0 {
            Principal::Human => None,
            Principal::HostSchedule
                if matches!(entrance, ExecutorEntrance::IndependentSchedule(_)) =>
            {
                None
            }
            Principal::HostSchedule => return Err(GateError::Unauthorized),
            Principal::Proc(claims) => {
                let actor = Self::authenticated_proc(kernel, claims, now_ms)?;
                if actor.budget.max_depth == 0 {
                    return Err(GateError::DelegationDepth);
                }
                Self::require(actor, claims, Capability::Spawn)?;
                if matches!(entrance, ExecutorEntrance::IndependentSchedule(_)) {
                    Self::require(actor, claims, Capability::Schedule)?;
                }
                Some(actor)
            }
        };
        let workspace = match entrance {
            ExecutorEntrance::CreateSession(workspace) => workspace,
            ExecutorEntrance::Spawn(session)
            | ExecutorEntrance::Fork(session)
            | ExecutorEntrance::IndependentSchedule(session) => {
                Self::admit_session(kernel, actor, session)?
            }
            ExecutorEntrance::Handoff(instance) => {
                let target = kernel.proc(instance)?;
                if let Some(caller) = actor {
                    Self::target_ceiling(caller, target)?;
                }
                Self::admit_session(kernel, actor, target.session_id)?
            }
        };
        kernel
            .workspace(workspace)
            .ok_or(GateError::UnknownWorkspace)?;
        if let Some(actor) = actor
            && kernel
                .session(actor.session_id)
                .is_none_or(|home| home.workspace != workspace)
        {
            return Err(GateError::Unauthorized);
        }
        Ok(actor)
    }

    fn admit_session(
        kernel: &Kernel,
        actor: Option<&ProcRecord>,
        session: SessionId,
    ) -> Result<WorkspaceId, GateError> {
        if actor.is_some_and(|actor| actor.session_id != session) {
            return Err(GateError::Unauthorized);
        }
        kernel
            .session(session)
            .map(|s| s.workspace)
            .ok_or(GateError::UnknownSession)
    }

    fn authenticated_proc<'k>(
        kernel: &'k Kernel,
        claims: &ProcClaims,
        now_ms: u64,
    ) -> Result<&'k ProcRecord, GateError> {
        if claims.expires_ms <= now_ms {
            return Err(GateError::Expired);
        }
        let actor = kernel
            .proc(claims.instance)
            .map_err(|_| GateError::Unauthorized)?;
        if actor.kind != ProcKind::Agent
            || actor.session_id != claims.session
            || !actor.state.accepts_input()
        {
            return Err(GateError::Unauthorized);
        }
        if kernel.is_stopping(actor.instance()) {
            return Err(GateError::Stopping);
        }
        Ok(actor)
    }

    fn proc_operation(
        kernel: &Kernel,
        actor: &ProcRecord,
        claims: &ProcClaims,
        operation: Operation,
    ) -> Result<(), GateError> {
        let (capability, target, session) = match operation {
            Operation::ReadPeers => (Capability::ReadSession, None, None),
            Operation::RequestPeerChange => (Capability::RequestPeerChange, None, None),
            Operation::ListProcesses => (Capability::ReadProcess, None, None),
            Operation::ListSessions => (Capability::ReadSession, None, None),
            Operation::ReadProfiles => (Capability::ReadProfiles, None, None),
            Operation::ReadSession(session) => (Capability::ReadSession, None, Some(session)),
            Operation::ReadProc(target) => (Capability::ReadProcess, Some(target), None),
            Operation::SendProc(target) => (Capability::SendInput, Some(target), None),
            Operation::ControlProc(target) => (Capability::ControlTerminal, Some(target), None),
            Operation::KillProc(target) => (Capability::KillProcess, Some(target), None),
            Operation::Wake(target) => (Capability::Schedule, Some(target), None),
            Operation::ScheduleSession(session) => (Capability::Schedule, None, Some(session)),
            Operation::ConfigureProc(target) => (Capability::Configure, Some(target), None),
            Operation::ReadArtifact(session) => (Capability::ReadArtifact, None, Some(session)),
            Operation::WriteArtifact(session) => (Capability::WriteArtifact, None, Some(session)),
            Operation::InvokeMcp(session) => (Capability::InvokeMcp, None, Some(session)),
            Operation::CaptureTerminal(session, target) => {
                (Capability::CaptureTerminal, Some(target), Some(session))
            }
            Operation::RegisterWorkspace | Operation::CreateExecutor(_) => {
                return Err(GateError::Unauthorized);
            }
        };
        Self::require(actor, claims, capability)?;
        if session.is_some_and(|session| session != actor.session_id) {
            return Err(GateError::Unauthorized);
        }
        if let Some(target) = target {
            let target = kernel.proc(target).map_err(|_| GateError::Unauthorized)?;
            let owned = target.id == actor.id || kernel.is_descendant(target.id, actor.id);
            if capability == Capability::KillProcess {
                if target.id == actor.id || !owned {
                    return Err(GateError::Unauthorized);
                }
                let authority = kernel.policy(actor.instance())?;
                let protected = kernel.policy(target.instance())?;
                if target.access_mode > actor.access_mode
                    || actor.work_mode == WorkMode::Plan && target.work_mode != WorkMode::Plan
                    || !protected.granted_caps.is_subset(&authority.granted_caps)
                {
                    return Err(GateError::Unauthorized);
                }
                return Ok(());
            }
            if capability == Capability::SendInput {
                if target.session_id != actor.session_id {
                    return Err(GateError::Unauthorized);
                }
                Self::message_route(kernel, actor, target)?;
                return Self::target_ceiling(actor, target);
            }
            if target.session_id != actor.session_id {
                return Err(GateError::Unauthorized);
            }
            let scoped = matches!(
                capability,
                Capability::ReadProcess | Capability::CaptureTerminal
            );
            if scoped && !owned {
                return Err(GateError::Unauthorized);
            }
            if matches!(
                capability,
                Capability::ControlTerminal | Capability::Configure | Capability::Schedule
            ) {
                Self::target_ceiling(actor, target)?;
            }
        }
        Ok(())
    }

    fn message_route(
        kernel: &Kernel,
        actor: &ProcRecord,
        target: &ProcRecord,
    ) -> Result<(), GateError> {
        if actor.spawned_by == Some(target.id) {
            return Ok(());
        }
        let child = target.spawned_by == Some(actor.id);
        let peers = actor.session_id == target.session_id
            && actor.id != target.id
            && actor.spawned_by.is_some()
            && actor.spawned_by == target.spawned_by
            && kernel.policy(actor.instance())?.peer_messaging
            && kernel.policy(target.instance())?.peer_messaging;
        if !child && !peers {
            return Err(GateError::Unauthorized);
        }
        Self::target_ceiling(actor, target)
    }

    fn target_ceiling(actor: &ProcRecord, target: &ProcRecord) -> Result<(), GateError> {
        if target.access_mode > actor.access_mode {
            return Err(GateError::AccessEscalation);
        }
        Ok(())
    }

    fn require(
        actor: &ProcRecord,
        claims: &ProcClaims,
        capability: Capability,
    ) -> Result<(), GateError> {
        if !claims.capabilities.contains(&capability)
            || capability.is_mutating()
                && (actor.access_mode == AccessMode::ReadOnly || actor.work_mode == WorkMode::Plan)
        {
            return Err(GateError::Unauthorized);
        }
        Ok(())
    }
}
