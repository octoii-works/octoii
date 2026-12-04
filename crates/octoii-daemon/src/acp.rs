//! ACP admission and typed connections for the Agent-OS driver.

use std::{path::PathBuf, time::Duration};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{Agent, Client, ConnectTo, Error, v1, v2};
use octoii_core::proc_kernel::{
    ContextBuilder, DispatchId, DriverAdmission, DriverCaps, DriverError, DriverRequirements,
    ProcKind,
};
use tokio::{sync::mpsc, task::JoinHandle};

mod transcript;

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(15);
const UPDATE_CAPACITY: usize = 128;

/// Configure both supported versions. The SDK starts v2 and only selects v1
/// after the agent explicitly selects it in the initialize response.
pub struct AcpDriver;

enum AcpConnection {
    V1(v1::ConnectionTo<Agent>),
    V2(v2::ConnectionTo<Agent>),
}

impl AcpConnection {
    fn protocol_version(&self) -> ProtocolVersion {
        match self {
            Self::V1(_) => ProtocolVersion::V1,
            Self::V2(_) => ProtocolVersion::V2,
        }
    }
}

enum AcpUpdate {
    V1(v1::schema::SessionNotification),
    V2(v2::schema::UpdateSessionNotification),
}

/// The transport lives as long as this value. Dropping it cancels the SDK job.
pub struct AcpPeer {
    connection: AcpConnection,
    caps: DriverCaps,
    stdio_mcp: bool,
    updates: mpsc::Receiver<AcpUpdate>,
    task: ConnectionTask,
}

impl AcpPeer {
    pub fn protocol_version(&self) -> ProtocolVersion {
        self.connection.protocol_version()
    }

    pub fn caps(&self) -> DriverCaps {
        self.caps
    }

    pub fn is_closed(&self) -> bool {
        self.task.0.is_finished()
    }

    /// Verify driver evidence before opening a session or accepting task input.
    pub async fn open_session(
        self,
        cwd: PathBuf,
        admission: DriverAdmission,
        requirements: DriverRequirements,
    ) -> Result<AcpSession, DriverError> {
        self.open_session_with_mcp(cwd, admission, requirements, None)
            .await
    }

    pub(crate) async fn open_session_with_mcp(
        self,
        cwd: PathBuf,
        admission: DriverAdmission,
        requirements: DriverRequirements,
        mcp: Option<octoii_harness_core::McpStdio>,
    ) -> Result<AcpSession, DriverError> {
        DriverAdmission {
            caps: self.caps,
            ..admission
        }
        .verify(requirements)?;
        if !cwd.is_absolute() {
            return Err(DriverError::Failed("ACP workspace must be absolute".into()));
        }
        let protocol = match self.connection {
            AcpConnection::V1(connection) => {
                let servers = mcp
                    .into_iter()
                    .map(|server| {
                        v1::schema::McpServer::Stdio(
                            v1::schema::McpServerStdio::new(server.name, server.command)
                                .args(server.args)
                                .env(
                                    server
                                        .environment
                                        .into_iter()
                                        .map(|(key, value)| {
                                            v1::schema::EnvVariable::new(key, value)
                                        })
                                        .collect(),
                                ),
                        )
                    })
                    .collect();
                let id = connection
                    .send_request(v1::schema::NewSessionRequest::new(cwd).mcp_servers(servers))
                    .block_task()
                    .await
                    .map_err(session_open_failed)?
                    .session_id;
                AcpSessionProtocol::V1 { connection, id }
            }
            AcpConnection::V2(connection) => {
                let servers = mcp
                    .into_iter()
                    .filter(|_| self.stdio_mcp)
                    .map(|server| {
                        v2::schema::McpServer::Stdio(
                            v2::schema::McpServerStdio::new(server.name, server.command)
                                .args(server.args)
                                .env(
                                    server
                                        .environment
                                        .into_iter()
                                        .map(|(key, value)| {
                                            v2::schema::EnvVariable::new(key, value)
                                        })
                                        .collect(),
                                ),
                        )
                    })
                    .collect();
                let id = connection
                    .send_request(v2::schema::NewSessionRequest::new(cwd).mcp_servers(servers))
                    .block_task()
                    .await
                    .map_err(session_open_failed)?
                    .session_id;
                AcpSessionProtocol::V2 { connection, id }
            }
        };
        Ok(AcpSession {
            protocol,
            updates: self.updates,
            _task: self.task,
        })
    }
}

