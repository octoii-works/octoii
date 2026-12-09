use crate::error::DaemonError;
use std::{io, rc::Rc};

use crate::rpc::transport::read_frame;
use octoii_core::{CallerPrincipal, SessionId, TerminalActivityFrame, TerminalFrame, WorkspaceId};
use octoii_protocol::{
    rpc::{RpcCall, RpcFrame, RpcReply, RpcRequest, SessionHealthChanged, SessionHealthView},
    syscall::{Syscall, SyscallReply},
};
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    sync::{broadcast, watch},
    time::timeout,
};

use super::{IO_DEADLINE, stream};
use crate::exec::{ProcManager, drivers::remote_terminal::RemoteAttached};

pub(crate) async fn connection(
    mut wire: UnixStream,
    manager: Rc<ProcManager>,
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
    let cancel_on_disconnect =
        matches!(&request.call, RpcCall::Syscall(call) if matches!(**call, Syscall::Wait { .. }));
    let principal = tokio::select! {
        biased;
        _ = closing.changed() => return Ok(()),
        _ = wire.read_u8(), if cancel_on_disconnect => return Ok(()),
        result = manager.principal(request.credential) => match result {
            Ok(principal) => principal,
            Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
        },
    };
    match request.call {
        RpcCall::Syscall(call) => {
            let result = tokio::select! {
                biased;
                _ = closing.changed() => return Ok(()),
                _ = wire.read_u8(), if cancel_on_disconnect => return Ok(()),
                result = manager.call(&principal, *call) => result,
            };
            stream::send_reply(&mut wire, result).await
        }
        RpcCall::ObserveOverview => {
            stream::overview(&mut wire, &manager, &principal, closing).await
        }
        RpcCall::ObserveSessionHealth { session } => {
            let updates = match manager.observe_session_health(&principal, session).await {
                Ok(updates) => updates,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            session_health(&mut wire, &manager, &principal, session, updates, closing).await
        }
        RpcCall::ObserveConfigEvents { workspace } => {
            config_events(&mut wire, &manager, &principal, workspace, closing).await
        }
        RpcCall::SidecarControl {
            target,
            operation,
            params,
        } => {
            let control = tokio::select! {
                biased;
                _ = closing.changed() => return Ok(()),
                _ = wire.read_u8() => return Ok(()),
                result = manager.sidecar_control(&principal, target, operation, &params.0) => result,
            };
            let (reply, mut events) = match control {
                Ok(result) => result,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            drop(params);
            stream::send(
                &mut wire,
                &RpcFrame::reply(Ok(RpcReply::SidecarControl(reply))),
            )
            .await?;
            if let Some(events) = &mut events {
                loop {
                    let event = tokio::select! {
                        biased;
                        _ = closing.changed() => return Ok(()),
                        _ = wire.read_u8() => return Ok(()),
                        event = events.next() => event,
                    };
                    match event {
                        Ok(Some(event)) => {
                            stream::send(&mut wire, &RpcFrame::SidecarEvent(event)).await?
                        }
                        Ok(None) => break,
                        Err(error) => {
                            return stream::send_reply(
                                &mut wire,
                                Err(crate::store::host_error(error)),
                            )
                            .await;
                        }
                    }
                }
            }
            Ok(())
        }
        RpcCall::RecoverSessionWriter { session } => {
            let result = manager
                .recover_session_writer(&principal, session)
                .await
                .map(|health| RpcReply::SessionHealth(SessionHealthChanged { session, health }));
            stream::send(&mut wire, &RpcFrame::reply(result.map_err(Into::into))).await
        }
        RpcCall::ObserveTerminalActivity => {
            if !principal.is_human() {
                return stream::send_reply(&mut wire, Err(DaemonError::Unauthorized)).await;
            }
            terminal_activity(&mut wire, &manager, closing).await
        }
        RpcCall::ObserveEntries { target, after } => {
            let mut tail = match manager.open_entries(&principal, target, after).await {
                Ok(tail) => tail,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            if principal.is_human() {
                tail.track_turn();
            }
            stream::entries(&mut wire, &manager, tail, closing).await
        }
        RpcCall::ObserveTerminal { target, role } => {
            let target = match manager.resolve_terminal_target(&principal, &target) {
                Ok(target) => target,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            let operation = match role {
                octoii_core::TerminalRole::Observer => octoii_core::Operation::ReadProc(target),
                octoii_core::TerminalRole::Controller => {
                    octoii_core::Operation::ControlProc(target)
                }
            };
            if let Err(error) = manager
                .state
                .check_proc_policy(&principal, target, operation, "proc.read", &[])
                .await
            {
                return stream::send_reply(&mut wire, Err(error)).await;
            }
            match manager
                .attach_remote_terminal(&principal, target, role)
                .await
            {
                Ok(Some(mut attachment)) => {
                    let result =
                        remote_terminal(&mut wire, &manager, &mut attachment, closing).await;
                    attachment.detach(&manager).await;
                    result
                }
                Ok(None) => {
                    let mut attachment = match manager.attach(principal, target, role).await {
                        Ok(attachment) => attachment,
                        Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
                    };
                    let result =
                        stream::terminal(&mut wire, &manager, &mut attachment, closing).await;
                    manager.release_attachment(&attachment).await;
                    result
                }
                Err(error) => stream::send_reply(&mut wire, Err(error)).await,
            }
        }
    }
}

async fn config_events(
    wire: &mut UnixStream,
    manager: &ProcManager,
    principal: &CallerPrincipal,
    workspace: Option<WorkspaceId>,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    let scope = match manager.config_scope(principal, workspace) {
        Ok(scope) => scope,
        Err(error) => return stream::send_reply(wire, Err(error)).await,
    };
    let state = manager.state.clone();
    let config = &state.config;
    let mut updates = config.subscribe();
    let mut snapshot = match manager
        .config_request(
            principal,
            octoii_protocol::config_rpc::ConfigRequest::Get { workspace },
        )
        .await
    {
        Ok(snapshot) => Some(snapshot),
        Err(error) => return stream::send_reply(wire, Err(error)).await,
    };
    stream::send_reply(wire, Ok(SyscallReply::Ack)).await?;
    let mut event = config.last_diagnostic(workspace);
    loop {
        if scope
            .as_ref()
            .is_some_and(|scope| manager.kernel.workspace(scope.id).as_ref() != Some(scope))
        {
            return stream::send_reply(wire, Err(octoii_core::GateError::StaleWorkspace.into()))
                .await;
        }
        if let Some(current) = snapshot.take() {
            stream::send(
                wire,
                &RpcFrame::Config(Box::new(
                    octoii_protocol::config_rpc::ConfigEvent::Snapshot(current),
                )),
            )
            .await?;
        }
        if let Some(current) = event.take() {
            stream::send(wire, &RpcFrame::Config(Box::new(current))).await?;
        }
        match tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            _ = wire.read_u8() => return Ok(()),
            next = updates.recv() => next,
        } {
            Ok(next) if next.is_for(workspace) => event = Some(next),
            Ok(octoii_protocol::config_rpc::ConfigEvent::Snapshot(active))
                if workspace.is_some() && active.workspace.is_none() =>
            {
                if let Err(error) = config.snapshot(scope.as_ref()) {
                    return stream::send_reply(wire, Err(error)).await;
                }
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                snapshot = match config.snapshot(scope.as_ref()) {
                    Ok(current) => Some(current),
                    Err(error) => return stream::send_reply(wire, Err(error)).await,
                };
                event = config.last_diagnostic(workspace);
            }
        }
    }
}

async fn terminal_activity(
    wire: &mut UnixStream,
    manager: &ProcManager,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    let (snapshot, mut updates) = manager.terminal_activity().await;
    stream::send_reply(wire, Ok(SyscallReply::Ack)).await?;
    let mut frame = TerminalActivityFrame::Snapshot(snapshot);
    loop {
        stream::send(wire, &RpcFrame::TerminalActivity(Box::new(frame))).await?;
        let event = tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            _ = wire.read_u8() => return Ok(()),
            event = updates.recv() => event,
        };
        frame = match event {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                let (snapshot, current) = manager.terminal_activity().await;
                updates = current;
                TerminalActivityFrame::Snapshot(snapshot)
            }
        };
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
