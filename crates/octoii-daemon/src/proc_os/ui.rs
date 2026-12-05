//! Daemon-side authorization and routing for the active native display.

use std::{
    cell::{Cell, RefCell},
    io,
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use octoii_client::{
    ipc::{read_frame, write_frame},
    ui_os::{
        DisplayCommand, DisplayReply, DisplayRequest, DisplayResponse, DisplayStatus, PROTOCOL,
        PaneRef, SOCKET_NAME, TerminalControl, TerminalInput, UiCommand, UiError, UiFrame, UiReply,
        UiRequest,
    },
};
use octoii_core::proc_kernel::{
    CallerPrincipal, Operation, SendReceipt, SessionId, Syscall, SyscallReply,
};
use octoii_term::TermState;
use subtle::ConstantTimeEq;
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, timeout},
};

use super::{
    files,
    runtime::{ActiveTerminal, Runtime, ui_error},
    ui_output,
};
use crate::ipc::LocalListener;

const DEADLINE: Duration = Duration::from_secs(4);
const TICKET_TTL: Duration = Duration::from_secs(12);
const MAX_CONNECTIONS: usize = 32;
const DISPLAY_REQUESTS: usize = 16;

type Result<T> = std::result::Result<T, UiError>;

pub(super) struct UiServer {
    listener: LocalListener,
    service: Rc<Service>,
}

struct Service {
    runtime: Rc<Runtime>,
    exports: ui_output::ExportRoot,
    ticket: RefCell<Option<Ticket>>,
    display: RefCell<Option<Peer>>,
}

struct Ticket {
    key: [u8; 32],
    expires: Instant,
}

struct Peer {
    draft_token: [u8; 32],
    requests: mpsc::Sender<Call>,
    active: watch::Sender<()>,
    follow: Rc<Cell<Option<bool>>>,
}

struct Call {
    command: DisplayCommand,
    result: oneshot::Sender<Result<DisplayReply>>,
}

impl UiServer {
    pub(super) async fn bind(profile: PathBuf, runtime: Rc<Runtime>) -> io::Result<Self> {
        let exports = profile.join("ui-shots");
        files::private_directory(&exports)?;
        let listener = LocalListener::bind(profile.join(SOCKET_NAME)).await?;
        Ok(Self {
            listener,
            service: Rc::new(Service {
                runtime,
                exports: ui_output::ExportRoot::open(exports)?,
                ticket: RefCell::new(None),
                display: RefCell::new(None),
            }),
        })
    }

    pub(super) async fn serve(self, mut stopping: watch::Receiver<()>) -> crate::Result<()> {
        let (close, closing) = watch::channel(());
        let mut peers = JoinSet::new();
        let follower = self.service.clone();
        let mut active = follower.runtime.active_terminal();
        let mut follow_closing = closing.clone();
        peers.spawn_local(async move {
            loop {
                tokio::select! {
                    _ = follow_closing.changed() => break,
                    changed = active.changed() => {
                        changed.map_err(io::Error::other)?;
                        let current = *active.borrow_and_update();
                        follower.follow(current).await;
                    }
                }
            }
            Ok(())
        });
        let result = loop {
            tokio::select! {
                _ = stopping.changed() => break Ok(()),
                incoming = self.listener.accept() => match incoming {
                    Ok(stream) if peers.len() < MAX_CONNECTIONS => {
                        peers.spawn_local(connection(stream, self.service.clone(), closing.clone()));
                    }
                    Ok(_) => (),
                    Err(error) => break Err(error),
                },
                Some(result) = peers.join_next() => log_peer(result),
            }
        };
        drop(close);
        drop(self);
        while let Some(result) = peers.join_next().await {
            log_peer(result);
        }
        result
    }
}

