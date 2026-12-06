use std::{future::pending, io, rc::Rc};

use octoii_client::{
    ipc::read_frame,
    rpc::{PROTOCOL, RpcCall, RpcCredential, RpcError, RpcFrame, RpcRequest, TerminalTarget},
};
use octoii_core::CallerPrincipal;
use tokio::{net::UnixStream, sync::watch, time::timeout};

use super::{IO_DEADLINE, stream, window::WindowService};
use crate::manager::ProcManager;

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
    if request.protocol != PROTOCOL {
        return stream::send(
            &mut wire,
            &RpcFrame::reply(Err(RpcError::UnsupportedProtocol)),
        )
        .await;
    }
    let (credential, call) = (request.credential, request.call);
    match call {
        RpcCall::WindowObserveTerminalActivity => {
            window
                .observe_terminal_activity(wire, credential, closing)
                .await
        }
        RpcCall::Syscall(call) => {
            let result = tokio::select! {
                biased;
                _ = closing.changed() => return Ok(()),
                result = async {
                    let principal = manager.principal(credential).await?;
                    manager.call(&principal, call).await
                } => result,
            };
            stream::send_reply(&mut wire, result).await
        }
        RpcCall::ObserveEntries { target, after } => {
            let auth = match credential {
                RpcCredential::Window(token) => window
                    .viewer_lifetime(&token)
                    .map(|active| (CallerPrincipal::human_root(), Some(active)))
                    .ok_or(RpcError::Unauthorized),
                credential => manager
                    .principal(credential)
                    .await
                    .map(|principal| (principal, None)),
            };
            let (principal, active) = match auth {
                Ok(auth) => auth,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
            let tail = match manager.open_entries(&principal, target, after).await {
                Ok(tail) => tail,
                Err(error) => return stream::send_reply(&mut wire, Err(error)).await,
            };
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
                        return stream::send_reply(&mut wire, Err(RpcError::Unauthorized)).await;
                    };
                    (
                        manager.observe_pane(&pane).await.map_err(RpcError::Window),
                        Some(active),
                    )
                }
                (credential, TerminalTarget::Proc { target, role }) => {
                    let result = match manager.principal(credential).await {
                        Ok(principal) => manager.attach(principal, &target, role).await,
                        Err(error) => Err(error),
                    };
                    (result, None)
                }
                _ => (Err(RpcError::Unauthorized), None),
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

async fn detached(active: Option<watch::Receiver<()>>) {
    if let Some(mut active) = active {
        let _ = active.changed().await;
    } else {
        pending().await
    }
}
