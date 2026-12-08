//! Serializable framing and calls for local daemon transports.

use std::fmt;

use octoii_core::{
    AccessMode, DispatchId, EntryDelta, GateError, ProcEntry, ProcInstance, ProcToken, SessionId,
    TerminalActivityFrame, TerminalFrame, WorkMode,
};
use serde::{Deserialize, Serialize};
use zeroize::ZeroizeOnDrop;

use crate::{
    attachments::ComposerAttachment,
    config::{ConfigEvent, ConfigSnapshot},
    settings::ModelSelection,
    storage::StorageError,
    syscall::{Syscall, SyscallReply},
    window::{
        AnchoredDraft, BlockPlacement, BlockTarget, PaneRef, TerminalInput, TerminalTarget,
        WindowAction, WindowError, WindowRequest, WindowResponse, WindowResult,
    },
};

pub const SOCKET_NAME: &str = "octoii.sock";
pub const PROTOCOL: &str = "octoii/v1";
const FRAME_REVISION: u8 = 12;

#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
pub enum RpcCredential {
    Host([u8; 32]),
    Proc(#[serde(with = "proc_bearer")] ProcToken),
    Window([u8; 32]),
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
            Self::Window(_) => f.write_str("Window([REDACTED])"),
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
    /// The exact cancellable dispatch on a window entry feed.
    ActiveTurn(Option<DispatchId>),
}

#[derive(Debug, Serialize, Deserialize, thiserror::Error)]
pub enum RpcError {
    #[error(transparent)]
    Window(#[from] WindowError),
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

#[derive(Eq, PartialEq, Serialize, Deserialize)]
pub enum RpcCall {
    Syscall(Syscall),
    WindowAction(WindowAction),
    WindowIssueTicket,
    WindowAttach {
        ticket: [u8; 32],
    },
    WindowOpenBlock {
        session: SessionId,
        target: BlockTarget,
        place: BlockPlacement,
    },
    WindowSendDraft {
        draft: AnchoredDraft,
    },
    WindowBrowserCite {
        pane: PaneRef,
        target: ProcInstance,
        citation: Box<crate::browser::BrowserCitation>,
    },
    WindowControlTerminal {
        pane: PaneRef,
    },
    WindowTerminalInput(TerminalInput),
    WindowTerminalHistory {
        pane: PaneRef,
        before_line: u64,
        limit: u16,
    },
    ObserveTerminal {
        target: TerminalTarget,
    },
    ObserveEntries {
        target: ProcInstance,
        after: Option<u64>,
    },
    WindowSend {
        target: ProcInstance,
        text: String,
    },
    WindowConfigure {
        target: ProcInstance,
        work_mode: WorkMode,
        access_mode: AccessMode,
    },
    WindowInspectModel {
        target: ProcInstance,
    },
    WindowSelectModel {
        target: ProcInstance,
        selection: ModelSelection,
    },
    WindowObserveTerminalActivity,
    WindowCancelTurn {
        target: ProcInstance,
        dispatch: DispatchId,
    },
    WindowObserveEntries {
        target: ProcInstance,
        after: Option<u64>,
    },
    WindowSendAttachments {
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    },
    ObserveSessionHealth {
        session: SessionId,
    },
    RecoverSessionWriter {
        session: SessionId,
    },
    GetApprovedConfig,
    ObserveConfigEvents,
}

#[derive(Serialize, Deserialize)]
pub enum RpcReply {
    Syscall(Box<SyscallReply>),
    Window(WindowResult),
    WindowTicket([u8; 32]),
    SessionHealth(SessionHealthChanged),
    ApprovedConfig(Box<ConfigSnapshot>),
}

#[derive(Serialize, Deserialize)]
pub enum RpcFrame {
    Reply(Box<Result<RpcReply, RpcError>>),
    WindowAttached { draft_token: [u8; 32] },
    WindowRequest(Box<WindowRequest>),
    WindowResponse(Box<WindowResponse>),
    Terminal(TerminalFrame),
    Entry(EntryFrame),
    TerminalActivity(Box<TerminalActivityFrame>),
    SessionHealthChanged(SessionHealthChanged),
    Config(Box<ConfigEvent>),
}

impl RpcFrame {
    pub fn reply(result: Result<RpcReply, RpcError>) -> Self {
        Self::Reply(Box::new(result))
    }

    pub fn syscall(result: Result<SyscallReply, RpcError>) -> Self {
        Self::reply(result.map(|reply| RpcReply::Syscall(Box::new(reply))))
    }

    pub fn window(result: Result<WindowResult, WindowError>) -> Self {
        Self::reply(result.map(RpcReply::Window).map_err(RpcError::Window))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::WindowCredential;

    #[test]
    fn rpc_credentials_guarantee_zeroizing_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<RpcCredential>();
        assert_zeroize_on_drop::<WindowCredential>();
    }

    #[test]
    fn incompatible_request_layouts_cannot_select_an_operation() {
        let credential = RpcCredential::Host([0; 32]);
        let call = RpcCall::Syscall(Syscall::List { session: None });
        let old = postcard::to_allocvec(&(PROTOCOL, &credential, &call)).unwrap();
        if let Ok(request) = postcard::from_bytes::<RpcRequest>(&old) {
            assert!(!request.is_current());
        }
        let request = RpcRequest::new(credential, call);
        let current = postcard::to_allocvec(&request).unwrap();
        assert!(postcard::from_bytes::<(&str, RpcCredential, RpcCall)>(&current).is_err());
        let decoded: RpcRequest = postcard::from_bytes(&current).unwrap();
        assert!(decoded.is_current());
        let prior = RpcRequest {
            revision: FRAME_REVISION - 1,
            ..decoded
        };
        let prior = postcard::to_allocvec(&prior).unwrap();
        assert!(
            !postcard::from_bytes::<RpcRequest>(&prior)
                .unwrap()
                .is_current()
        );
    }

    #[test]
    fn credentials_redact_diagnostics_and_round_trip_by_role() {
        for (credential, name) in [
            (RpcCredential::Host([3; 32]), "Host"),
            (RpcCredential::Window([4; 32]), "Window"),
            (RpcCredential::Proc(ProcToken::from_bytes([5; 32])), "Proc"),
        ] {
            assert_eq!(format!("{credential:?}"), format!("{name}([REDACTED])"));
            let bytes = postcard::to_allocvec(&credential).unwrap();
            let decoded: RpcCredential = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(postcard::to_allocvec(&decoded).unwrap(), bytes);
        }
    }
}