async fn connection(
    mut stream: UnixStream,
    service: Rc<Service>,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    let request: UiRequest = tokio::select! {
        _ = closing.changed() => return Ok(()),
        request = timeout(DEADLINE, read_frame(&mut stream)) => request??,
    };
    let protocol = match &request {
        UiRequest::Command { protocol, .. }
        | UiRequest::IssueDisplayTicket { protocol, .. }
        | UiRequest::AttachDisplay { protocol, .. }
        | UiRequest::SendDraft { protocol, .. }
        | UiRequest::OpenBlock { protocol, .. }
        | UiRequest::ObserveTerminal { protocol, .. }
        | UiRequest::ControlTerminal { protocol, .. }
        | UiRequest::ObserveTranscript { protocol, .. }
        | UiRequest::TerminalHistory { protocol, .. } => protocol,
    };
    if protocol != PROTOCOL {
        return send(
            &mut stream,
            &UiFrame::reply(Err(UiError::UnsupportedProtocol)),
        )
        .await;
    }
    let reply = match request {
        UiRequest::AttachDisplay { ticket, .. } => {
            return service.register(stream, ticket, closing).await;
        }
        UiRequest::Command {
            credential,
            command,
            ..
        } => {
            let result = match service.runtime.principal(credential).await {
                Ok(principal) => service.command(&principal, command).await,
                Err(error) => Err(ui_error(error)),
            };
            UiFrame::reply(result)
        }
        UiRequest::IssueDisplayTicket { credential, .. } => {
            match service.runtime.principal(credential).await {
                Ok(principal) if principal.is_human() => match service.issue() {
                    Ok(key) => UiFrame::Ticket(key),
                    Err(error) => UiFrame::reply(Err(error)),
                },
                _ => UiFrame::reply(Err(UiError::Unauthorized)),
            }
        }
        UiRequest::OpenBlock {
            display_token,
            session,
            target,
            place,
            ..
        } => {
            let result = if service.validate_display(&display_token) {
                service
                    .command(
                        &CallerPrincipal::human_root(),
                        UiCommand::Open {
                            session,
                            target,
                            place,
                            focus: Some(false),
                        },
                    )
                    .await
            } else {
                Err(UiError::Unauthorized)
            };
            UiFrame::reply(result)
        }
        UiRequest::ObserveTerminal {
            display_token,
            pane,
            ..
        } => {
            return service
                .observe_terminal(stream, display_token, pane, closing)
                .await;
        }
        UiRequest::ControlTerminal {
            display_token,
            pane,
            ..
        } => {
            return service
                .control_terminal(stream, display_token, pane, closing)
                .await;
        }
        UiRequest::ObserveTranscript {
            display_token,
            target,
            after,
            ..
        } => {
            return service
                .observe_transcript(stream, display_token, target, after, closing)
                .await;
        }
        UiRequest::TerminalHistory {
            display_token,
            pane,
            before_line,
            limit,
            ..
        } => {
            let result = if service.validate_display(&display_token) {
                service
                    .runtime
                    .terminal_history(&pane, before_line, limit)
                    .await
                    .map(UiReply::History)
            } else {
                Err(UiError::Unauthorized)
            };
            UiFrame::reply(result)
        }
        UiRequest::SendDraft {
            display_token,
            draft,
            ..
        } => {
            let authorized = service
                .display
                .borrow()
                .as_ref()
                .is_some_and(|display| bool::from(display.draft_token.ct_eq(&display_token)));
            let result = if authorized {
                service
                    .runtime
                    .send_anchored_draft(draft)
                    .await
                    .map(|()| UiReply::Ack)
            } else {
                Err(UiError::Unauthorized)
            };
            UiFrame::reply(result)
        }
    };
    send(&mut stream, &reply).await
}

impl Service {
    fn viewer_lifetime(&self, token: &[u8; 32]) -> Option<watch::Receiver<()>> {
        self.display
            .borrow()
            .as_ref()
            .filter(|peer| bool::from(peer.draft_token.ct_eq(token)))
            .map(|peer| peer.active.subscribe())
    }