pub struct AcpSession {
    protocol: AcpSessionProtocol,
    updates: mpsc::Receiver<AcpUpdate>,
    _task: ConnectionTask,
}

enum AcpSessionProtocol {
    V1 {
        connection: v1::ConnectionTo<Agent>,
        id: v1::schema::SessionId,
    },
    V2 {
        connection: v2::ConnectionTo<Agent>,
        id: v2::schema::SessionId,
    },
}

/// ACP v1 completes a prompt in the response. ACP v2 acknowledges acceptance
/// in the response and reports completion later through session updates.
#[derive(Debug, Eq, PartialEq)]
pub enum AcpPromptOutcome {
    Completed(v1::schema::StopReason),
    Accepted(v2::schema::MessageId),
}

impl AcpSession {
    pub fn is_closed(&self) -> bool {
        self._task.0.is_finished()
    }

    pub async fn prompt_with_context(
        &self,
        context: &ContextBuilder<'_>,
        input: &str,
    ) -> Result<AcpPromptOutcome, DriverError> {
        self.prompt(context.task_input(ProcKind::Agent, input))
            .await
    }

    pub async fn prompt(&self, text: String) -> Result<AcpPromptOutcome, DriverError> {
        self.protocol.prompt(None, text).await
    }
}

impl AcpSessionProtocol {
    async fn prompt(
        &self,
        dispatch: Option<DispatchId>,
        text: String,
    ) -> Result<AcpPromptOutcome, DriverError> {
        match self {
            AcpSessionProtocol::V1 { connection, id } => {
                use v1::schema::{ContentBlock, PromptRequest, TextContent};
                let response = connection
                    .send_request(PromptRequest::new(
                        id.clone(),
                        vec![ContentBlock::Text(TextContent::new(text))],
                    ))
                    .block_task()
                    .await
                    .map_err(driver_error)?;
                Ok(AcpPromptOutcome::Completed(response.stop_reason))
            }
            AcpSessionProtocol::V2 { connection, id } => {
                let key = dispatch
                    .map(|id| v2::schema::IdempotencyKey::new(hex::encode(id.0)))
                    .transpose()
                    .map_err(|error| DriverError::Failed(error.to_string()))?;
                let response = connection
                    .send_request(
                        v2::schema::PromptRequest::new(id.clone(), vec![text.into()])
                            .idempotency_key(key),
                    )
                    .block_task()
                    .await
                    .map_err(driver_error)?;
                Ok(AcpPromptOutcome::Accepted(response.message_id))
            }
        }
    }
}

fn driver_error(error: Error) -> DriverError {
    DriverError::Failed(error.to_string())
}

fn session_open_failed(_: Error) -> DriverError {
    DriverError::Failed("ACP could not open the authenticated session".into())
}

struct ConnectionTask(JoinHandle<Result<(), Error>>);

