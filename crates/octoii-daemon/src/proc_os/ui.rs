//! Daemon-side authorization and routing for the active native display.

use std::{cell::RefCell, io, path::PathBuf, rc::Rc, time::Duration};

use octoii_client::{
    ipc::{read_frame, write_frame},
    ui_os::{
        DisplayCommand, DisplayReply, DisplayRequest, DisplayResponse, DisplayStatus, PROTOCOL,
        PaneRef, SOCKET_NAME, UiCommand, UiError, UiFrame, UiReply, UiRequest, WorkbenchSnapshot,
    },
};
use octoii_core::proc_kernel::{CallerPrincipal, Operation, SessionId};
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
            let mut projection = tokio::time::interval(Duration::from_millis(250));
            projection.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_projection = None;
            loop {
                tokio::select! {
                    _ = follow_closing.changed() => break,
                    _ = projection.tick() => follower.update_workbench(&mut last_projection).await,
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
        Ok(result?)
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
        | UiRequest::OpenReport { protocol, .. } => protocol,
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
        UiRequest::OpenReport {
            display_token,
            session,
            target,
            ..
        } => {
            let result = if service.validate_display(&display_token) {
                service
                    .command(
                        &CallerPrincipal::human_root(),
                        UiCommand::OpenArtifact {
                            session,
                            target,
                            focus: Some(false),
                        },
                    )
                    .await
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
    fn validate_display(&self, key: &[u8; 32]) -> bool {
        self.display
            .borrow()
            .as_ref()
            .is_some_and(|display| bool::from(display.draft_token.ct_eq(key)))
    }

    async fn update_workbench(&self, previous: &mut Option<([u8; 32], WorkbenchSnapshot)>) {
        let peer = self.display.borrow().as_ref().map(|peer| peer.draft_token);
        let Some(key) = peer else {
            previous.take();
            return;
        };
        let snapshot = self.runtime.workbench_snapshot().await;
        if previous
            .as_ref()
            .is_some_and(|(previous_key, previous_snapshot)| {
                *previous_key == key && *previous_snapshot == snapshot
            })
        {
            return;
        }
        if self
            .ack(DisplayCommand::Workbench(snapshot.clone()))
            .await
            .is_ok()
        {
            *previous = Some((key, snapshot));
        }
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
        let draft_token = rand::random();
        *self.display.borrow_mut() = Some(Peer {
            draft_token,
            requests,
        });
        let result = async {
            send(&mut stream, &UiFrame::DisplayAttached { draft_token }).await?;
            serve_display(&mut stream, &mut calls, &mut closing).await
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
            DisplayReply::Status(status) => Ok(status),
            _ => Err(UiError::DisplayUnavailable),
        }
    }

    async fn pane(&self) -> Result<PaneRef> {
        self.status().await?.pane.ok_or(UiError::UnknownArtifact)
    }

    async fn command(&self, principal: &CallerPrincipal, command: UiCommand) -> Result<UiReply> {
        match command {
            UiCommand::List | UiCommand::Status => {
                let mut status = self.status().await?;
                if let Some(pane) = &status.pane
                    && self
                        .runtime
                        .authorize_ui(principal, Operation::ReadArtifact(pane.session_id))
                        .await
                        .is_err()
                {
                    status.pane = None;
                }
                if command == UiCommand::List {
                    Ok(UiReply::Panes(status.pane.into_iter().collect()))
                } else {
                    Ok(UiReply::Status(status))
                }
            }
            UiCommand::OpenArtifact {
                session,
                target,
                focus,
            } => {
                let artifact = self
                    .runtime
                    .open_artifact(principal, session, &target)
                    .await?;
                self.ack(DisplayCommand::Open {
                    artifact,
                    focus: principal.is_human() && focus.unwrap_or(true),
                })
                .await
            }
            UiCommand::Focus { pane } => {
                if !principal.is_human() {
                    return Err(UiError::Unauthorized);
                }
                let current = self.pane().await?;
                if current.artifact_id != pane {
                    return Err(UiError::PaneChanged);
                }
                self.ack(DisplayCommand::Focus { pane: current }).await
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
            UiCommand::Shot { path } => {
                let pane = self.pane().await?;
                self.runtime.capture_workspace(principal, &pane).await?;
                let result = self
                    .request(DisplayCommand::Capture { pane: pane.clone() })
                    .await?;
                let DisplayReply::Capture {
                    pane: captured,
                    width,
                    height,
                    png,
                } = result
                else {
                    return Err(UiError::CaptureUnavailable);
                };
                if captured != pane {
                    return Err(UiError::PaneChanged);
                }
                let workspace = self.runtime.capture_workspace(principal, &pane).await?;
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
        if self.display.borrow().is_none() {
            return;
        }
        if let Some(active) = active
            && self.status().await.is_ok_and(|status| status.follow)
            && let Ok(artifact) = self.runtime.follow_artifact(active).await
        {
            let _ = self.ack(DisplayCommand::FollowArtifact(artifact)).await;
        }
    }
}

async fn serve_display(
    stream: &mut UnixStream,
    calls: &mut mpsc::Receiver<Call>,
    closing: &mut watch::Receiver<()>,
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
