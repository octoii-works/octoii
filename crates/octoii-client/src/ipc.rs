//! Length-prefixed local daemon control messages and ephemeral events.

#[cfg(unix)]
pub(crate) mod client;
mod value;

use std::{
    io::{self, ErrorKind},
    path::PathBuf,
};

use octoii_core::{
    agent::{ApprovalIntent, CodeModeOperation, CodeModeReceipt, InboxItem},
    catalog::{McpConfig, WorkspaceMarker},
    llm::ReasoningEffort,
    permissions::Mode,
    secrets::Redacted,
    stream::{LiveEnvelope, LiveEvent, LiveSnapshot},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use siphon_store::{DeviceId, ScopeId};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::workspace::{AttachmentData, AttachmentReply, WorkspaceAction, WorkspaceReply};
use crate::{DeviceGrant, DeviceRequest, NewThread, PeerTunnelConfig, reactive::PeerPath};

pub const SOCKET_NAME: &str = "daemon.sock";
/// Bump for wire-incompatible changes to daemon commands, replies, or events.
pub const DAEMON_PROTOCOL_VERSION: u32 = 13;
const MAX_FRAME_LEN: u32 = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub enum RuntimeOp {
    Status,
    CreateThread(NewThread),
    CreateThreadInWorkspace {
        title: String,
        model: String,
        workspace: String,
        mode: Mode,
    },
    OpenThread(String),
    DeleteThread(String),
    Turn {
        thread: String,
        #[serde(with = "value")]
        item: InboxItem,
        options: TurnOptions,
    },
    Queue {
        thread: String,
        #[serde(with = "value")]
        item: InboxItem,
    },
    SyncNow {
        endpoint: Option<String>,
    },
    SyncPeer {
        #[serde(with = "WireDeviceId")]
        device: DeviceId,
        config: PeerTunnelConfig,
    },
    Vault(VaultOp),
    SetMcp {
        name: String,
        #[serde(with = "value")]
        config: McpConfig,
    },
    RemoveMcp(String),
    RegisterWorkspace(PathBuf),
    SetWorkspaceMarker {
        workspace: String,
        marker: WorkspaceMarker,
    },
    SetRemoteWorkspace {
        workspace: String,
        config: PeerTunnelConfig,
    },
    AddDevice(DeviceRequest),
    RevokeDevice(#[serde(with = "WireDeviceId")] DeviceId),
    ExportDevice(#[serde(with = "WireDeviceId")] DeviceId),
    PublishRosters(String),
    ReadArtifact {
        thread: String,
        artifact: String,
        path: String,
        range: (u64, usize),
        endpoint: Option<String>,
    },
    WatchChanges,
    WatchThread(String),
    ConfigureThread {
        thread: String,
        model: String,
        mode: Mode,
    },
    ArchiveThread {
        thread: String,
        archived: bool,
    },
    WorkspaceAction {
        thread: String,
        action: WorkspaceAction,
    },
    Attach {
        thread: String,
        attachment: AttachmentData,
    },
    McpTools(String),
    SaveSkill {
        title: String,
        body: String,
    },
    EditSkill {
        id: String,
        title: String,
        body: String,
    },
    DeleteSkill(String),
    SetModelDefaults {
        model: String,
        reasoning: Option<ReasoningEffort>,
    },
    ResolveApproval {
        thread: String,
        intent: ApprovalIntent,
        options: TurnOptions,
    },
    QueueApproval {
        thread: String,
        intent: ApprovalIntent,
    },
    RevertThreadCheckpoint {
        thread: String,
        turn_id: u64,
    },
    ForkThread {
        source_thread: String,
        at_seq: Option<u64>,
    },
    RetryTurn {
        thread: String,
        turn_id: u64,
    },
    KeepCatalogAdvisory {
        id: String,
    },
    CodeMode(#[serde(with = "value")] CodeModeRequest),
    CreateHarnessThread(#[serde(with = "value")] NewHarnessThread),
}

#[derive(Serialize, Deserialize)]
pub enum VaultOp {
    Set {
        name: String,
    },
    Collect {
        thread: String,
        intent: ApprovalIntent,
        options: TurnOptions,
    },
}

/// A vault-only second frame, transmitted on the local socket after admission.
#[derive(Debug, Serialize, Deserialize)]
pub struct VaultInput(#[serde(with = "octoii_core::secrets::vault_value")] pub Redacted<String>);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewHarnessThread {
    pub title: String,
    pub model: String,
    pub workspace: String,
    pub mode: Mode,
    pub descriptor: octoii_core::catalog::HarnessInstanceDescriptor,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeModeRequest {
    pub token: String,
    pub idempotency_key: String,
    pub operation: CodeModeOperation,
}

#[cfg(unix)]
pub use client::{execute_code_mode, execute_code_mode_with_progress};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodeModeProgress {
    pub generation: u32,
    pub event: octoii_core::agent::ScriptProgressEvent,
}

#[derive(Serialize, Deserialize)]
pub enum RuntimeReply {
    Status(DaemonStatus),
    Ack,
    Thread(String),
    Turn(TurnReceipt),
    Workspace(String),
    Grant(DeviceGrant),
    WorkspaceData(WorkspaceReply),
    Attachment(#[serde(with = "value")] AttachmentReply),
    ToolNames(Vec<String>),
    Bytes(Vec<u8>),
    CodeMode(#[serde(with = "value")] CodeModeReceipt),
    CodeModeProgress(#[serde(with = "value")] CodeModeProgress),
    VaultReady,
}

impl RuntimeReply {
    pub(crate) fn ack(self) -> crate::Result<()> {
        match self {
            Self::Ack => Ok(()),
            _ => Err(crate::Error::DaemonProtocol("expected acknowledgement")),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, thiserror::Error)]
pub enum OperationError {
    #[error("This vault label is already in use.")]
    SecretLabelTaken,
    #[error("thread {0} does not exist")]
    UnknownThread(String),
    #[error("use an HTTP(S), WebSocket, or tcp://IP:PORT sync endpoint")]
    InvalidSyncEndpoint,
    #[error("{0}")]
    Rejected(String),
    #[error(transparent)]
    ApprovalPresence(#[from] ApprovalPresenceError),
    #[error("Hub publication is fenced through {cutoff_ms} ms. Retry sync after that cutoff.")]
    GcPublicationFenced { cutoff_ms: u64 },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, thiserror::Error)]
pub enum ApprovalPresenceError {
    #[error("Device biometrics are unavailable on the resident host.")]
    Unavailable,
    #[error("Device authentication was cancelled.")]
    Cancelled,
    #[error("Device authentication did not verify this approval.")]
    Rejected,
    #[error("Another approval is awaiting device authentication.")]
    Busy,
    #[error("Device authentication expired. Review the request and try again.")]
    Expired,
}

pub type WireReply = std::result::Result<RuntimeReply, OperationError>;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    #[serde(with = "WireDeviceId")]
    pub device: DeviceId,
    pub protocol_version: u32,
    pub build: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TurnOptions {
    pub hub: Option<String>,
    pub reviewer_model: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TurnReceipt {
    Queued,
    /// The first and last committed event sequence numbers, inclusive.
    Complete(Option<(u64, u64)>),
}

#[derive(Serialize, Deserialize)]
pub enum RuntimeEvent {
    ScopeChanged(#[serde(with = "WireScopeId")] ScopeId),
    ScopesReset,
    PeerPath {
        peer: String,
        path: Option<PeerPath>,
    },
    Live(#[serde(with = "WireEnvelope")] LiveEnvelope),
    LiveSnapshot(LiveSnapshot),
}

/// Read a bounded frame consisting of a big-endian length and a postcard payload.
pub async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let length = reader.read_u32().await?;
    if length == 0 || length > MAX_FRAME_LEN {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid IPC frame length",
        ));
    }
    let mut bytes = vec![0; length as usize];
    reader.read_exact(&mut bytes).await?;
    let (value, remaining) = postcard::take_from_bytes(&bytes)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    if !remaining.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "trailing data in IPC frame",
        ));
    }
    Ok(value)
}

pub async fn write_frame<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &T,
) -> io::Result<()> {
    let bytes = postcard::to_allocvec(value)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    let length = u32::try_from(bytes.len())
        .ok()
        .filter(|length| (1..=MAX_FRAME_LEN).contains(length))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid IPC frame length"))?;
    writer.write_u32(length).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "DeviceId")]
struct WireDeviceId([u8; 32]);

#[derive(Serialize, Deserialize)]
#[serde(remote = "ScopeId")]
struct WireScopeId([u8; 16]);

#[derive(Serialize, Deserialize)]
#[serde(remote = "LiveEnvelope")]
struct WireEnvelope {
    sequence: u64,
    generation: Option<u64>,
    #[serde(with = "WireLiveEvent")]
    event: LiveEvent,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "LiveEvent")]
enum WireLiveEvent {
    TokenDelta(String),
    ReasoningDelta(String),
    ToolProgress {
        call_id: String,
        message: String,
    },
    TerminalChunk {
        terminal: String,
        offset: u64,
        data: Vec<u8>,
    },
    ViewTouched {
        id: String,
        revision: u64,
    },
    ArtifactTouched {
        id: String,
        revision: u64,
        updating: bool,
    },
    TurnStateChanged {
        phase: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reactive::PeerRoute;
    use octoii_core::{
        agent::{
            ApprovalDecision, ApprovalKind, ApprovalRequest, InboxSignal, MessagePart,
            QueuedMessage, QueuedMessageAction, QueuedMessageId, UserMessage,
        },
        catalog::McpTransport,
        llm::{FileRef, InputContent},
        stream::TerminalTail,
        view::{ActiveViewContext, ViewAnchor, ViewKind},
    };
    use serde_json::{json, to_value};
    use tokio::io::duplex;

    async fn roundtrip<T: Serialize + DeserializeOwned>(message: T) -> T {
        let (mut writer, mut reader) = duplex(8192);
        let received = async { read_frame(&mut reader).await.unwrap() };
        let (sent, received) = tokio::join!(write_frame(&mut writer, &message), received);
        sent.unwrap();
        received
    }

    #[tokio::test]
    async fn roundtrips_the_local_approval_intent() {
        let request = ApprovalRequest {
            id: "approval-0".into(),
            kind: ApprovalKind::Question {
                call_id: "call".into(),
                tool_name: "ask".into(),
                prompt: "Continue?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_custom: true,
            },
            review_reason: None,
        };
        let intent =
            ApprovalIntent::respond(&request, ApprovalDecision::Approve, Some("yes".into()))
                .unwrap();
        let expected = to_value(&intent).unwrap();
        let RuntimeOp::ResolveApproval {
            thread,
            intent,
            options,
        } = roundtrip(RuntimeOp::ResolveApproval {
            thread: "thread".into(),
            intent,
            options: TurnOptions {
                hub: None,
                reviewer_model: Some("test/reviewer".into()),
            },
        })
        .await
        else {
            panic!("expected a local approval");
        };
        assert_eq!(thread, "thread");
        assert_eq!(to_value(&intent).unwrap(), expected);
        assert_eq!(options.reviewer_model.as_deref(), Some("test/reviewer"));
    }

    #[tokio::test]
    async fn vault_value_roundtrips_only_in_the_private_input_frame() {
        let raw = "vault-frame-sentinel";
        let value: Redacted<String> = raw.into();
        assert!(!format!("{value:?}").contains(raw));
        assert!(!to_value(&value).unwrap().to_string().contains(raw));
        let input = VaultInput(value);
        assert!(!format!("{input:?}").contains(raw));
        let op = RuntimeOp::Vault(VaultOp::Set {
            name: "label".into(),
        });
        assert!(!to_value(&op).unwrap().to_string().contains(raw));
        assert_eq!(roundtrip(input).await.0, raw.into());
    }

    #[tokio::test]
    async fn roundtrips_turns_with_tagged_content_and_options() {
        let item = InboxItem::SubmitMessage(UserMessage {
            parts: vec![
                MessagePart::Content(InputContent::text("Read this file")),
                MessagePart::Content(InputContent::InputFile {
                    file: FileRef {
                        reference: "sha256:file".into(),
                        media_type: "text/plain".into(),
                        filename: None,
                    },
                }),
            ],
            active_view: Some(ActiveViewContext {
                view_id: "main".into(),
                kind: ViewKind::File,
                location: ViewAnchor::Lines { start: 1, end: 5 },
            }),
            sender_device: DeviceId([1; 32]),
        });
        let expected = to_value(&item).unwrap();
        let RuntimeOp::Turn {
            thread,
            item,
            options,
        } = roundtrip(RuntimeOp::Turn {
            thread: "thread".into(),
            item,
            options: TurnOptions {
                hub: Some("tcp://127.0.0.1:7300".into()),
                reviewer_model: Some("test/reviewer".into()),
            },
        })
        .await
        else {
            panic!("expected turn");
        };
        assert_eq!(thread, "thread");
        assert_eq!(to_value(item).unwrap(), expected);
        assert_eq!(options.hub.as_deref(), Some("tcp://127.0.0.1:7300"));
        assert_eq!(options.reviewer_model.as_deref(), Some("test/reviewer"));

        let payload = json!({"values": [u64::MAX, -20, 0.5, null, {"nested": true}]});
        let RuntimeOp::Queue {
            item: InboxItem::Signal(signal),
            ..
        } = roundtrip(RuntimeOp::Queue {
            thread,
            item: InboxItem::Signal(InboxSignal {
                id: [2; 16],
                topic: "test".into(),
                payload: payload.clone(),
            }),
        })
        .await
        else {
            panic!("expected queued signal");
        };
        assert_eq!(signal.payload, payload);
    }

    #[tokio::test]
    async fn roundtrips_queued_message_actions() {
        let id = QueuedMessageId([17; 16]);
        for action in [
            QueuedMessageAction::Add(QueuedMessage {
                id,
                message: UserMessage {
                    parts: vec![MessagePart::Content(InputContent::text("follow up"))],
                    active_view: None,
                    sender_device: DeviceId([1; 32]),
                },
            }),
            QueuedMessageAction::Edit {
                id,
                text: "amended".into(),
            },
            QueuedMessageAction::Promote(id),
            QueuedMessageAction::Cancel(id),
        ] {
            let RuntimeOp::Queue {
                thread,
                item: InboxItem::QueuedMessage(decoded),
            } = roundtrip(RuntimeOp::Queue {
                thread: "thread".into(),
                item: InboxItem::QueuedMessage(action.clone()),
            })
            .await
            else {
                panic!("expected queued message action");
            };
            assert_eq!(thread, "thread");
            assert_eq!(decoded, action);
        }
    }

    #[test]
    fn terminal_reconnect_snapshot_fits_one_daemon_frame() {
        use octoii_core::stream::{LiveEventBus, TERMINAL_BUFFER_LIMIT};
        use std::num::NonZeroUsize;

        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        for index in 0..65 {
            bus.publish(LiveEvent::TerminalChunk {
                terminal: format!("terminal-{index}"),
                offset: 0,
                data: vec![0xff; TERMINAL_BUFFER_LIMIT],
            });
        }
        let event = RuntimeEvent::LiveSnapshot(bus.subscribe_with_snapshot().snapshot);
        let wire = postcard::to_allocvec(&event).unwrap();
        assert!(wire.len() <= MAX_FRAME_LEN as usize);
    }

    #[tokio::test]
    async fn roundtrips_configuration_and_live_events() {
        for transport in [
            McpTransport::Stdio {
                program: "fixture".into(),
                args: vec!["--test".into()],
                env: [("MODE".into(), "test".into())].into(),
            },
            McpTransport::Http {
                endpoint: "http://127.0.0.1/mcp".into(),
                bearer_secret: Some("fixture".into()),
            },
        ] {
            let expected = McpConfig { transport };
            let RuntimeOp::SetMcp { name, config } = roundtrip(RuntimeOp::SetMcp {
                name: "fixture".into(),
                config: expected.clone(),
            })
            .await
            else {
                panic!("expected MCP config");
            };
            assert_eq!(name, "fixture");
            assert_eq!(config, expected);
        }

        for event in [
            LiveEvent::TokenDelta("hello".into()),
            LiveEvent::ReasoningDelta("thinking".into()),
            LiveEvent::ToolProgress {
                call_id: "call".into(),
                message: "working".into(),
            },
            LiveEvent::TerminalChunk {
                terminal: "tty".into(),
                offset: 10,
                data: vec![0, 0xfe, 0xff],
            },
            LiveEvent::ViewTouched {
                id: "main".into(),
                revision: 8,
            },
            LiveEvent::TurnStateChanged {
                phase: "running_llm".into(),
            },
        ] {
            let expected = LiveEnvelope {
                sequence: 23,
                generation: Some(4),
                event,
            };
            let RuntimeEvent::Live(actual) = roundtrip(RuntimeEvent::Live(expected.clone())).await
            else {
                panic!("expected live event");
            };
            assert_eq!(actual, expected);
        }
        let expected = LiveSnapshot {
            sequence: 24,
            generation: Some(4),
            committed_watermark: 19,
            committed_generation: Some(3),
            text: "hello".into(),
            reasoning: "thinking".into(),
            tools: [("call".into(), "working".into())].into(),
            terminals: [(
                "tty".into(),
                TerminalTail {
                    last_sequence: 5,
                    offset: 3,
                    bytes: vec![0, 0xfe, 0xff],
                },
            )]
            .into(),
        };
        let RuntimeEvent::LiveSnapshot(actual) =
            roundtrip(RuntimeEvent::LiveSnapshot(expected.clone())).await
        else {
            panic!("expected live snapshot");
        };
        assert_eq!(actual, expected);

        let expected = PeerPath {
            via: PeerRoute::Ice,
            rtt_ms: 5,
        };
        let RuntimeEvent::PeerPath { peer, path } = roundtrip(RuntimeEvent::PeerPath {
            peer: "peer".into(),
            path: Some(expected),
        })
        .await
        else {
            panic!("expected peer path");
        };
        assert_eq!(peer, "peer");
        assert_eq!(path, Some(expected));
    }

    #[tokio::test]
    async fn workspace_marker_frames_preserve_each_optional_value() {
        use octoii_core::catalog::{WorkspaceColor, WorkspaceMarker};

        for emoji in ["", "🧪"] {
            for color in [None, Some(WorkspaceColor::Teal)] {
                let expected = WorkspaceMarker::new(emoji, color).unwrap();
                let RuntimeOp::SetWorkspaceMarker { workspace, marker } =
                    roundtrip(RuntimeOp::SetWorkspaceMarker {
                        workspace: "workspace".into(),
                        marker: expected.clone(),
                    })
                    .await
                else {
                    panic!("expected a workspace marker operation");
                };
                assert_eq!(workspace, "workspace");
                assert_eq!(marker, expected);
            }
        }
    }

    #[tokio::test]
    async fn rejects_oversized_and_trailing_frames() {
        let (mut writer, mut reader) = duplex(32);
        writer.write_u32(MAX_FRAME_LEN + 1).await.unwrap();
        assert!(
            matches!(read_frame::<RuntimeOp>(&mut reader).await, Err(error) if error.kind() == ErrorKind::InvalidData)
        );

        let mut bytes = postcard::to_allocvec(&RuntimeOp::Status).unwrap();
        bytes.push(0);
        writer
            .write_u32(bytes.len().try_into().unwrap())
            .await
            .unwrap();
        writer.write_all(&bytes).await.unwrap();
        assert!(
            matches!(read_frame::<RuntimeOp>(&mut reader).await, Err(error) if error.kind() == ErrorKind::InvalidData)
        );
    }
}
