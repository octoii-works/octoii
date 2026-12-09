//! Unix transport for the resident daemon.

use std::{io, path::PathBuf, time::Duration};

use octoii_core::{
    AccessMode, DispatchId, ProcInstance, ProcTarget, PtySize, SendReceipt, SessionId,
    TerminalActivityFrame, TerminalAttachment, TerminalFrame, TerminalKey, TerminalRole, WorkMode,
    WorkspaceId, WorkspaceRegistration,
};
use octoii_protocol::{
    attachments::ComposerAttachment,
    config_rpc::{ConfigEvent, ConfigRequest, ConfigSnapshot},
    interaction::InteractionReply,
    overview::OverviewEvent,
    rpc::{
        EntryFrame, RpcCall, RpcCredential, RpcError, RpcFrame, RpcReply, RpcRequest,
        SessionHealthChanged, SessionHealthView, SidecarOperation, SidecarPayload, SidecarTarget,
    },
    settings::{ModelInfo, ModelSelection},
    synced_home::{SyncedHomeReply, SyncedHomeRequest},
    syscall::{Syscall, SyscallReply},
    terminal::TerminalHistory,
};
use tokio::{net::UnixStream, sync::watch, time::timeout};

use crate::transport::{read_frame, write_frame};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, thiserror::Error)]
pub enum RpcClientError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Remote(Box<RpcError>),
    #[error("unexpected response from the Agent-OS daemon")]
    InvalidReply,
    #[error("timed out opening the Agent-OS daemon connection")]
    Timeout,
}

fn reply(frame: RpcFrame) -> Result<RpcReply, RpcClientError> {
    match frame {
        RpcFrame::Reply(reply) => (*reply).map_err(|error| RpcClientError::Remote(Box::new(error))),
        _ => Err(RpcClientError::InvalidReply),
    }
}

fn syscall_result(frame: RpcFrame) -> Result<SyscallReply, RpcClientError> {
    match reply(frame)? {
        RpcReply::Syscall(reply) => Ok(*reply),
        _ => Err(RpcClientError::InvalidReply),
    }
}

#[derive(Clone)]
pub struct OctoiiClient {
    socket: PathBuf,
    credential: RpcCredential,
}

impl OctoiiClient {
    pub fn new(socket: PathBuf, credential: RpcCredential) -> Self {
        Self { socket, credential }
    }

    async fn connect(&self, call: RpcCall) -> Result<UnixStream, RpcClientError> {
        timeout(CONNECT_TIMEOUT, async {
            let mut stream = UnixStream::connect(&self.socket).await?;
            write_frame(&mut stream, &RpcRequest::new(self.credential.clone(), call)).await?;
            Ok(stream)
        })
        .await
        .map_err(|_| RpcClientError::Timeout)?
    }

    pub async fn call_syscall(&self, syscall: Syscall) -> Result<SyscallReply, RpcClientError> {
        // Operations such as Wait define their own duration after admission.
        let mut stream = self.connect(RpcCall::Syscall(Box::new(syscall))).await?;
        syscall_result(read_frame(&mut stream).await?)
    }

    async fn bounded_syscall(&self, syscall: Syscall) -> Result<SyscallReply, RpcClientError> {
        let (frame, _) = self.exchange(RpcCall::Syscall(Box::new(syscall))).await?;
        syscall_result(frame)
    }

