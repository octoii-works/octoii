//! Unix transport for the resident daemon.

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use octoii_core::{
    AccessMode, BlockRef, DispatchId, ProcInstance, SendReceipt, SessionId, TerminalActivityFrame,
    TerminalAttachment, TerminalFrame, TerminalKey, WorkMode,
};
use octoii_protocol::{
    attachments::ComposerAttachment,
    browser::BrowserCitation,
    config::{ConfigEvent, ConfigSnapshot},
    rpc::{
        EntryFrame, RpcCall, RpcCredential, RpcError, RpcFrame, RpcReply, RpcRequest, SOCKET_NAME,
        SessionHealthChanged, SessionHealthView,
    },
    settings::{ModelInfo, ModelSelection},
    syscall::{Syscall, SyscallReply},
    window::{
        AnchoredDraft, BlockPlacement, BlockTarget, PaneRef, TerminalControl, TerminalHistory,
        TerminalInput, TerminalTarget, WindowAction, WindowCredential, WindowRequest,
        WindowResponse, WindowResult,
    },
};
use tokio::{net::UnixStream, time::timeout};

use octoii_wire::framing::{read_frame, write_frame};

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

fn window_result(frame: RpcFrame) -> Result<WindowResult, RpcClientError> {
    match reply(frame)? {
        RpcReply::Window(reply) => Ok(reply),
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

    pub fn window(directory: &Path, credential: &WindowCredential) -> Self {
        Self::new(
            directory.join(SOCKET_NAME),
            RpcCredential::Window(*credential.bytes()),
        )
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
        let mut stream = self.connect(RpcCall::Syscall(syscall)).await?;
        syscall_result(read_frame(&mut stream).await?)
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

    pub async fn window_action(
        &self,
        action: WindowAction,
    ) -> Result<WindowResult, RpcClientError> {
        window_result(self.exchange(RpcCall::WindowAction(action)).await?.0)
    }

    pub async fn issue_window_ticket(&self) -> Result<WindowCredential, RpcClientError> {
        let (frame, _) = self.exchange(RpcCall::WindowIssueTicket).await?;
        match reply(frame)? {
            RpcReply::WindowTicket(ticket) => Ok(WindowCredential::new(ticket)),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_send(
        &self,
        target: ProcInstance,
        text: String,
    ) -> Result<SendReceipt, RpcClientError> {
        let (frame, _) = self.exchange(RpcCall::WindowSend { target, text }).await?;
        match syscall_result(frame)? {
            SyscallReply::Sent(receipt) => Ok(receipt),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_cancel_turn(
        &self,
        target: ProcInstance,
        dispatch: DispatchId,
    ) -> Result<(), RpcClientError> {
        let (frame, _) = self
            .exchange(RpcCall::WindowCancelTurn { target, dispatch })
            .await?;
        match syscall_result(frame)? {
            SyscallReply::Ack => Ok(()),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_send_with_attachments(
        &self,
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> Result<SendReceipt, RpcClientError> {
        if attachments.is_empty() {
            return self.window_send(target, text).await;
        }
        let (frame, _) = self
            .exchange(RpcCall::WindowSendAttachments {
                target,
                text,
                attachments,
            })
            .await?;
        match syscall_result(frame)? {
            SyscallReply::Sent(receipt) => Ok(receipt),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_configure(
        &self,
        target: ProcInstance,
        work_mode: WorkMode,
        access_mode: AccessMode,
    ) -> Result<(), RpcClientError> {
        let (frame, _) = self
            .exchange(RpcCall::WindowConfigure {
                target,
                work_mode,
                access_mode,
            })
            .await?;
        match syscall_result(frame)? {
            SyscallReply::Ack => Ok(()),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn window_model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> Result<Option<ModelInfo>, RpcClientError> {
        let call = match selection {
            Some(selection) => RpcCall::WindowSelectModel { target, selection },
            None => RpcCall::WindowInspectModel { target },
        };
        match window_result(self.exchange(call).await?.0)? {
            WindowResult::Model(model) => Ok(model.map(|model| *model)),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn attach_window(&self) -> Result<(WindowChannel, WindowCredential), RpcClientError> {
        let RpcCredential::Window(ticket) = self.credential else {
            return Err(RpcClientError::Remote(Box::new(RpcError::Unauthorized)));
        };
        let (frame, stream) = self.exchange(RpcCall::WindowAttach { ticket }).await?;
        match frame {
            RpcFrame::WindowAttached { draft_token } => {
                Ok((WindowChannel { stream }, WindowCredential::new(draft_token)))
            }
            other => Err(reply(other).err().unwrap_or(RpcClientError::InvalidReply)),
        }
    }

    pub async fn send_draft(&self, draft: AnchoredDraft) -> Result<(), RpcClientError> {
        match window_result(self.exchange(RpcCall::WindowSendDraft { draft }).await?.0)? {
            WindowResult::Ack => Ok(()),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn cite_browser(
        &self,
        pane: PaneRef,
        target: ProcInstance,
        citation: BrowserCitation,
    ) -> Result<AnchoredDraft, RpcClientError> {
        match window_result(
            self.exchange(RpcCall::WindowBrowserCite {
                pane,
                target,
                citation: Box::new(citation),
            })
            .await?
            .0,
        )? {
            WindowResult::BrowserDraft(draft) => Ok(*draft),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn open_block(
        &self,
        session: SessionId,
        target: BlockTarget,
        place: BlockPlacement,
    ) -> Result<BlockRef, RpcClientError> {
        match window_result(
            self.exchange(RpcCall::WindowOpenBlock {
                session,
                target,
                place,
            })
            .await?
            .0,
        )? {
            WindowResult::Opened(block) => Ok(block),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn terminal_history(
        &self,
        pane: PaneRef,
        before_line: u64,
        limit: u16,
    ) -> Result<TerminalHistory, RpcClientError> {
        match window_result(
            self.exchange(RpcCall::WindowTerminalHistory {
                pane,
                before_line,
                limit,
            })
            .await?
            .0,
        )? {
            WindowResult::History(history) => Ok(history),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn observe_terminal(
        &self,
        target: TerminalTarget,
    ) -> Result<TerminalFeed, RpcClientError> {
        let owner = match &target {
            TerminalTarget::Pane(pane) => Some(pane.owner),
            TerminalTarget::Proc { .. } => None,
        };
        let (frame, stream) = self.exchange(RpcCall::ObserveTerminal { target }).await?;
        match syscall_result(frame)? {
            SyscallReply::Attached(attachment)
                if owner.is_none_or(|owner| {
                    attachment.target == owner && attachment.owner_epoch.is_none()
                }) =>
            {
                Ok(TerminalFeed { stream, attachment })
            }
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    /// Subscribes the authenticated window to terminal hints and notifications.
    /// The subscription neither opens a PTY viewer nor grants control.
    pub async fn observe_terminal_activity(&self) -> Result<TerminalActivityFeed, RpcClientError> {
        let (frame, stream) = self
            .exchange(RpcCall::WindowObserveTerminalActivity)
            .await?;
        match syscall_result(frame)? {
            SyscallReply::Ack => Ok(TerminalActivityFeed { stream }),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn approved_config(&self) -> Result<ConfigSnapshot, RpcClientError> {
        let (frame, _) = self.exchange(RpcCall::GetApprovedConfig).await?;
        match reply(frame)? {
            RpcReply::ApprovedConfig(snapshot) => Ok(*snapshot),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    /// Opens an authenticated feed whose first event is the current snapshot.
    pub async fn observe_config_events(&self) -> Result<ConfigFeed, RpcClientError> {
        let (frame, stream) = self.exchange(RpcCall::ObserveConfigEvents).await?;
        match syscall_result(frame)? {
            SyscallReply::Ack => Ok(ConfigFeed { stream }),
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

    pub async fn observe_window_entries(
        &self,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<EntryFeed, RpcClientError> {
        self.entry_feed(RpcCall::WindowObserveEntries { target, after })
            .await
    }

    async fn entry_feed(&self, call: RpcCall) -> Result<EntryFeed, RpcClientError> {
        let (frame, stream) = self.exchange(call).await?;
        match syscall_result(frame)? {
            SyscallReply::Ack => Ok(EntryFeed { stream }),
            _ => Err(RpcClientError::InvalidReply),
        }
    }

    pub async fn control_terminal(
        &self,
        pane: PaneRef,
    ) -> Result<TerminalController, RpcClientError> {
        let expected = (pane.block, pane.owner);
        let (frame, stream) = self
            .exchange(RpcCall::WindowControlTerminal { pane })
            .await?;
        match window_result(frame)? {
            WindowResult::TerminalControl(control)
                if (control.block, control.target) == expected =>
            {
                Ok(TerminalController {
                    stream,
                    control,
                    credential: self.credential.clone(),
                })
            }
            _ => Err(RpcClientError::InvalidReply),
        }
    }
}

/// Dropping this connection detaches the viewer. It never owns the process.
pub struct TerminalFeed {
    stream: UnixStream,
    pub attachment: TerminalAttachment,
}

impl TerminalFeed {
    pub async fn next_frame(&mut self) -> Result<Option<TerminalFrame>, RpcClientError> {
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::Terminal(frame) => Some(frame),
            _ => None,
        })
        .await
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

pub struct ConfigFeed {
    stream: UnixStream,
}

impl ConfigFeed {
    pub async fn next(&mut self) -> Result<Option<ConfigEvent>, RpcClientError> {
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::Config(event) => Some(*event),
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

pub struct EntryFeed {
    stream: UnixStream,
}

impl EntryFeed {
    pub async fn next_frame(&mut self) -> Result<Option<EntryFrame>, RpcClientError> {
        read_feed(&mut self.stream, |frame| match frame {
            RpcFrame::Entry(frame) => Some(frame),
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

pub struct TerminalController {
    stream: UnixStream,
    control: TerminalControl,
    credential: RpcCredential,
}

impl TerminalController {
    /// The resident's exact binding for this terminal input stream.
    pub fn control(&self) -> TerminalControl {
        self.control
    }

    /// Cancelled input exchanges must close the controller with the socket.
    pub async fn send_keys(&mut self, keys: Vec<TerminalKey>) -> Result<(), RpcClientError> {
        timeout(REQUEST_TIMEOUT, async {
            write_frame(
                &mut self.stream,
                &RpcRequest::new(
                    self.credential.clone(),
                    RpcCall::WindowTerminalInput(TerminalInput {
                        control: self.control,
                        keys,
                    }),
                ),
            )
            .await?;
            match window_result(read_frame(&mut self.stream).await?)? {
                WindowResult::Ack => Ok(()),
                _ => Err(RpcClientError::InvalidReply),
            }
        })
        .await
        .map_err(|_| RpcClientError::Timeout)?
    }

    pub async fn closed(&mut self) -> Result<(), RpcClientError> {
        use tokio::io::AsyncReadExt;
        match self.stream.read(&mut [0]).await? {
            0 => Ok(()),
            _ => Err(RpcClientError::InvalidReply),
        }
    }
}

pub struct WindowChannel {
    stream: UnixStream,
}

impl WindowChannel {
    pub async fn next_request(&mut self) -> Result<WindowRequest, RpcClientError> {
        match read_frame(&mut self.stream).await? {
            RpcFrame::WindowRequest(message) => Ok(*message),
            frame => Err(reply(frame).err().unwrap_or(RpcClientError::InvalidReply)),
        }
    }

    pub async fn respond(&mut self, response: WindowResponse) -> Result<(), RpcClientError> {
        Ok(write_frame(
            &mut self.stream,
            &RpcFrame::WindowResponse(Box::new(response)),
        )
        .await?)
    }
}