impl Drop for ConnectionTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl AcpDriver {
    /// The host provides the transport after binding it to the authorized account.
    pub async fn connect<T: ConnectTo<Client>>(
        transport: impl FnMut() -> T + Send + 'static,
    ) -> Result<AcpPeer, DriverError> {
        let (ready, mut initialized) = mpsc::channel(1);
        let (events, updates) = mpsc::channel(UPDATE_CAPACITY);
        let v1_ready = ready.clone();
        let v1_events = events.clone();
        let connector = Client
            .protocol_connector()
            .with_v1(move || {
                let ready = v1_ready.clone();
                let events = v1_events.clone();
                Client
                    .v1()
                    .on_receive_notification(
                        async move |notification: v1::schema::SessionNotification, _| {
                            events
                                .send(AcpUpdate::V1(notification))
                                .await
                                .map_err(Error::into_internal_error)
                        },
                        agent_client_protocol::on_receive_notification!(),
                    )
                    .with_spawned(async move |connection: v1::ConnectionTo<Agent>| {
                        let response = connection
                            .send_request(v1::schema::InitializeRequest::new(ProtocolVersion::V1))
                            .block_task()
                            .await?;
                        if response.protocol_version != ProtocolVersion::V1 {
                            return Err(Error::invalid_params()
                                .data("unexpected ACP version on v1 connection"));
                        }
                        let caps = DriverCaps {
                            structured_events: true,
                            ..DriverCaps::default()
                        };
                        ready
                            .send((AcpConnection::V1(connection), caps, true))
                            .await
                            .map_err(Error::into_internal_error)
                    })
            })
            .with_v2(move || {
                let ready = ready.clone();
                let events = events.clone();
                Client
                    .v2()
                    .on_receive_notification(
                        async move |notification: v2::schema::UpdateSessionNotification, _| {
                            events
                                .send(AcpUpdate::V2(notification))
                                .await
                                .map_err(Error::into_internal_error)
                        },
                        agent_client_protocol::on_receive_notification!(),
                    )
                    .with_spawned(async move |connection: v2::ConnectionTo<Agent>| {
                        let response = connection
                            .send_request(v2::schema::InitializeRequest::new(
                                ProtocolVersion::V2,
                                v2::schema::Implementation::new(
                                    "octoii",
                                    env!("CARGO_PKG_VERSION"),
                                ),
                            ))
                            .block_task()
                            .await?;
                        if response.protocol_version != ProtocolVersion::V2 {
                            return Err(Error::invalid_params()
                                .data("unexpected ACP version on v2 connection"));
                        }
                        if response.capabilities.session.is_none() {
                            return Err(Error::invalid_params()
                                .data("ACP v2 agent does not advertise sessions"));
                        }
                        let caps = DriverCaps {
                            structured_events: true,
                            ..DriverCaps::default()
                        };
                        let stdio_mcp = response
                            .capabilities
                            .session
                            .and_then(|session| session.mcp)
                            .is_some_and(|mcp| mcp.stdio.is_some());
                        ready
                            .send((AcpConnection::V2(connection), caps, stdio_mcp))
                            .await
                            .map_err(Error::into_internal_error)
                    })
            });
        let mut task = ConnectionTask(tokio::spawn(connector.connect_to(transport)));
        let (connection, caps, stdio_mcp) = tokio::time::timeout(INITIALIZE_TIMEOUT, async {
            tokio::select! {
                biased;
                Some(initialized) = initialized.recv() => Ok(initialized),
                outcome = &mut task.0 => {
                    let failure = match outcome {
                        Ok(Ok(())) => "ACP transport closed during initialization".into(),
                        Ok(Err(error)) => error.to_string(),
                        Err(error) => error.to_string(),
                    };
                    Err(DriverError::Failed(failure))
                }
            }
        })
        .await
        .map_err(|_| DriverError::Failed("ACP initialization timed out".into()))??;
        Ok(AcpPeer {
            connection,
            caps,
            stdio_mcp,
            updates,
            task,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::Builder;
    use octoii_core::proc_kernel::{
        DispatchId, NoticeKind, RunId, TranscriptContent, TranscriptPosition, TranscriptProjection,
    };
    use std::sync::{Arc, Mutex};

    fn account() -> DriverAdmission {
        DriverAdmission {
            account_authorized: true,
            ..DriverAdmission::default()
        }
    }

    #[tokio::test]
    async fn negotiates_v2_and_exposes_only_implemented_capabilities() {
        let peer = AcpDriver::connect(|| {
            Agent
                .v2()
                .on_receive_request(
                    async |request: v2::schema::InitializeRequest, responder, _| {
                        assert_eq!(request.protocol_version, ProtocolVersion::V2);
                        responder.respond(
                            v2::schema::InitializeResponse::new(
                                ProtocolVersion::V2,
                                v2::schema::Implementation::new("test-agent", "1"),
                            )
                            .capabilities(
                                v2::schema::AgentCapabilities::new()
                                    .session(v2::schema::SessionCapabilities::new()),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async |_: v2::schema::NewSessionRequest, responder, _| {
                        responder.respond(v2::schema::NewSessionResponse::new("session-v2"))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async |prompt: v2::schema::PromptRequest,
                           responder,
                           connection: v2::ConnectionTo<Client>| {
                        assert_eq!(prompt.session_id, "session-v2".into());
                        use v2::schema as s;
                        let updates = [
                            s::SessionUpdate::UserMessage(s::UserMessage::new("accepted-message")),
                            s::SessionUpdate::StateUpdate(s::StateUpdate::Running(
                                s::RunningStateUpdate::new(),
                            )),
                            s::SessionUpdate::AgentMessageChunk(s::ContentChunk::new(
                                "hello ".into(),
                                "answer",
                            )),
                            s::SessionUpdate::AgentMessageChunk(s::ContentChunk::new(
                                "world".into(),
                                "answer",
                            )),
                            s::SessionUpdate::StateUpdate(s::StateUpdate::Idle(
                                s::IdleStateUpdate::new().stop_reason(s::StopReason::EndTurn),
                            )),
                        ];
                        responder.respond(s::PromptResponse::new("accepted-message"))?;
                        for update in updates {
                            connection.send_notification_to(
                                Client,
                                s::UpdateSessionNotification::new(
                                    prompt.session_id.clone(),
                                    update,
                                ),
                            )?;
                        }
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
        })
        .await
        .unwrap();
        assert_eq!(peer.protocol_version(), ProtocolVersion::V2);
        assert_eq!(
            peer.caps(),
            DriverCaps {
                structured_events: true,
                ..DriverCaps::default()
            }
        );
        let mut session = peer
            .open_session("/".into(), account(), DriverRequirements::default())
            .await
            .unwrap();
        assert_transcript(&mut session).await;
    }

    #[tokio::test]
    async fn v1_agent_gets_a_typed_v1_connection() {
        let peer = AcpDriver::connect(|| {
            Agent
                .v1()
                .on_receive_request(
                    async |request: v1::schema::InitializeRequest, responder, _| {
                        assert_eq!(request.protocol_version, ProtocolVersion::V1);
                        responder.respond(v1::schema::InitializeResponse::new(ProtocolVersion::V1))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async |_: v1::schema::NewSessionRequest, responder, _| {
                        responder.respond(v1::schema::NewSessionResponse::new("session-v1"))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async |prompt: v1::schema::PromptRequest,
                           responder,
                           connection: v1::ConnectionTo<Client>| {
                        assert_eq!(prompt.session_id, v1::schema::SessionId::new("session-v1"));
                        use v1::schema as s;
                        for text in ["hello ", "world"] {
                            let chunk = s::SessionUpdate::AgentMessageChunk(s::ContentChunk::new(
                                s::ContentBlock::Text(s::TextContent::new(text)),
                            ));
                            connection.send_notification_to(
                                Client,
                                s::SessionNotification::new(prompt.session_id.clone(), chunk),
                            )?;
                        }
                        responder.respond(s::PromptResponse::new(s::StopReason::EndTurn))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
        })
        .await
        .unwrap();
        assert_eq!(peer.protocol_version(), ProtocolVersion::V1);
        assert!(peer.caps().structured_events);
        assert!(!peer.caps().blocks_native_subagents);
        let mut session = peer
            .open_session("/".into(), account(), DriverRequirements::default())
            .await
            .unwrap();
        assert_transcript(&mut session).await;
    }

    async fn assert_transcript(session: &mut AcpSession) {
        let mut projected = TranscriptProjection::default();
        let mut deltas = Vec::new();
        let transcript = tokio::time::timeout(
            Duration::from_secs(3),
            session.run_transcript(
                RunId("run".into()),
                Some(DispatchId([3; 16])),
                "test".into(),
                |delta| {
                    projected.apply_live(delta.clone());
                    deltas.push(delta);
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(transcript.status, NoticeKind::Completed);
        assert_eq!(transcript.items.len(), 2);
        assert_eq!(transcript.items[0].dispatch_id, Some(DispatchId([3; 16])));
        assert!(
            matches!(&transcript.items[0].content, TranscriptContent::Message { markdown, .. } if markdown == "hello world")
        );
        for (item_offset, item) in transcript.items.iter().cloned().enumerate() {
            projected.apply_committed(
                TranscriptPosition {
                    source_seq: 1,
                    item_offset,
                },
                item,
            );
        }
        for delta in deltas {
            projected.apply_live(delta);
        }
        assert_eq!(projected.into_items().collect::<Vec<_>>(), transcript.items);
    }

    #[tokio::test]
    async fn unknown_protocol_is_rejected_without_retrying_v1() {
        let offers = Arc::new(Mutex::new(Vec::new()));
        let received = offers.clone();
        let outcome = AcpDriver::connect(move || {
            let received = received.clone();
            Builder::new(Agent).on_receive_request(
                async move |request: v2::schema::InitializeRequest, responder, _| {
                    received.lock().unwrap().push(request.protocol_version);
                    responder.respond(v2::schema::InitializeResponse::new(
                        serde_json::from_str("3").unwrap(),
                        v2::schema::Implementation::new("test-agent", "1"),
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            )
        })
        .await;
        assert!(matches!(outcome, Err(DriverError::Failed(_))));
        assert_eq!(*offers.lock().unwrap(), [ProtocolVersion::V2]);
    }
}
