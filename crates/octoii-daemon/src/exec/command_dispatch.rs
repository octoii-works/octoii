//! The local command port carries already-authenticated tool callers.

use std::rc::Rc;

use octoii_core::{ArtifactLink, CallerPrincipal, GateError, Operation, ProcHost};
use octoii_protocol::{
    peer::PeerRequest,
    syscall::{Syscall, SyscallReply},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
};

use super::{ProcManager, Result, host_error};
use crate::error::DaemonError;

const QUEUE_CAPACITY: usize = 64;
const MAX_ACTIVE: usize = 64;

type Reply<T> = oneshot::Sender<Result<T>>;

struct Message {
    caller: CallerPrincipal,
    command: Command,
}

enum Command {
    CheckOwner(Reply<()>),
    Syscall(Box<Syscall>, Reply<SyscallReply>),
    ViewOpen(String, Reply<String>),
    SaveOutput(String, Reply<ArtifactLink>),
}

impl Command {
    fn caller_closed(&self) -> bool {
        match self {
            Self::CheckOwner(reply) => reply.is_closed(),
            Self::Syscall(_, reply) => reply.is_closed(),
            Self::ViewOpen(_, reply) => reply.is_closed(),
            Self::SaveOutput(_, reply) => reply.is_closed(),
        }
    }

