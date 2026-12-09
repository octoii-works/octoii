//! Serializable framing and calls for local daemon transports.

use std::fmt;

use octoii_core::{
    DispatchId, EntryDelta, GateError, ProcEntry, ProcInstance, ProcTarget, ProcToken, SessionId,
    TerminalActivityFrame, TerminalFrame, TerminalRole, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use zeroize::ZeroizeOnDrop;

use crate::{
    config_rpc::ConfigEvent,
    storage::StorageError,
    syscall::{Syscall, SyscallReply},
};

pub const SOCKET_NAME: &str = "octoii.sock";
pub const PROTOCOL: &str = "octoii/rpc/v1";
const FRAME_REVISION: u8 = 1;

#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
pub enum RpcCredential {
    Host([u8; 32]),
    Proc(#[serde(with = "proc_bearer")] ProcToken),
}

mod proc_bearer {
    use octoii_core::ProcToken;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        token: &ProcToken,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        token.with_secret(|bytes| bytes.serialize(serializer))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ProcToken, D::Error> {
        <[u8; 32]>::deserialize(deserializer).map(ProcToken::from_bytes)
    }
}

impl fmt::Debug for RpcCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(_) => f.write_str("Host([REDACTED])"),
            Self::Proc(_) => f.write_str("Proc([REDACTED])"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum EntryFrame {
    Live(EntryDelta),
    Committed {
        seq: u64,
        item: ProcEntry,
    },
    /// Discard provisional items and reopen after the last committed sequence.
    ResyncRequired,
    /// The verified store could not supply the next part of the committed log.
    ColdGap,
    /// The Proc is terminal and its committed log has been drained.
    Ended,
    /// The exact cancellable dispatch on this Proc entry feed.
    ActiveTurn(Option<DispatchId>),
}

#[derive(Debug, Serialize, Deserialize, thiserror::Error)]
pub enum RpcError {
    #[error("Agent-OS authentication failed")]
    Unauthorized,
    #[error("Agent-OS protocol version is unsupported")]
    UnsupportedProtocol,
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Store(#[from] StorageError),
    #[error("{message}")]
    Host { message: String },
}

#[derive(Serialize, Deserialize)]
pub struct RpcRequest {
    pub protocol: String,
    revision: u8,
    pub credential: RpcCredential,
    pub call: RpcCall,
}

impl RpcRequest {
    pub fn new(credential: RpcCredential, call: RpcCall) -> Self {
        Self {
            protocol: PROTOCOL.into(),
            revision: FRAME_REVISION,
            credential,
            call,
        }
    }

    pub fn is_current(&self) -> bool {
        self.protocol == PROTOCOL && self.revision == FRAME_REVISION
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SessionHealthView {
    Healthy {
        lease_gen: u64,
    },
    Degraded {
        since_ms: u64,
        attempts: u32,
        next_retry_ms: u64,
    },
    FenceLost {
        observed_at_ms: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionHealthChanged {
    pub session: SessionId,
    pub health: SessionHealthView,
}

/// The exact managed sidecar of a local Proc or operator MCP connection.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum SidecarTarget {
    Proc(ProcInstance),
    Operator(Option<SessionId>),
}

/// Human-only operations on the inherited managed sidecar connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SidecarOperation {
    SecretFill,
    InspectForms,
    ScreencastStart,
    ScreencastInput,
    ScreencastStop,
    SubscribeAudit,
    PasskeyRegister,
    PasskeyAssert,
}

impl SidecarOperation {
    pub fn streams(self) -> bool {
        matches!(self, Self::ScreencastStart | Self::SubscribeAudit)
    }
}

/// JSON that can contain transient credentials or private key material.
#[derive(Eq, PartialEq, Serialize, Deserialize, ZeroizeOnDrop)]
pub struct SidecarPayload(pub String);

impl fmt::Debug for SidecarPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
pub enum RpcCall {
    Syscall(Box<Syscall>),
    ObserveTerminal {
        target: ProcTarget,
        role: TerminalRole,
    },
    ObserveEntries {
        target: ProcInstance,
        after: Option<u64>,
    },
    ObserveTerminalActivity,
    ObserveSessionHealth {
        session: SessionId,
    },
    RecoverSessionWriter {
        session: SessionId,
    },
    ObserveConfigEvents {
        workspace: Option<WorkspaceId>,
    },
    SidecarControl {
        target: SidecarTarget,
        operation: SidecarOperation,
        params: SidecarPayload,
    },
    ObserveOverview,
}

#[derive(Serialize, Deserialize)]
pub enum RpcReply {
    Syscall(Box<SyscallReply>),
    SessionHealth(SessionHealthChanged),
    SidecarControl(SidecarPayload),
}

#[derive(Serialize, Deserialize)]
pub enum RpcFrame {
    Reply(Box<Result<RpcReply, RpcError>>),
    Terminal(TerminalFrame),
    Entry(Box<EntryFrame>),
    TerminalActivity(Box<TerminalActivityFrame>),
    SessionHealthChanged(SessionHealthChanged),
    Config(Box<ConfigEvent>),
    SidecarEvent(String),
    Overview(Box<crate::overview::OverviewEvent>),
}

impl RpcFrame {
    pub fn reply(result: Result<RpcReply, RpcError>) -> Self {
        Self::Reply(Box::new(result))
    }

    pub fn syscall(result: Result<SyscallReply, RpcError>) -> Self {
        Self::reply(result.map(|reply| RpcReply::Syscall(Box::new(reply))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_credentials_guarantee_zeroizing_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<RpcCredential>();
        assert_zeroize_on_drop::<SidecarPayload>();
    }

    #[test]
    fn unknown_credential_tags_do_not_decode_as_caller_authority() {
        let mut unknown = [0; 33];
        unknown[0] = 2;
        assert!(postcard::from_bytes::<RpcCredential>(&unknown).is_err());
    }

    #[test]
    fn request_admission_requires_the_canonical_label_and_initial_revision() {
        let request = RpcRequest::new(
            RpcCredential::Host([0; 32]),
            RpcCall::Syscall(Box::new(Syscall::List { session: None })),
        );
        let wire = postcard::to_allocvec(&request).unwrap();
        let decoded: RpcRequest = postcard::from_bytes(&wire).unwrap();
        assert_eq!(decoded.protocol, "octoii/rpc/v1");
        assert_eq!(decoded.revision, 1);
        assert!(decoded.is_current());

        for revision in [0, 2] {
            let mut invalid = postcard::from_bytes::<RpcRequest>(&wire).unwrap();
            invalid.revision = revision;
            let invalid = postcard::to_allocvec(&invalid).unwrap();
            assert!(
                !postcard::from_bytes::<RpcRequest>(&invalid)
                    .unwrap()
                    .is_current()
            );
        }

        let invalid = RpcRequest {
            protocol: "octoii/v1".into(),
            ..request
        };
        let invalid = postcard::to_allocvec(&invalid).unwrap();
        assert!(
            !postcard::from_bytes::<RpcRequest>(&invalid)
                .unwrap()
                .is_current()
        );
    }

    #[test]
    fn credentials_redact_diagnostics_and_round_trip_by_role() {
        for (credential, name) in [
            (RpcCredential::Host([3; 32]), "Host"),
            (RpcCredential::Proc(ProcToken::from_bytes([5; 32])), "Proc"),
        ] {
            assert_eq!(format!("{credential:?}"), format!("{name}([REDACTED])"));
            let bytes = postcard::to_allocvec(&credential).unwrap();
            let decoded: RpcCredential = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(postcard::to_allocvec(&decoded).unwrap(), bytes);
        }
    }
}