    async fn exchange(&self, call: RpcCall) -> Result<(RpcFrame, UnixStream), RpcClientError> {
        timeout(REQUEST_TIMEOUT, async {
            let mut stream = self.connect(call).await?;
            let frame = read_frame(&mut stream).await?;
            Ok((frame, stream))
        })
        .await
        .map_err(|_| RpcClientError::Timeout)?
    }

    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceRegistration>, RpcClientError> {
        match self.bounded_syscall(Syscall::WorkspaceList).await? {
            SyscallReply::Workspaces(workspaces) => Ok(workspaces),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn observe_overview(&self) -> Result<OverviewFeed, RpcClientError> {
        let (frame, stream) = self.exchange(RpcCall::ObserveOverview).await?;
        if !matches!(syscall_result(frame)?, SyscallReply::Ack) {
            return Err(RpcClientError::InvalidReply);
        }
        Ok(OverviewFeed {
            stream,
            initialized: false,
        })
    }

    pub async fn synced_home(
        &self,
        request: SyncedHomeRequest,
    ) -> Result<SyncedHomeReply, RpcClientError> {
        match self.bounded_syscall(Syscall::SyncedHome(request)).await? {
            SyscallReply::SyncedHome(reply) => Ok(reply),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn respond_interaction(
        &self,
        request_id: String,
        response: InteractionReply,
    ) -> Result<(), RpcClientError> {
        self.acknowledge(Syscall::RespondInteraction {
            request_id,
            response,
        })
        .await
    }

    pub async fn config(&self, request: ConfigRequest) -> Result<ConfigSnapshot, RpcClientError> {
        let workspace = request.workspace();
        match self.bounded_syscall(Syscall::Config(request)).await? {
            SyscallReply::Config(snapshot) if snapshot.is_for(workspace) => Ok(*snapshot),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn tool(
        &self,
        request: octoii_protocol::tools::ToolRequest,
    ) -> Result<octoii_protocol::tools::ToolResponse, RpcClientError> {
        match self.call_syscall(Syscall::Tool(request)).await? {
            SyscallReply::Tool(response) => Ok(response),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn sidecar_control(
        &self,
        target: SidecarTarget,
        operation: SidecarOperation,
        params: SidecarPayload,
    ) -> Result<(SidecarPayload, Option<SidecarEventFeed>), RpcClientError> {
        let (frame, stream) = self
            .exchange(RpcCall::SidecarControl {
                target,
                operation,
                params,
            })
            .await?;
        match reply(frame)? {
            RpcReply::SidecarControl(result) => Ok((
                result,
                operation.streams().then_some(SidecarEventFeed { stream }),
            )),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn observe_config_events(
        &self,
        workspace: Option<WorkspaceId>,
    ) -> Result<ConfigFeed, RpcClientError> {
        let (frame, stream) = self
            .exchange(RpcCall::ObserveConfigEvents { workspace })
            .await?;
        match syscall_result(frame)? {
            SyscallReply::Ack => Ok(ConfigFeed { stream, workspace }),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn send(
        &self,
        target: ProcInstance,
        text: String,
    ) -> Result<SendReceipt, RpcClientError> {
        match self
            .bounded_syscall(Syscall::Send {
                target: ProcTarget::Exact(target),
                text,
                artifacts: Vec::new(),
                fresh: false,
                wait: false,
            })
            .await?
        {
            SyscallReply::Sent(receipt) => Ok(receipt),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn cancel_turn(
        &self,
        target: ProcInstance,
        dispatch: DispatchId,
    ) -> Result<(), RpcClientError> {
        self.acknowledge(Syscall::CancelTurn { target, dispatch })
            .await
    }

    pub async fn send_with_attachments(
        &self,
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> Result<SendReceipt, RpcClientError> {
        if attachments.is_empty() {
            return self.send(target, text).await;
        }
        match self
            .bounded_syscall(Syscall::SendAttachments {
                target,
                text,
                attachments,
            })
            .await?
        {
            SyscallReply::Sent(receipt) => Ok(receipt),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn configure(
        &self,
        target: ProcInstance,
        work_mode: WorkMode,
        access_mode: AccessMode,
    ) -> Result<(), RpcClientError> {
        self.acknowledge(Syscall::ConfigureExact {
            target,
            work_mode,
            access_mode,
        })
        .await
    }

    pub async fn model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> Result<Option<ModelInfo>, RpcClientError> {
        let call = match selection {
            Some(selection) => Syscall::SelectModel { target, selection },
            None => Syscall::InspectModel { target },
        };
        match self.bounded_syscall(call).await? {
            SyscallReply::Model(model) => Ok(model.map(|model| *model)),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn terminal_history(
        &self,
        session: SessionId,
        target: ProcInstance,
        before_line: u64,
        limit: u16,
    ) -> Result<TerminalHistory, RpcClientError> {
        match self
            .bounded_syscall(Syscall::TerminalHistory {
                session,
                target,
                before_line,
                limit,
            })
            .await?
        {
            SyscallReply::TerminalHistory(history) => Ok(history),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn observe_terminal(
        &self,
        target: ProcTarget,
        role: TerminalRole,
    ) -> Result<TerminalFeed, RpcClientError> {
        let expected = match &target {
            ProcTarget::Exact(instance) => Some(*instance),
            ProcTarget::Ref(_) => None,
        };
        let (frame, stream) = self
            .exchange(RpcCall::ObserveTerminal { target, role })
            .await?;
        match syscall_result(frame)? {
            SyscallReply::Attached(attachment)
                if expected.is_none_or(|expected| attachment.target == expected)
                    && (role == TerminalRole::Controller || attachment.owner_epoch.is_none())
                    && attachment.size.is_valid() =>
            {
                let (open, lifetime) = watch::channel(());
                Ok(TerminalFeed {
                    stream: Some(stream),
                    client: self.clone(),
                    attachment,
                    open: Some(open),
                    lifetime,
                })
            }
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    /// Explicit input to the authenticated terminal seat established by an
    /// active feed. The resident checks the attachment coordinates and epoch.
    pub async fn terminal_keys(
        &self,
        attachment: &TerminalAttachment,
        keys: Vec<TerminalKey>,
    ) -> Result<SendReceipt, RpcClientError> {
        let owner_epoch = owner_epoch(attachment)?;
        let syscall = Syscall::Keys {
            target: attachment.target,
            session: attachment.session,
            attachment_id: attachment.attachment_id,
            attachment_gen: attachment.attachment_gen,
            owner_epoch,
            keys,
        };
        match self.bounded_syscall(syscall).await? {
            SyscallReply::Sent(receipt) => Ok(receipt),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn resize_terminal(
        &self,
        attachment: &TerminalAttachment,
        size: PtySize,
    ) -> Result<(), RpcClientError> {
        let owner_epoch = owner_epoch(attachment)?;
        self.acknowledge(Syscall::Resize {
            target: attachment.target,
            session: attachment.session,
            attachment_id: attachment.attachment_id,
            attachment_gen: attachment.attachment_gen,
            owner_epoch,
            size,
        })
        .await
    }

    async fn acknowledge(&self, syscall: Syscall) -> Result<(), RpcClientError> {
        match self.bounded_syscall(syscall).await? {
            SyscallReply::Ack => Ok(()),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    /// Subscribe to terminal metadata and notifications without claiming input ownership.
    pub async fn observe_terminal_activity(&self) -> Result<TerminalActivityFeed, RpcClientError> {
        let (frame, stream) = self.exchange(RpcCall::ObserveTerminalActivity).await?;
        match syscall_result(frame)? {
            SyscallReply::Ack => Ok(TerminalActivityFeed { stream }),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    /// Observe the current write health and subsequent changes for one Session.
    pub async fn observe_session_health(
        &self,
        session: SessionId,
    ) -> Result<SessionHealthFeed, RpcClientError> {
        let (frame, stream) = self
            .exchange(RpcCall::ObserveSessionHealth { session })
            .await?;
        match syscall_result(frame)? {
            SyscallReply::Ack => Ok(SessionHealthFeed { stream, session }),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    /// Request a normal lease acquisition as an authenticated human operator.
    pub async fn recover_session_writer(
        &self,
        session: SessionId,
    ) -> Result<SessionHealthView, RpcClientError> {
        let (frame, _) = self
            .exchange(RpcCall::RecoverSessionWriter { session })
            .await?;
        match reply(frame)? {
            RpcReply::SessionHealth(changed) if changed.session == session => Ok(changed.health),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn observe_entries(
        &self,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<EntryFeed, RpcClientError> {
        self.entry_feed(RpcCall::ObserveEntries { target, after })
            .await
    }

    async fn entry_feed(&self, call: RpcCall) -> Result<EntryFeed, RpcClientError> {
        let (frame, stream) = self.exchange(call).await?;
        match syscall_result(frame)? {
            SyscallReply::Ack => Ok(EntryFeed { stream }),
            _ => Err(RpcClientError::InvalidReply),
        }
    }
}

fn owner_epoch(attachment: &TerminalAttachment) -> Result<u64, RpcClientError> {
    attachment.owner_epoch.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "terminal attachment does not own input",
        )
        .into()
    })
}

/// This authenticated connection owns a terminal attachment. Dropping it
/// releases the attachment while the Proc retains its own lifetime.
pub struct TerminalFeed {
    stream: Option<UnixStream>,
    client: OctoiiClient,
    pub attachment: TerminalAttachment,
    open: Option<watch::Sender<()>>,
    lifetime: watch::Receiver<()>,
}

impl TerminalFeed {
    /// The subscription closes on EOF, a framing failure, or feed drop.
    pub fn lifetime(&self) -> watch::Receiver<()> {
        self.lifetime.clone()
    }

    pub async fn next_frame(&mut self) -> Result<Option<TerminalFrame>, RpcClientError> {
        let Some(stream) = self.stream.as_mut() else {
            return Ok(None);
        };
        let frame = read_feed(stream, |frame| match frame {
            RpcFrame::Terminal(frame) => Some(frame),
            _ => None,
        })
        .await;
        if !matches!(frame, Ok(Some(_))) {
            self.stream.take();
            self.open.take();
        }
        frame
    }

    pub async fn send_keys(&self, keys: Vec<TerminalKey>) -> Result<SendReceipt, RpcClientError> {
        self.ensure_connected()?;
        self.client.terminal_keys(&self.attachment, keys).await
    }

    pub async fn resize(&self, size: PtySize) -> Result<(), RpcClientError> {
        self.ensure_connected()?;
        self.client.resize_terminal(&self.attachment, size).await
    }

    pub async fn set_owner(&mut self) -> Result<u64, RpcClientError> {
        self.ensure_connected()?;
        let reply = self
            .client
            .bounded_syscall(Syscall::SetOwner {
                target: self.attachment.target,
                session: self.attachment.session,
                attachment_id: self.attachment.attachment_id,
                attachment_gen: self.attachment.attachment_gen,
            })
            .await?;
        let SyscallReply::OwnerEpoch(epoch) = reply else {
            return Err(RpcClientError::InvalidReply);
        };
        self.attachment.owner_epoch = Some(epoch);
        Ok(epoch)
    }

    fn ensure_connected(&self) -> Result<(), RpcClientError> {
        self.stream.as_ref().map(|_| ()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "terminal attachment is closed").into()
        })
    }
}

pub struct TerminalActivityFeed {
    stream: UnixStream,
}

impl TerminalActivityFeed {
    pub async fn next_frame(&mut self) -> Result<Option<TerminalActivityFrame>, RpcClientError> {
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::TerminalActivity(frame) => Some(*frame),
            _ => None,
        })
        .await
    }
}

pub struct SessionHealthFeed {
    stream: UnixStream,
    session: SessionId,
}

impl SessionHealthFeed {
    pub async fn next_frame(&mut self) -> Result<Option<SessionHealthChanged>, RpcClientError> {
        let session = self.session;
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::SessionHealthChanged(changed) if changed.session == session => Some(changed),
            _ => None,
        })
        .await
    }
}

/// Starts with a snapshot. Reopen the feed on `ResyncRequired`.
pub struct OverviewFeed {
    stream: UnixStream,
    initialized: bool,
}

impl OverviewFeed {
    pub async fn next_frame(&mut self) -> Result<Option<OverviewEvent>, RpcClientError> {
        let next = read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::Overview(event) => Some(*event),
            _ => None,
        })
        .await?;
        match &next {
            Some(OverviewEvent::Snapshot(_)) if !self.initialized => self.initialized = true,
            Some(OverviewEvent::Snapshot(_)) => return Err(RpcClientError::InvalidReply),
            _ if !self.initialized => return Err(RpcClientError::InvalidReply),
            _ => {}
        }
        Ok(next)
    }
}

pub struct EntryFeed {
    stream: UnixStream,
}

pub struct SidecarEventFeed {
    stream: UnixStream,
}

impl SidecarEventFeed {
    pub async fn next_frame(&mut self) -> Result<Option<String>, RpcClientError> {
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::SidecarEvent(event) => Some(event),
            _ => None,
        })
        .await
    }
}

pub struct ConfigFeed {
    stream: UnixStream,
    workspace: Option<WorkspaceId>,
}

impl ConfigFeed {
    pub async fn next_frame(&mut self) -> Result<Option<ConfigEvent>, RpcClientError> {
        let workspace = self.workspace;
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::Config(event) if event.is_for(workspace) => Some(*event),
            _ => None,
        })
        .await
    }
}

impl EntryFeed {
    pub async fn next_frame(&mut self) -> Result<Option<EntryFrame>, RpcClientError> {
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::Entry(frame) => Some(*frame),
            _ => None,
        })
        .await
    }
}

async fn read_feed<T>(
    stream: &mut UnixStream,
    extract: impl FnOnce(RpcFrame) -> Option<T>,
) -> Result<Option<T>, RpcClientError> {
    match read_frame(stream).await {
        Ok(frame @ RpcFrame::Reply(_)) => {
            reply(frame)?;
            Err(RpcClientError::InvalidReply)
        }
        Ok(frame) => extract(frame).map(Some).ok_or(RpcClientError::InvalidReply),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{ProcId, TerminalAttachmentId};

    #[tokio::test]
    async fn overview_rejects_an_incremental_frame_before_the_snapshot() {
        let (stream, mut resident) = UnixStream::pair().unwrap();
        let mut feed = OverviewFeed {
            stream,
            initialized: false,
        };
        write_frame(
            &mut resident,
            &RpcFrame::Overview(Box::new(OverviewEvent::ResyncRequired)),
        )
        .await
        .unwrap();
        assert!(matches!(
            feed.next_frame().await,
            Err(RpcClientError::InvalidReply)
        ));
    }

    #[tokio::test]
    async fn terminal_attachment_lifetime_closes_with_the_authenticated_stream() {
        let (socket, mut resident) = UnixStream::pair().unwrap();
        let (open, lifetime) = watch::channel(());
        let mut feed = TerminalFeed {
            stream: Some(socket),
            client: OctoiiClient::new(PathBuf::from("unused"), RpcCredential::Host([1; 32])),
            attachment: TerminalAttachment {
                target: ProcInstance {
                    proc_id: ProcId([2; 16]),
                    instance_gen: 3,
                },
                session: SessionId([4; 16]),
                attachment_id: TerminalAttachmentId(5),
                attachment_gen: 6,
                owner_epoch: Some(7),
                size: PtySize::default(),
                stream_offset: 0,
                ansi: Vec::new(),
            },
            open: Some(open),
            lifetime,
        };
        let mut life = feed.lifetime();
        let frame = TerminalFrame::Data {
            stream_offset: 0,
            bytes: b"hello".to_vec(),
        };
        write_frame(&mut resident, &RpcFrame::Terminal(frame.clone()))
            .await
            .unwrap();
        assert_eq!(feed.next_frame().await.unwrap(), Some(frame));
        assert!(life.has_changed().is_ok());
        drop(resident);
        assert_eq!(feed.next_frame().await.unwrap(), None);
        assert!(life.changed().await.is_err());
        assert!(matches!(feed.send_keys(vec![TerminalKey::Enter]).await,
            Err(RpcClientError::Io(error)) if error.kind() == io::ErrorKind::BrokenPipe));
    }
}