    async fn observe_transcript(
        &self,
        mut stream: UnixStream,
        token: [u8; 32],
        target: octoii_core::proc_kernel::ProcInstance,
        after: Option<u64>,
        closing: watch::Receiver<()>,
    ) -> io::Result<()> {
        let Some(mut active) = self.viewer_lifetime(&token) else {
            return send(&mut stream, &UiFrame::reply(Err(UiError::Unauthorized))).await;
        };
        let tail = match self
            .runtime
            .open_transcript(&CallerPrincipal::human_root(), target, after)
            .await
        {
            Ok(tail) => tail,
            Err(error) => return send(&mut stream, &UiFrame::reply(Err(ui_error(error)))).await,
        };
        tokio::select! {
            biased;
            _ = active.changed() => Ok(()),
            result = async {
                send(&mut stream, &UiFrame::TranscriptStream).await?;
                super::transcript_socket::serve(&mut stream, &self.runtime, tail, closing).await
            } => result,
        }
    }

    async fn observe_terminal(
        &self,
        mut stream: UnixStream,
        token: [u8; 32],
        pane: PaneRef,
        closing: watch::Receiver<()>,
    ) -> io::Result<()> {
        let Some(mut active) = self.viewer_lifetime(&token) else {
            return send(&mut stream, &UiFrame::reply(Err(UiError::Unauthorized))).await;
        };
        let mut attached = match self.runtime.observe_pane(&pane).await {
            Ok(attached) => attached,
            Err(error) => return send(&mut stream, &UiFrame::reply(Err(error))).await,
        };
        let result = tokio::select! {
            biased;
            _ = active.changed() => Ok(()),
            result = async {
                send(&mut stream, &UiFrame::TerminalStream).await?;
                super::stream_attachment(&mut stream, &self.runtime, &mut attached, closing).await
            } => result,
        };
        let _ = self
            .runtime
            .detach(
                &attached.principal,
                attached.reply.target,
                attached.reply.viewer,
                attached.reply.attachment_gen,
            )
            .await;
        result
    }

