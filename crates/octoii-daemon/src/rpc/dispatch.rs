use crate::error::DaemonError;
use std::{future::pending, io, rc::Rc};

use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    sync::{broadcast, watch},
    time::timeout,
};
use {
    octoii_core::{CallerPrincipal, SessionId, TerminalFrame},
    octoii_protocol::syscall::{Syscall, SyscallReply},
};
use {
    octoii_protocol::config::ConfigEvent,
    octoii_protocol::rpc::{
        RpcCall, RpcCredential, RpcFrame, RpcReply, RpcRequest, SessionHealthChanged,
        SessionHealthView,
    },
    octoii_protocol::window::TerminalTarget,
    octoii_wire::framing::read_frame,
};

use super::{IO_DEADLINE, stream, window::WindowService};
use crate::automation::config_events::ConfigEvents;
use crate::exec::{ProcManager, drivers::remote_terminal::RemoteAttached};

pub(crate) async fn connection(
    mut wire: UnixStream,
    manager: Rc<ProcManager>,
    window: Rc<WindowService>,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    let request: RpcRequest = tokio::select! {
        biased;
        _ = closing.changed() => return Ok(()),
        frame = timeout(IO_DEADLINE, read_frame(&mut wire)) => frame??,
    };
    if !request.is_current() {
        return stream::send(
            &mut wire,
            &RpcFrame::reply(Err(octoii_protocol::rpc::RpcError::UnsupportedProtocol)),
        )
        .await;
    }
    let (credential, call) = (request.credential, request.call);
    match call {
        call @ (RpcCall::GetApprovedConfig | RpcCall::ObserveConfigEvents) => {
            let active = match config_access(credential, &manager, &window).await {
                Ok(active) => active,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            let events = manager.config_events();
            let subscribe = matches!(call, RpcCall::ObserveConfigEvents);
            tokio::select! {
                biased;
                _ = detached(active) => Ok(()),
                result = config_reply(&mut wire, events, subscribe, closing) => result,
            }
        }
        RpcCall::ObserveSessionHealth { session } => {
            let authorized = match credential {
                RpcCredential::Window(token) => window
                    .viewer_lifetime(&token)
                    .map(|active| (CallerPrincipal::human_root(), Some(active)))
                    .ok_or(DaemonError::Unauthorized),
                credential => manager
                    .principal(credential)
                    .await
                    .map(|principal| (principal, None)),
            };
            let (principal, active) = match authorized {
                Ok(authorized) => authorized,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            let updates = match manager.observe_session_health(&principal, session).await {
                Ok(updates) => updates,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            tokio::select! {
                biased;
                _ = detached(active) => Ok(()),
                result = session_health(&mut wire, &manager, &principal, session, updates, closing) => result,
            }
        }
        RpcCall::RecoverSessionWriter { session } => {
            let result: Result<_, DaemonError> = async {
                let principal = manager.principal(credential).await?;
                let health = manager.recover_session_writer(&principal, session).await?;
                Ok(RpcReply::SessionHealth(SessionHealthChanged {
                    session,
                    health,
                }))
            }
            .await;
            stream::send(&mut wire, &RpcFrame::reply(result.map_err(Into::into))).await
        }
        RpcCall::WindowObserveTerminalActivity => {
            window
                .observe_terminal_activity(wire, credential, closing)
                .await
        }
        RpcCall::Syscall(call)
            if matches!(credential, RpcCredential::Window(_)) && display_tool(&call) =>
        {
            let RpcCredential::Window(token) = credential else {
                unreachable!()
            };
            let Some(mut active) = window.viewer_lifetime(&token) else {
                return stream::send_reply(&mut wire, Err(DaemonError::Unauthorized)).await;
            };
            let principal = CallerPrincipal::human_root();
            let result = tokio::select! {
                biased;
                _ = closing.changed() => return Ok(()),
                _ = active.changed() => return Ok(()),
                result = manager.call(&principal, call) => result,
            };
            stream::send_reply(&mut wire, result).await
        }
        RpcCall::Syscall(call) => {
            let cancel_on_disconnect = matches!(call, Syscall::Wait { .. });
            let result = tokio::select! {
                biased;
                _ = closing.changed() => return Ok(()),
                _ = wire.read_u8(), if cancel_on_disconnect => return Ok(()),
                result = async {
                    let principal = manager.principal(credential).await?;
                    manager.call(&principal, call).await
                } => result,
            };
            stream::send_reply(&mut wire, result).await
        }
        call @ (RpcCall::ObserveEntries { target, after }
        | RpcCall::WindowObserveEntries { target, after }) => {
            let track_turn = matches!(call, RpcCall::WindowObserveEntries { .. });
            let auth = match credential {
                RpcCredential::Window(token) => window
                    .viewer_lifetime(&token)
                    .map(|active| (CallerPrincipal::human_root(), Some(active)))
                    .ok_or(DaemonError::Unauthorized),
                _ if track_turn => Err(DaemonError::Unauthorized),
                credential => manager
                    .principal(credential)
                    .await
                    .map(|principal| (principal, None)),
            };
            let (principal, active) = match auth {
                Ok(auth) => auth,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            let mut tail = match manager.open_entries(&principal, target, after).await {
                Ok(tail) => tail,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            if track_turn {
                tail.track_turn();
            }
            tokio::select! {
                biased;
                _ = detached(active) => Ok(()),
                result = stream::entries(&mut wire, &manager, tail, closing) => result,
            }
        }
        RpcCall::ObserveTerminal { target } => {
            let (result, active) = match (credential, target) {
                (RpcCredential::Window(token), TerminalTarget::Pane(pane)) => {
                    let Some(active) = window.viewer_lifetime(&token) else {
                        return stream::send_reply(&mut wire, Err(DaemonError::Unauthorized)).await;
                    };
                    (
                        manager
                            .observe_pane(&pane)
                            .await
                            .map_err(DaemonError::Window),
                        Some(active),
                    )
                }
                (credential, TerminalTarget::Proc { target, role }) => {
                    let result = match manager.principal(credential).await {
                        Ok(principal) => {
                            match manager
                                .attach_remote_terminal(&principal, &target, role)
                                .await
                            {
                                Ok(Some(mut attachment)) => {
                                    let result = remote_terminal(
                                        &mut wire,
                                        &manager,
                                        &mut attachment,
                                        closing,
                                    )
                                    .await;
                                    attachment.detach(&manager).await;
                                    return result;
                                }
                                Ok(None) => manager.attach(principal, &target, role).await,
                                Err(error) => Err(error),
                            }
                        }
                        Err(error) => Err(error),
                    };
                    (result, None)
                }
                _ => (Err(DaemonError::Unauthorized), None),
            };
            let mut attachment = match result {
                Ok(attachment) => attachment,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            let result = tokio::select! {
                biased;
                _ = detached(active) => Ok(()),
                result = stream::terminal(&mut wire, &manager, &mut attachment, closing) => result,
            };
            let _ = manager
                .detach(
                    &attachment.principal,
                    attachment.reply.target,
                    attachment.reply.viewer,
                    attachment.reply.attachment_gen,
                )
                .await;
            result
        }
        call => window.dispatch(wire, credential, call, closing).await,
    }
}

async fn config_access(
    credential: RpcCredential,
    manager: &ProcManager,
    window: &WindowService,
) -> Result<Option<watch::Receiver<()>>, DaemonError> {
    if let RpcCredential::Window(token) = &credential {
        return window
            .viewer_lifetime(token)
            .map(Some)
            .ok_or(DaemonError::Unauthorized);
    }
    if !matches!(credential, RpcCredential::Host(_))
        || !manager.principal(credential).await?.is_human()
    {
        return Err(DaemonError::Unauthorized);
    }
    Ok(None)
}

async fn config_reply(
    wire: &mut UnixStream,
    events: ConfigEvents,
    subscribe: bool,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    if !subscribe {
        return stream::send(
            wire,
            &RpcFrame::reply(Ok(RpcReply::ApprovedConfig(Box::new(events.snapshot())))),
        )
        .await;
    }

    let (snapshot, mut updates) = events.subscribe();
    stream::send_reply(wire, Ok(SyscallReply::Ack)).await?;
    let mut event = ConfigEvent::Snapshot(snapshot);
    loop {
        stream::send(wire, &RpcFrame::Config(Box::new(event))).await?;
        event = tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            _ = wire.read_u8() => return Ok(()),
            next = updates.recv() => match next {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let (snapshot, current) = events.subscribe();
                    updates = current;
                    ConfigEvent::Snapshot(snapshot)
                }
            },
        };
    }
}

fn display_tool(call: &Syscall) -> bool {
    use octoii_core::schedule::ScheduleRequest;

    if let Syscall::Settings { request } = call {
        return request.is_projection();
    }
    matches!(
        call,
        Syscall::Browser { .. }
            | Syscall::Memory { .. }
            | Syscall::Preferences
            | Syscall::Schedule {
                request: ScheduleRequest::List { .. }
                    | ScheduleRequest::Create { .. }
                    | ScheduleRequest::SetEnabled { .. }
                    | ScheduleRequest::Run { .. }
                    | ScheduleRequest::Remove { .. }
            }
    )
}

#[cfg(test)]
#[test]
fn display_tool_allowlist_excludes_other_host_authority() {
    use octoii_core::schedule::ScheduleRequest;
    use octoii_protocol::settings::{PreferenceChange, ProviderKey, SettingsRequest};

    assert!(display_tool(&Syscall::Schedule {
        request: ScheduleRequest::List { session: None }
    }));
    assert!(!display_tool(&Syscall::CheckConfig {
        write_declarations: false
    }));
    assert!(!display_tool(&Syscall::ApproveConfig { digest: [0; 32] }));
    assert!(!display_tool(&Syscall::SetPreferences(Default::default())));
    assert!(!display_tool(&Syscall::ScriptEdit {
        path: "init.ts".into(),
        contents: None
    }));
    for request in [SettingsRequest::Status, SettingsRequest::Memory] {
        assert!(display_tool(&Syscall::Settings { request }));
    }
    for request in [
        SettingsRequest::SetPreference(PreferenceChange::RequireBiometrics(false)),
        SettingsRequest::StoreProviderKey {
            provider: "openai".into(),
            key: ProviderKey("fixture".into()),
        },
        SettingsRequest::DecidePeer {
            id: [0; 32],
            digest: [0; 32],
            approved: true,
        },
        SettingsRequest::ArchiveExpiredMemory,
    ] {
        assert!(!display_tool(&Syscall::Settings { request }));
    }
}

async fn remote_terminal(
    wire: &mut UnixStream,
    manager: &ProcManager,
    attached: &mut RemoteAttached,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    stream::send_reply(wire, Ok(SyscallReply::Attached(attached.reply.clone()))).await?;
    let mut inbound = [0; 1];
    loop {
        let next = tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            _ = wire.read(&mut inbound) => return Ok(()),
            frame = attached.next(manager) => frame,
        };
        match next {
            Ok(Some(TerminalFrame::ResyncRequired)) => {
                attached.detach(manager).await;
                return stream::send(wire, &RpcFrame::Terminal(TerminalFrame::ResyncRequired))
                    .await;
            }
            Ok(Some(frame)) => stream::send(wire, &RpcFrame::Terminal(frame)).await?,
            Ok(None) => return Ok(()),
            Err(error) => {
                tracing::debug!(%error, "remote terminal detached");
                return Ok(());
            }
        }
    }
}

async fn session_health(
    wire: &mut UnixStream,
    manager: &ProcManager,
    principal: &CallerPrincipal,
    session: SessionId,
    mut updates: watch::Receiver<SessionHealthView>,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    stream::send_reply(wire, Ok(SyscallReply::Ack)).await?;
    let mut check = tokio::time::interval(super::ATTACH_CHECK);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if let Err(error) = manager.authorize_session_health(principal, session).await {
            return stream::send_reply(wire, Err(error)).await;
        }
        let health = *updates.borrow_and_update();
        stream::send(
            wire,
            &RpcFrame::SessionHealthChanged(SessionHealthChanged { session, health }),
        )
        .await?;
        loop {
            tokio::select! {
                biased;
                _ = closing.changed() => return Ok(()),
                _ = wire.read_u8() => return Ok(()),
                changed = updates.changed() => {
                    if changed.is_err() { return Ok(()); }
                    break;
                }
                _ = check.tick() => {
                    if let Err(error) = manager.authorize_session_health(principal, session).await {
                        return stream::send_reply(wire, Err(error)).await;
                    }
                }
            }
        }
    }
}

async fn detached(active: Option<watch::Receiver<()>>) {
    if let Some(mut active) = active {
        let _ = active.changed().await;
    } else {
        pending().await
    }
}
