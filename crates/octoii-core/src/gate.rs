use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::{
    browser::{BrowserError, BrowserOwner},
    secrets::Redacted,
};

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
    OpenView = 4 => "open_view",
    CaptureView = 5 => "capture_view",
    Spawn = 6 => "spawn",
    SendInput = 7 => "send_input",
    ControlTerminal = 8 => "control_terminal",
    KillProcess = 9 => "kill_process",
    ReadMemory = 10 => "read_memory",
    Configure = 11 => "configure",
    Schedule = 12 => "schedule",
    ReadProfiles = 13 => "read_profiles",
    CaptureTerminal = 14 => "capture_terminal",
    BrowserRead = 15 => "browser_read",
    CapturePreview = 16 => "capture_preview",
    RequestPeerChange = 17 => "request_peer_change",
    WriteMemory = 19 => "write_memory",
    BrowserOpen = 20 => "browser_open",
    BrowserAct = 21 => "browser_act",
}

#[cfg(test)]
mod capability_encoding {
    use super::Capability;

    #[test]
    fn a_retired_grant_never_decodes_as_a_surviving_authority() {
        assert!(postcard::from_bytes::<Capability>(&[18]).is_err());
        assert_eq!(
            postcard::from_bytes::<Capability>(&[19]).unwrap(),
            Capability::WriteMemory
        );
        assert_eq!(postcard::to_stdvec(&Capability::WriteMemory).unwrap(), [19]);
        assert_eq!(
            serde_json::to_string(&Capability::WriteMemory).unwrap(),
            r#""write_memory""#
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
                | Self::WriteMemory
                | Self::BrowserOpen
                | Self::BrowserAct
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
                Capability::OpenView,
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
    UiOpen(SessionId),
    UiShot(SessionId),
    CaptureTerminal(SessionId, ProcInstance),
    ReadMemory,
    WriteMemory,
    BrowserOpen(SessionId),
    BrowserList(SessionId),
    BrowserRead(SessionId, BrowserOwner),
    BrowserAct(SessionId, BrowserOwner),
    BrowserCapture(SessionId, BrowserOwner),
    BrowserManage(SessionId),
    BrowserEval(SessionId),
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
    #[error(transparent)]
    Browser(#[from] BrowserError),
}

pub struct Gate;

impl Gate {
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
            Operation::UiOpen(session) => (Capability::OpenView, None, Some(session)),
            Operation::UiShot(session) => (Capability::CaptureView, None, Some(session)),
            Operation::CaptureTerminal(session, target) => {
                (Capability::CaptureTerminal, Some(target), Some(session))
            }
            Operation::ReadMemory => (Capability::ReadMemory, None, None),
            Operation::WriteMemory => (Capability::WriteMemory, None, None),
            Operation::BrowserOpen(session) => (Capability::BrowserOpen, None, Some(session)),
            Operation::BrowserList(session) => (Capability::BrowserRead, None, Some(session)),
            Operation::BrowserRead(session, BrowserOwner::Proc(owner))
                if owner == actor.instance() =>
            {
                (Capability::BrowserRead, None, Some(session))
            }
            Operation::BrowserAct(session, BrowserOwner::Proc(owner))
                if owner == actor.instance() =>
            {
                (Capability::BrowserAct, None, Some(session))
            }
            Operation::BrowserCapture(session, BrowserOwner::Proc(owner))
                if owner == actor.instance() =>
            {
                Self::require(actor, claims, Capability::BrowserRead)?;
                (Capability::CapturePreview, None, Some(session))
            }
            _ => return Err(GateError::Unauthorized),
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
                return Self::target_ceiling(actor, target);
            }
            if target.session_id != actor.session_id {
                return Err(GateError::Unauthorized);
            }
            let scoped = matches!(
                capability,
                Capability::ReadProcess | Capability::SendInput | Capability::CaptureTerminal
            );
            if scoped && !owned {
                return Err(GateError::Unauthorized);
            }
            if matches!(
                capability,
                Capability::SendInput
                    | Capability::ControlTerminal
                    | Capability::Configure
                    | Capability::Schedule
            ) {
                Self::target_ceiling(actor, target)?;
            }
        }
        Ok(())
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
