//! The local command port carries already-authenticated tool callers.

use std::rc::Rc;

use octoii_core::{CallerPrincipal, GateError, Operation, ProcHost};
use octoii_protocol::{
    peer::PeerRequest,
    syscall::{Syscall, SyscallReply},
};
use serde_json::Value;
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
    RunCode(String, Reply<Value>),
    Search(String, Reply<Value>),
    #[cfg(test)]
    Builtin(String, String, Reply<SyscallReply>),
}

impl Command {
    fn caller_closed(&self) -> bool {
        match self {
            Self::RunCode(_, reply) | Self::Search(_, reply) => reply.is_closed(),
            #[cfg(test)]
            Self::Builtin(_, _, reply) => reply.is_closed(),
        }
    }

    fn reject(self, error: DaemonError) {
        match self {
            Self::RunCode(_, reply) | Self::Search(_, reply) => {
                let _ = reply.send(Err(error));
            }
            #[cfg(test)]
            Self::Builtin(_, _, reply) => {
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

    pub(super) async fn execute(&self, code: String) -> Result<Value> {
        self.send(|reply| Command::RunCode(code, reply)).await
    }

    pub(super) async fn search(&self, query: String) -> Result<Value> {
        self.send(|reply| Command::Search(query, reply)).await
    }

    #[cfg(test)]
    pub(super) async fn builtin(&self, name: String, args: String) -> Result<SyscallReply> {
        self.send(|reply| Command::Builtin(name, args, reply)).await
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
    let mut recovery = JoinSet::new();
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = &mut stopping => break,
            completed = active.join_next(), if !active.is_empty() => {
                if let Some(Err(error)) = completed {
                    tracing::warn!(%error, "tool dispatch task stopped");
                }
            }
            _ = recovery.join_next(), if !recovery.is_empty() => {}
            _ = tick.tick(), if recovery.is_empty() => {
                let runtime = runtime.clone();
                recovery.spawn_local(async move { runtime.recover_one_code_mode_session().await });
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
    recovery.shutdown().await;
}

async fn dispatch(runtime: &ProcManager, caller: &CallerPrincipal, command: Command) {
    match command {
        Command::RunCode(code, reply) => {
            let _ = reply.send(Box::pin(runtime.execute_code(caller, code)).await);
        }
        Command::Search(query, reply) => {
            let result = runtime
                .tool_request(
                    caller,
                    octoii_protocol::tools::ToolRequest::Search {
                        session: None,
                        query,
                    },
                )
                .await
                .and_then(|reply| serde_json::from_str(&reply.json).map_err(host_error));
            let _ = reply.send(result);
        }
        #[cfg(test)]
        Command::Builtin(name, args, reply) => {
            let _ = reply.send(runtime.invoke_builtin(caller, None, &name, &args).await);
        }
    }
}

pub(super) fn check_owner(runtime: &ProcManager, caller: &CallerPrincipal) -> Result<()> {
    let owner = caller
        .proc_claims()
        .ok_or(GateError::Unauthorized)?
        .instance;
    runtime
        .kernel
        .authorize(caller, Operation::ReadProc(owner), runtime.now())?;
    Ok(())
}

pub(super) async fn call(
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
        let mut pending = Box::pin(router.search(String::new()));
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
            router.search(String::new()).await,
            Err(DaemonError::Gate(GateError::Stopping))
        ));
    }
}
