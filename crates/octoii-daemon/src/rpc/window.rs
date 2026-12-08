//! Daemon-side authorization and routing for the active native display.

use crate::error::DaemonError;
use std::{
    cell::{Cell, RefCell},
    io,
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use octoii_term::TermState;
use subtle::ConstantTimeEq;
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    sync::{broadcast, mpsc, oneshot, watch},
    time::timeout,
};
use {
    octoii_client::transport::{read_frame, write_frame},
    octoii_protocol::rpc::{RpcCall, RpcCredential, RpcFrame, RpcReply, RpcRequest},
    octoii_protocol::window::{
        PaneRef, TerminalControl, TerminalInput, WindowAction, WindowCommand, WindowError,
        WindowReply, WindowRequest, WindowResponse, WindowResult, WindowStatus,
    },
};
use {
    octoii_core::{CallerPrincipal, Operation, SendReceipt, SessionId, TerminalActivityFrame},
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

use super::window_output;
#[path = "browser.rs"]
mod browser;
#[path = "browser/projection.rs"]
pub(crate) mod browser_projection;
use crate::{
    manager::{ActiveTerminal, ProcManager, window_error},
    state::files,
};

const DEADLINE: Duration = Duration::from_secs(4);
const TICKET_TTL_MS: u64 = 12_000;
const DISPLAY_REQUESTS: usize = 16;

type Result<T> = std::result::Result<T, WindowError>;

pub(crate) struct WindowService {
    runtime: Rc<ProcManager>,
    exports: window_output::ExportRoot,
    ticket: RefCell<Option<Ticket>>,
    display: RefCell<Option<Peer>>,
    browsers: RefCell<browser::BrowserRegistry>,
}

struct Ticket {
    key: [u8; 32],
    expires: u64,
}

struct Peer {
    draft_token: [u8; 32],
    requests: mpsc::Sender<Call>,
    active: watch::Sender<()>,
    follow: Rc<Cell<Option<bool>>>,
}

struct Call {
    command: WindowCommand,
    result: oneshot::Sender<Result<WindowReply>>,
}

impl WindowService {
    pub(crate) fn open(profile: PathBuf, runtime: Rc<ProcManager>) -> io::Result<Self> {
        let exports = profile.join("ui-shots");
        files::private_directory(&exports)?;
        Ok(Self {
            runtime,
            exports: window_output::ExportRoot::open(exports)?,
            ticket: RefCell::new(None),
            display: RefCell::new(None),
            browsers: RefCell::new(browser::BrowserRegistry::new()),
        })
    }

    pub(crate) async fn watch_follow(&self, mut closing: watch::Receiver<()>) -> io::Result<()> {
        let mut active = self.runtime.active_terminal();
        loop {
            tokio::select! {
                _ = closing.changed() => return Ok(()),
                changed = active.changed() => {
                    changed.map_err(io::Error::other)?;
                    let current = *active.borrow_and_update();
                    self.follow(current).await;
                }
            }
        }
    }

    pub(crate) async fn dispatch(
        &self,
        mut stream: UnixStream,
        credential: RpcCredential,
        call: RpcCall,
        closing: watch::Receiver<()>,
    ) -> io::Result<()> {
        let window = match &credential {
            RpcCredential::Window(token) if self.validate_display(token) => Some(*token),
            _ => None,
        };
        let reply = match call {
            RpcCall::WindowAttach { ticket } if matches!(credential, RpcCredential::Window(key) if bool::from(key.ct_eq(&ticket))) =>
            {
                return self.register(stream, ticket, closing).await;
            }
            RpcCall::WindowAction(WindowAction::FocusFollow { enabled }) if window.is_some() => {
                RpcFrame::window(
                    self.set_window_follow(&window.expect("window credential checked"), enabled)
                        .await,
                )
            }
            RpcCall::WindowAction(command) => {
                let result = match self.runtime.principal(credential).await {
                    Ok(principal) => self.command(&principal, command).await,
                    Err(error) => Err(window_error(error)),
                };
                RpcFrame::window(result)
            }
            RpcCall::WindowIssueTicket => match self.runtime.principal(credential).await {
                Ok(principal) if principal.is_human() => RpcFrame::reply(
                    self.issue()
                        .map(RpcReply::WindowTicket)
                        .map_err(octoii_protocol::rpc::RpcError::Window),
                ),
                _ => RpcFrame::window(Err(WindowError::Unauthorized)),
            },
            RpcCall::WindowControlTerminal { pane } if window.is_some() => {
                return self
                    .control_terminal(
                        stream,
                        window.expect("window credential checked"),
                        pane,
                        closing,
                    )
                    .await;
            }
            RpcCall::WindowOpenBlock {
                session,
                target,
                place,
            } if window.is_some() => RpcFrame::window(
                self.command(
                    &CallerPrincipal::human_root(),
                    WindowAction::Open {
                        session,
                        target,
                        place,
                        focus: Some(false),
                    },
                )
                .await,
            ),
            RpcCall::WindowTerminalHistory {
                pane,
                before_line,
                limit,
            } if window.is_some() => RpcFrame::window(
                self.runtime
                    .terminal_history(&pane, before_line, limit)
                    .await
                    .map(WindowResult::History),
            ),
            RpcCall::WindowSendDraft { draft } if window.is_some() => RpcFrame::window(
                self.runtime
                    .send_anchored_draft(draft)
                    .await
                    .map(|()| WindowResult::Ack),
            ),
            RpcCall::WindowBrowserCite {
                pane,
                target,
                citation,
            } if window.is_some() => RpcFrame::window(
                self.browser_cite(pane, target, *citation)
                    .await
                    .map(|draft| WindowResult::BrowserDraft(Box::new(draft)))
                    .map_err(window_error),
            ),
            RpcCall::WindowSend { target, text } if window.is_some() => RpcFrame::syscall(
                self.runtime
                    .call(
                        &CallerPrincipal::human_root(),
                        Syscall::Send {
                            target: octoii_core::ProcTarget::Exact(target),
                            text,
                            artifacts: vec![],
                            fresh: false,
                            wait: false,
                        },
                    )
                    .await
                    .map_err(Into::into),
            ),
            RpcCall::WindowSendAttachments {
                target,
                text,
                attachments,
            } if window.is_some() => RpcFrame::syscall(
                self.runtime
                    .send_attachments(&CallerPrincipal::human_root(), target, text, attachments)
                    .await
                    .map_err(Into::into),
            ),
            RpcCall::WindowCancelTurn { target, dispatch } => {
                let result = match window.and_then(|token| self.viewer_lifetime(&token)) {
                    Some(active) => {
                        self.runtime
                            .window_cancel_turn(target, dispatch, active)
                            .await
                    }
                    None => Err(DaemonError::Unauthorized),
                };
                RpcFrame::syscall(result.map_err(Into::into))
            }
            RpcCall::WindowConfigure {
                target,
                work_mode,
                access_mode,
            } if window.is_some() => RpcFrame::syscall(
                self.runtime
                    .call(
                        &CallerPrincipal::human_root(),
                        Syscall::ConfigureExact {
                            target,
                            work_mode,
                            access_mode,
                        },
                    )
                    .await
                    .map_err(Into::into),
            ),
            RpcCall::WindowInspectModel { target } => {
                RpcFrame::window(self.window_model(window, target, None).await)
            }
            RpcCall::WindowSelectModel { target, selection } => {
                RpcFrame::window(self.window_model(window, target, Some(selection)).await)
            }
            _ => RpcFrame::window(Err(WindowError::Unauthorized)),
        };
        send(&mut stream, &reply).await
    }

    pub(crate) fn viewer_lifetime(&self, token: &[u8; 32]) -> Option<watch::Receiver<()>> {
        self.display
            .borrow()
            .as_ref()
            .filter(|peer| bool::from(peer.draft_token.ct_eq(token)))
            .map(|peer| peer.active.subscribe())
    }

    pub(crate) async fn observe_terminal_activity(
        &self,
        mut stream: UnixStream,
        credential: RpcCredential,
        mut closing: watch::Receiver<()>,
    ) -> io::Result<()> {
        let active = match credential {
            RpcCredential::Window(token) => self.viewer_lifetime(&token),
            _ => None,
        };
        let Some(mut active) = active else {
            return send(
                &mut stream,
                &RpcFrame::syscall(Err(octoii_protocol::rpc::RpcError::Unauthorized)),
            )
            .await;
        };
        tokio::select! {
            biased;
            _ = active.changed() => Ok(()),
            _ = closing.changed() => Ok(()),
            result = self.serve_terminal_activity(&mut stream) => result,
        }
    }

    async fn serve_terminal_activity(&self, stream: &mut UnixStream) -> io::Result<()> {
        let (snapshot, mut updates) = self.runtime.terminal_activity().await;
        send(stream, &RpcFrame::syscall(Ok(SyscallReply::Ack))).await?;
        send(
            stream,
            &RpcFrame::TerminalActivity(Box::new(TerminalActivityFrame::Snapshot(snapshot))),
        )
        .await?;
        let mut inbound = [0];
        loop {
            let next = tokio::select! {
                biased;
                _ = stream.read(&mut inbound) => return Ok(()),
                event = updates.recv() => event,
            };
            let frame = match next {
                Ok(frame) => frame,
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let (snapshot, fresh) = self.runtime.terminal_activity().await;
                    updates = fresh;
                    TerminalActivityFrame::Snapshot(snapshot)
                }
            };
            send(stream, &RpcFrame::TerminalActivity(Box::new(frame))).await?;
        }
    }

    async fn window_model(
        &self,
        token: Option<[u8; 32]>,
        target: octoii_core::ProcInstance,
        selection: Option<octoii_protocol::settings::ModelSelection>,
    ) -> Result<WindowResult> {
        let active = token
            .as_ref()
            .and_then(|token| self.viewer_lifetime(token))
            .ok_or(WindowError::Unauthorized)?;
        self.runtime
            .window_model(target, selection, active)
            .await
            .map(|model| WindowResult::Model(model.map(Box::new)))
            .map_err(window_error)
    }

    async fn control_terminal(
        &self,
        mut stream: UnixStream,
        token: [u8; 32],
        pane: PaneRef,
        mut closing: watch::Receiver<()>,
    ) -> io::Result<()> {
        let Some(mut active) = self.viewer_lifetime(&token) else {
            return send(
                &mut stream,
                &RpcFrame::window(Err(WindowError::Unauthorized)),
            )
            .await;
        };
        // Let attachment complete even if the peer closes during setup so the
        // runtime can always release any ownership it acquired.
        let attached = match self.runtime.control_pane(&pane).await {
            Ok(attached) => attached,
            Err(error) => return send(&mut stream, &RpcFrame::window(Err(error))).await,
        };
        let reply = &attached.reply;
        let result = tokio::select! {
            biased;
            _ = closing.changed() => Ok(()),
            _ = active.changed() => Ok(()),
            result = async {
                let Some(owner_epoch) = reply.owner_epoch else {
                    let error = if attached.handle.info().state == TermState::Running {
                        WindowError::TerminalOccupied
                    } else {
                        WindowError::TerminalControlLost
                    };
                    return send(&mut stream, &RpcFrame::window(Err(error))).await;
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
                    result = self.terminal_input(&mut stream, &attached.principal, token, control) => result,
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
        token: [u8; 32],
        control: TerminalControl,
    ) -> io::Result<()> {
        send(
            stream,
            &RpcFrame::window(Ok(WindowResult::TerminalControl(control))),
        )
        .await?;
        loop {
            let request: RpcRequest = match read_frame(stream).await {
                Ok(request) => request,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(error),
            };
            let current = request.is_current();
            let RpcCall::WindowTerminalInput(TerminalInput {
                control: input,
                keys,
            }) = request.call
            else {
                return send(stream, &RpcFrame::window(Err(WindowError::Unauthorized))).await;
            };
            let result = if input != control
                || !current
                || !matches!(request.credential, RpcCredential::Window(key) if bool::from(key.ct_eq(&token)))
            {
                Err(WindowError::Unauthorized)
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
                    .map_err(window_error)
                    .and_then(|reply| match reply {
                        SyscallReply::Sent(SendReceipt::Written) => Ok(WindowResult::Ack),
                        _ => Err(WindowError::TerminalControlLost),
                    })
            };
            let failed = result.is_err();
            send(stream, &RpcFrame::window(result)).await?;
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
            return Err(WindowError::WindowOccupied);
        }
        let key = rand::random();
        *self.ticket.borrow_mut() = Some(Ticket {
            key,
            expires: self.runtime.now().saturating_add(TICKET_TTL_MS),
        });
        Ok(key)
    }

    fn claim(&self, key: &[u8; 32]) -> Result<()> {
        if self.display.borrow().is_some() {
            return Err(WindowError::WindowOccupied);
        }
        let mut ticket = self.ticket.borrow_mut();
        if !ticket.as_ref().is_some_and(|ticket| {
            self.runtime.now() < ticket.expires && bool::from(ticket.key.ct_eq(key))
        }) {
            return Err(WindowError::Unauthorized);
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
            return send(&mut stream, &RpcFrame::window(Err(error))).await;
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
            send(&mut stream, &RpcFrame::WindowAttached { draft_token }).await?;
            serve_display(&mut stream, &mut calls, &mut closing, &follow).await
        }
        .await;
        self.display.borrow_mut().take();
        self.browsers.borrow_mut().clear();
        result
    }

    async fn request(&self, command: WindowCommand) -> Result<WindowReply> {
        let requests = self
            .display
            .borrow()
            .as_ref()
            .map(|display| display.requests.clone())
            .ok_or(WindowError::WindowUnavailable)?;
        let (result, reply) = oneshot::channel();
        requests
            .try_send(Call { command, result })
            .map_err(|_| WindowError::WindowUnavailable)?;
        timeout(DEADLINE, reply)
            .await
            .map_err(|_| WindowError::WindowUnavailable)?
            .map_err(|_| WindowError::WindowUnavailable)?
    }

    async fn status(&self) -> Result<WindowStatus> {
        match self.request(WindowCommand::Status).await? {
            WindowReply::Status(status) => Ok(*status),
            _ => Err(WindowError::WindowUnavailable),
        }
    }

    async fn command(
        &self,
        principal: &CallerPrincipal,
        command: WindowAction,
    ) -> Result<WindowResult> {
        match command {
            WindowAction::List | WindowAction::Status => {
                let mut status = self.status().await?;
                let mut visible = Vec::new();
                for pane in status.panes {
                    if self.authorize_pane(principal, &pane).await.is_ok() {
                        visible.push(pane);
                    }
                }
                status.panes = visible;
                status.pane = status.pane.filter(|pane| status.panes.contains(pane));
                if command == WindowAction::List {
                    Ok(WindowResult::Panes(status.panes))
                } else {
                    Ok(WindowResult::Status(Box::new(status)))
                }
            }
            WindowAction::Open {
                session,
                target,
                place,
                focus,
            } => {
                let block = self.runtime.open_block(principal, session, target).await?;
                let id = block.pane.block;
                self.ack(WindowCommand::Open {
                    block,
                    place,
                    focus: principal.is_human() && focus.unwrap_or(true),
                    scope: (!principal.is_human()).then_some(session),
                })
                .await?;
                Ok(WindowResult::Opened(id))
            }
            WindowAction::Focus { block } => {
                if !principal.is_human() {
                    return Err(WindowError::Unauthorized);
                }
                let pane = self
                    .status()
                    .await?
                    .panes
                    .into_iter()
                    .find(|pane| pane.block == block)
                    .ok_or(WindowError::PaneChanged)?;
                self.authorize_pane(principal, &pane).await?;
                self.ack(WindowCommand::Focus { pane }).await
            }
            WindowAction::ToggleFocus => {
                let scope = self.authorize_chrome_control(principal).await?;
                self.ack(WindowCommand::ToggleFocus {
                    focus: principal.is_human(),
                    scope,
                })
                .await
            }
            WindowAction::FocusFollow { enabled } => {
                let scope = self.authorize_chrome_control(principal).await?;
                let reply = self
                    .ack(WindowCommand::FocusFollow {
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
            WindowAction::Shot {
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
                    return Err(WindowError::CaptureUnavailable);
                }
                let result = self
                    .request(WindowCommand::Capture {
                        panes: granted.clone(),
                    })
                    .await?;
                let WindowReply::Capture {
                    panes,
                    width,
                    height,
                    png,
                } = result
                else {
                    return Err(WindowError::CaptureUnavailable);
                };
                if panes.is_empty() || !panes.iter().all(|pane| granted.contains(pane)) {
                    return Err(WindowError::PaneChanged);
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
                let exports = self
                    .exports
                    .try_clone()
                    .map_err(|error| WindowError::Host {
                        message: error.to_string(),
                    })?;
                let screenshot = tokio::task::spawn_blocking(move || {
                    window_output::export(
                        &exports,
                        workspace.as_ref(),
                        path.as_deref(),
                        width,
                        height,
                        &png,
                    )
                })
                .await
                .map_err(|error| WindowError::Host {
                    message: error.to_string(),
                })??;
                Ok(WindowResult::Shot(screenshot))
            }
        }
    }

    async fn authorize_pane(&self, principal: &CallerPrincipal, pane: &PaneRef) -> Result<()> {
        use octoii_core::BlockKind;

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
            BlockKind::Browser(handle) => self
                .authorize_browser_pane(principal, handle, pane)
                .await
                .map_err(window_error),
            _ => {
                self.runtime
                    .authorize_ui(principal, Operation::ReadProc(pane.owner))
                    .await
            }
        }
    }

    async fn ack(&self, command: WindowCommand) -> Result<WindowResult> {
        match self.request(command).await? {
            WindowReply::Ack => Ok(WindowResult::Ack),
            _ => Err(WindowError::WindowUnavailable),
        }
    }

    async fn authorize_chrome_control(
        &self,
        principal: &CallerPrincipal,
    ) -> Result<Option<SessionId>> {
        if principal.is_human() {
            return Ok(None);
        }
        let session = principal
            .proc_claims()
            .ok_or(WindowError::Unauthorized)?
            .session;
        self.runtime
            .authorize_ui(principal, Operation::UiOpen(session))
            .await?;
        Ok(Some(session))
    }

    /// Updates only the subscription of the display authenticated by dispatch.
    async fn set_window_follow(&self, token: &[u8; 32], enabled: bool) -> Result<WindowResult> {
        {
            let display = self.display.borrow();
            let display = display
                .as_ref()
                .filter(|peer| bool::from(peer.draft_token.ct_eq(token)))
                .ok_or(WindowError::Unauthorized)?;
            display.follow.set(Some(enabled));
        }
        if enabled {
            let current = *self.runtime.active_terminal().borrow();
            self.follow(current).await;
        }
        Ok(WindowResult::Ack)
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
        // A reconnected display may retain its Focus state. Learn it once;
        // subsequent changes are tracked from the ordered display replies.
        if follow.get().is_none() && self.status().await.is_err() {
            return;
        }
        if follow.get() == Some(true)
            && let Ok(block) = self.runtime.follow_block(active).await
            && follow.get() == Some(true)
            && *self.runtime.active_terminal().borrow() == Some(active)
            && self
                .display
                .borrow()
                .as_ref()
                .is_some_and(|peer| Rc::ptr_eq(&peer.follow, &follow))
        {
            let _ = self.ack(WindowCommand::FollowBlock(block)).await;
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
            WindowCommand::FocusFollow { enabled, .. } => Some(*enabled),
            WindowCommand::ToggleFocus { .. } => Some(false),
            _ => None,
        };
        id = id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("display request sequence exhausted"))?;
        send(
            stream,
            &RpcFrame::WindowRequest(Box::new(WindowRequest { id, command })),
        )
        .await?;
        let RpcFrame::WindowResponse(response) = timeout(DEADLINE, read_frame(stream)).await??
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a display response",
            ));
        };
        let WindowResponse {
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
            Ok(WindowReply::Status(status)) if follow.get().is_none() => {
                follow.set(Some(status.follow))
            }
            Ok(WindowReply::Ack) if follow_change.is_some() => follow.set(follow_change),
            _ => {}
        }
        let _ = result.send(reply);
    }
}

async fn send(stream: &mut UnixStream, frame: &RpcFrame) -> io::Result<()> {
    timeout(DEADLINE, write_frame(stream, frame)).await?
}