    async fn control_terminal(
        &self,
        mut stream: UnixStream,
        token: [u8; 32],
        pane: PaneRef,
        mut closing: watch::Receiver<()>,
    ) -> io::Result<()> {
        let Some(mut active) = self.viewer_lifetime(&token) else {
            return send(&mut stream, &UiFrame::reply(Err(UiError::Unauthorized))).await;
        };
        // Let attachment complete even if the peer closes during setup so the
        // runtime can always release any ownership it acquired.
        let attached = match self.runtime.control_pane(&pane).await {
            Ok(attached) => attached,
            Err(error) => return send(&mut stream, &UiFrame::reply(Err(error))).await,
        };
        let reply = &attached.reply;
        let result = tokio::select! {
            biased;
            _ = closing.changed() => Ok(()),
            _ = active.changed() => Ok(()),
            result = async {
                let Some(owner_epoch) = reply.owner_epoch else {
                    let error = if attached.handle.info().state == TermState::Running {
                        UiError::TerminalOccupied
                    } else {
                        UiError::TerminalControlLost
                    };
                    return send(&mut stream, &UiFrame::reply(Err(error))).await;
                };
                let control = TerminalControl {
                    block: pane.block,
                    target: reply.target,
                    viewer: reply.viewer,
                    attachment_gen: reply.attachment_gen,
                    owner_epoch,
                };
                let check_owner = async {
                    let mut check = tokio::time::interval(super::ATTACH_CHECK);
                    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        check.tick().await;
                        let info = attached.handle.info();
                        if info.owner_epoch != owner_epoch
                            || info.state != TermState::Running
                            || !self.runtime.can_stream(&attached).await
                        {
                            return Ok(());
                        }
                    }
                };
                tokio::select! {
                    biased;
                    result = check_owner => result,
                    result = self.terminal_input(&mut stream, &attached.principal, control) => result,
                }
            } => result,
        };
        let _ = self
            .runtime
            .detach(
                &attached.principal,
                reply.target,
                reply.viewer,
                reply.attachment_gen,
            )
            .await;
        result
    }

    async fn terminal_input(
        &self,
        stream: &mut UnixStream,
        principal: &CallerPrincipal,
        control: TerminalControl,
    ) -> io::Result<()> {
        send(
            stream,
            &UiFrame::reply(Ok(UiReply::TerminalControl(control))),
        )
        .await?;
        loop {
            let TerminalInput {
                control: input,
                keys,
            } = match read_frame(stream).await {
                Ok(input) => input,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(error),
            };
            let result = if input != control {
                Err(UiError::Unauthorized)
            } else {
                self.runtime
                    .call(
                        principal,
                        Syscall::Keys {
                            target: control.target,
                            viewer: control.viewer,
                            attachment_gen: control.attachment_gen,
                            owner_epoch: control.owner_epoch,
                            keys,
                        },
                    )
                    .await
                    .map_err(ui_error)
                    .and_then(|reply| match reply {
                        SyscallReply::Sent(SendReceipt::Written) => Ok(UiReply::Ack),
                        _ => Err(UiError::TerminalControlLost),
                    })
            };
            let failed = result.is_err();
            send(stream, &UiFrame::reply(result)).await?;
            if failed {
                return Ok(());
            }
        }
    }

    fn validate_display(&self, key: &[u8; 32]) -> bool {
        self.display
            .borrow()
            .as_ref()
            .is_some_and(|display| bool::from(display.draft_token.ct_eq(key)))
    }

    fn issue(&self) -> Result<[u8; 32]> {
        if self.display.borrow().is_some() {
            return Err(UiError::DisplayOccupied);
        }
        let key = rand::random();
        *self.ticket.borrow_mut() = Some(Ticket {
            key,
            expires: Instant::now() + TICKET_TTL,
        });
        Ok(key)
    }

    fn claim(&self, key: &[u8; 32]) -> Result<()> {
        if self.display.borrow().is_some() {
            return Err(UiError::DisplayOccupied);
        }
        let mut ticket = self.ticket.borrow_mut();
        if !ticket.as_ref().is_some_and(|ticket| {
            Instant::now() < ticket.expires && bool::from(ticket.key.ct_eq(key))
        }) {
            return Err(UiError::Unauthorized);
        }
        ticket.take();
        Ok(())
    }

    async fn register(
        &self,
        mut stream: UnixStream,
        key: [u8; 32],
        mut closing: watch::Receiver<()>,
    ) -> io::Result<()> {
        if let Err(error) = self.claim(&key) {
            return send(&mut stream, &UiFrame::reply(Err(error))).await;
        }
        let (requests, mut calls) = mpsc::channel(DISPLAY_REQUESTS);
        let (active, _) = watch::channel(());
        let follow = Rc::new(Cell::new(None));
        let draft_token = rand::random();
        *self.display.borrow_mut() = Some(Peer {
            draft_token,
            requests,
            active,
            follow: follow.clone(),
        });
        let result = async {
            send(&mut stream, &UiFrame::DisplayAttached { draft_token }).await?;
            serve_display(&mut stream, &mut calls, &mut closing, &follow).await
        }
        .await;
        self.display.borrow_mut().take();
        result
    }

    async fn request(&self, command: DisplayCommand) -> Result<DisplayReply> {
        let requests = self
            .display
            .borrow()
            .as_ref()
            .map(|display| display.requests.clone())
            .ok_or(UiError::DisplayUnavailable)?;
        let (result, reply) = oneshot::channel();
        requests
            .try_send(Call { command, result })
            .map_err(|_| UiError::DisplayUnavailable)?;
        timeout(DEADLINE, reply)
            .await
            .map_err(|_| UiError::DisplayUnavailable)?
            .map_err(|_| UiError::DisplayUnavailable)?
    }

    async fn status(&self) -> Result<DisplayStatus> {
        match self.request(DisplayCommand::Status).await? {
            DisplayReply::Status(status) => Ok(*status),
            _ => Err(UiError::DisplayUnavailable),
        }
    }

    async fn command(&self, principal: &CallerPrincipal, command: UiCommand) -> Result<UiReply> {
        match command {
            UiCommand::List | UiCommand::Status => {
                let mut status = self.status().await?;
                let mut visible = Vec::new();
                for pane in status.panes {
                    if self.authorize_pane(principal, &pane).await.is_ok() {
                        visible.push(pane);
                    }
                }
                status.panes = visible;
                status.pane = status.pane.filter(|pane| status.panes.contains(pane));
                if command == UiCommand::List {
                    Ok(UiReply::Panes(status.panes))
                } else {
                    Ok(UiReply::Status(Box::new(status)))
                }
            }
            UiCommand::Open {
                session,
                target,
                place,
                focus,
            } => {
                let block = self.runtime.open_block(principal, session, target).await?;
                let id = block.pane.block;
                self.ack(DisplayCommand::Open {
                    block,
                    place,
                    focus: principal.is_human() && focus.unwrap_or(true),
                    scope: (!principal.is_human()).then_some(session),
                })
                .await?;
                Ok(UiReply::Opened(id))
            }
            UiCommand::Focus { block } => {
                if !principal.is_human() {
                    return Err(UiError::Unauthorized);
                }
                let pane = self
                    .status()
                    .await?
                    .panes
                    .into_iter()
                    .find(|pane| pane.block == block)
                    .ok_or(UiError::PaneChanged)?;
                self.authorize_pane(principal, &pane).await?;
                self.ack(DisplayCommand::Focus { pane }).await
            }
            UiCommand::ToggleStage => {
                let scope = self.authorize_stage_control(principal).await?;
                self.ack(DisplayCommand::ToggleStage {
                    focus: principal.is_human(),
                    scope,
                })
                .await
            }
            UiCommand::StageFollow { enabled } => {
                let scope = self.authorize_stage_control(principal).await?;
                let reply = self
                    .ack(DisplayCommand::StageFollow {
                        enabled,
                        focus: principal.is_human(),
                        scope,
                    })
                    .await?;
                if enabled {
                    let current = *self.runtime.active_terminal().borrow();
                    self.follow(current).await;
                }
                Ok(reply)
            }
            UiCommand::Shot {
                path,
                include_terminal,
            } => {
                let mut granted = Vec::new();
                for pane in self.status().await?.panes {
                    if self
                        .runtime
                        .capture_workspace(principal, &pane, include_terminal)
                        .await
                        .is_ok()
                    {
                        granted.push(pane);
                    }
                }
                if granted.is_empty() {
                    return Err(UiError::CaptureUnavailable);
                }
                let result = self
                    .request(DisplayCommand::Capture {
                        panes: granted.clone(),
                    })
                    .await?;
                let DisplayReply::Capture {
                    panes,
                    width,
                    height,
                    png,
                } = result
                else {
                    return Err(UiError::CaptureUnavailable);
                };
                if panes.is_empty() || !panes.iter().all(|pane| granted.contains(pane)) {
                    return Err(UiError::PaneChanged);
                }
                let mut workspaces = Vec::new();
                for pane in &panes {
                    workspaces.push(
                        self.runtime
                            .capture_workspace(principal, pane, include_terminal)
                            .await?,
                    );
                }
                let workspace = workspaces.first().cloned().flatten().filter(|workspace| {
                    workspaces
                        .iter()
                        .all(|item| item.as_ref() == Some(workspace))
                });
                let exports = self.exports.try_clone().map_err(|error| UiError::Host {
                    message: error.to_string(),
                })?;
                let screenshot = tokio::task::spawn_blocking(move || {
                    ui_output::export(
                        &exports,
                        workspace.as_ref(),
                        path.as_deref(),
                        width,
                        height,
                        &png,
                    )
                })
                .await
                .map_err(|error| UiError::Host {
                    message: error.to_string(),
                })??;
                Ok(UiReply::Shot(screenshot))
            }
        }
    }

    async fn authorize_pane(&self, principal: &CallerPrincipal, pane: &PaneRef) -> Result<()> {
        use octoii_core::proc_kernel::BlockKind;

        let session = pane.block.session_id;
        match pane.kind {
            BlockKind::Artifact(_) => {
                self.runtime
                    .authorize_ui(principal, Operation::ReadArtifact(session))
                    .await
            }
            BlockKind::Scene(_) => {
                for operation in [
                    Operation::ReadSession(session),
                    Operation::ReadArtifact(session),
                ] {
                    self.runtime.authorize_ui(principal, operation).await?;
                }
                Ok(())
            }
            BlockKind::Browser(_) => {
                self.runtime
                    .authorize_preview_metadata(principal, pane)
                    .await
            }
            _ => {
                self.runtime
                    .authorize_ui(principal, Operation::ReadProc(pane.owner))
                    .await
            }
        }
    }

    async fn ack(&self, command: DisplayCommand) -> Result<UiReply> {
        match self.request(command).await? {
            DisplayReply::Ack => Ok(UiReply::Ack),
            _ => Err(UiError::DisplayUnavailable),
        }
    }

    async fn authorize_stage_control(
        &self,
        principal: &CallerPrincipal,
    ) -> Result<Option<SessionId>> {
        if principal.is_human() {
            return Ok(None);
        }
        let session = principal
            .proc_claims()
            .ok_or(UiError::Unauthorized)?
            .session;
        self.runtime
            .authorize_ui(principal, Operation::UiOpen(session))
            .await?;
        Ok(Some(session))
    }

    async fn follow(&self, active: Option<ActiveTerminal>) {
        let Some(active) = active else {
            return;
        };
        let Some(follow) = self
            .display
            .borrow()
            .as_ref()
            .map(|peer| peer.follow.clone())
        else {
            return;
        };
        // A reconnected display may retain its Stage state. Learn it once;
        // subsequent changes are tracked from the ordered display replies.
        if follow.get().is_none() && self.status().await.is_err() {
            return;
        }
        if follow.get() == Some(true)
            && let Ok(block) = self.runtime.follow_block(active).await
            && *self.runtime.active_terminal().borrow() == Some(active)
            && self
                .display
                .borrow()
                .as_ref()
                .is_some_and(|peer| Rc::ptr_eq(&peer.follow, &follow))
        {
            let _ = self.ack(DisplayCommand::FollowBlock(block)).await;
        }
    }
}