    fn reject(self, error: DaemonError) {
        match self {
            Self::CheckOwner(reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Syscall(_, reply) => {
                let _ = reply.send(Err(error));
            }
            Self::ViewOpen(_, reply) => {
                let _ = reply.send(Err(error));
            }
            Self::SaveOutput(_, reply) => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct CommandSender(mpsc::Sender<Message>);

/// A tool caller can submit commands through this port without owning service state.
#[derive(Clone)]
pub(super) struct ExecRouter {
    sender: Option<CommandSender>,
    caller: CallerPrincipal,
}

impl ExecRouter {
    pub(super) fn new(sender: Option<CommandSender>, caller: CallerPrincipal) -> Self {
        Self { sender, caller }
    }

    pub(super) fn caller(&self) -> &CallerPrincipal {
        &self.caller
    }

    pub(super) async fn check_owner(&self) -> Result<()> {
        self.send(Command::CheckOwner).await
    }

    pub(super) async fn call(&self, syscall: Syscall) -> Result<SyscallReply> {
        self.send(|reply| Command::Syscall(Box::new(syscall), reply))
            .await
    }

    pub(super) async fn view_open(&self, args: String) -> Result<String> {
        self.send(|reply| Command::ViewOpen(args, reply)).await
    }

    pub(super) async fn save_output(&self, output: String) -> Result<ArtifactLink> {
        self.send(|reply| Command::SaveOutput(output, reply)).await
    }

    async fn send<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Result<T> {
        let sender = self.sender.as_ref().ok_or(GateError::Stopping)?;
        let (reply, response) = oneshot::channel();
        sender
            .0
            .send(Message {
                caller: self.caller.clone(),
                command: command(reply),
            })
            .await
            .map_err(|_| GateError::Stopping)?;
        response.await.map_err(|_| GateError::Stopping)?
    }
}

/// The runtime wiring holds this guard. Dropping it stops every owned task,
/// even when a peer or local service loop exits early.
pub(crate) struct CommandOwner {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl CommandOwner {
    pub(crate) async fn close(mut self) -> Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        (&mut self.task).await.map_err(host_error)
    }
}

impl Drop for CommandOwner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ProcManager {
    pub(crate) async fn start_tool_commands(self: &Rc<Self>) -> Result<CommandOwner> {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let (stop, stopping) = oneshot::channel();
        self.state.clone().tool_commands.update(|slot| {
            if slot.as_ref().is_some_and(|sender| !sender.0.is_closed()) {
                return Err(GateError::AlreadyExists);
            }
            *slot = Some(CommandSender(sender));
            Ok(())
        })?;
        let task = tokio::task::spawn_local(serve(self.clone(), receiver, stopping));
        Ok(CommandOwner {
            stop: Some(stop),
            task,
        })
    }
}

async fn serve(
    runtime: Rc<ProcManager>,
    mut receiver: mpsc::Receiver<Message>,
    mut stopping: oneshot::Receiver<()>,
) {
    let mut active = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = &mut stopping => break,
            completed = active.join_next(), if !active.is_empty() => {
                if let Some(Err(error)) = completed {
                    tracing::warn!(%error, "tool dispatch task stopped");
                }
            }
            request = receiver.recv() => {
                let Some(Message { caller, command }) = request else { break };
                if command.caller_closed() {
                    continue;
                }
                if active.len() >= MAX_ACTIVE {
                    command.reject(GateError::Driver("too many concurrent tool requests".into()).into());
                    continue;
                }
                let runtime = runtime.clone();
                active.spawn_local(async move { dispatch(&runtime, &caller, command).await });
            }
        }
    }
    drop(receiver);
    active.shutdown().await;
}

async fn dispatch(runtime: &ProcManager, caller: &CallerPrincipal, command: Command) {
    match command {
        Command::CheckOwner(reply) => {
            let _ = reply.send(check_owner(runtime, caller));
        }
        Command::Syscall(request, reply) => {
            let _ = reply.send(call(runtime, caller, *request).await);
        }
        Command::ViewOpen(args, reply) => {
            let result = async {
                let mut state = super::ExecContext::clone(&runtime.state);
                check_owner(runtime, caller)?;
                state.publish_scene(caller, &args, runtime.now()).await
            }
            .await;
            let _ = reply.send(result);
        }
        Command::SaveOutput(output, reply) => {
            let result = async {
                let state = runtime.state.clone();
                check_owner(runtime, caller)?;
                let owner = caller
                    .proc_claims()
                    .ok_or(GateError::Unauthorized)?
                    .instance;
                let record = state.kernel.proc(owner)?;
                state.ensure_session_writer(record.session_id)?;
                state.store.save_tool_artifact(&record, &output).await
            }
            .await;
            let _ = reply.send(result);
        }
    }
}

fn check_owner(runtime: &ProcManager, caller: &CallerPrincipal) -> Result<()> {
    let owner = caller
        .proc_claims()
        .ok_or(GateError::Unauthorized)?
        .instance;
    runtime
        .kernel
        .authorize(caller, Operation::ReadProc(owner), runtime.now())?;
    Ok(())
}

async fn call(
    runtime: &ProcManager,
    caller: &CallerPrincipal,
    mut syscall: Syscall,
) -> Result<SyscallReply> {
    if caller.proc_claims().is_some() {
        check_owner(runtime, caller)?;
    }
    if let Syscall::Peer {
        request: PeerRequest::Status {
            host: Some(ProcHost::Name(name)),
        },
    } = &syscall
    {
        // Tool Host names use the same signed directory they used before
        // dispatch, while the actual peer request goes through the syscall gate.
        runtime
            .kernel
            .authorize(caller, Operation::ReadPeers, runtime.now())?;
        let id = runtime
            .state
            .clone()
            .host_directory
            .get()
            .resolve(name)
            .map_err(|_| GateError::UnknownHost)?;
        syscall = Syscall::Peer {
            request: PeerRequest::Status {
                host: Some(ProcHost::Id(id)),
            },
        };
    }
    runtime.call(caller, syscall).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stopped_dispatch_releases_pending_callers() {
        let (sender, mut receiver) = mpsc::channel(1);
        let router = ExecRouter::new(Some(CommandSender(sender)), CallerPrincipal::human_root());
        let mut pending = Box::pin(router.call(Syscall::SessionList));
        let outstanding = tokio::select! {
            message = receiver.recv() => message.unwrap(),
            _ = &mut pending => panic!("command completed before dispatch"),
        };
        drop(receiver);
        drop(outstanding);
        assert!(matches!(
            pending.await,
            Err(DaemonError::Gate(GateError::Stopping))
        ));
        assert!(matches!(
            router.call(Syscall::SessionList).await,
            Err(DaemonError::Gate(GateError::Stopping))
        ));
    }
}