async fn serve_display(
    stream: &mut UnixStream,
    calls: &mut mpsc::Receiver<Call>,
    closing: &mut watch::Receiver<()>,
    follow: &Cell<Option<bool>>,
) -> io::Result<()> {
    let mut id = 0_u64;
    loop {
        let mut unsolicited = [0_u8; 1];
        let call = tokio::select! {
            _ = closing.changed() => return Ok(()),
            call = calls.recv() => call,
            read = stream.read(&mut unsolicited) => {
                if read? == 0 { return Ok(()); }
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unsolicited display response"));
            }
        };
        let Some(Call { command, result }) = call else {
            return Ok(());
        };
        if result.is_closed() {
            continue;
        }
        let follow_change = match &command {
            DisplayCommand::StageFollow { enabled, .. } => Some(*enabled),
            _ => None,
        };
        id = id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("display request sequence exhausted"))?;
        send(
            stream,
            &UiFrame::DisplayRequest(Box::new(DisplayRequest { id, command })),
        )
        .await?;
        let UiFrame::DisplayResponse(response) = timeout(DEADLINE, read_frame(stream)).await??
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a display response",
            ));
        };
        let DisplayResponse {
            id: completed,
            result: reply,
        } = *response;
        if completed != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "display response sequence mismatch",
            ));
        }
        match &reply {
            Ok(DisplayReply::Status(status)) => follow.set(Some(status.follow)),
            Ok(DisplayReply::Ack) if follow_change.is_some() => follow.set(follow_change),
            _ => {}
        }
        let _ = result.send(reply);
    }
}

async fn send(stream: &mut UnixStream, frame: &UiFrame) -> io::Result<()> {
    timeout(DEADLINE, write_frame(stream, frame)).await?
}

fn log_peer(result: std::result::Result<io::Result<()>, tokio::task::JoinError>) {
    if let Ok(Err(error)) = result
        && !matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
        )
    {
        tracing::debug!(%error, "display connection ended");
    }
}
