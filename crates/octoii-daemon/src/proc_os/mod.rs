//! Agent-OS process service hosted by the resident daemon.

mod files;
mod profiles;
mod pty;
mod runtime;
mod store;
mod terminal;
mod ui;
mod ui_output;

use std::{io, rc::Rc, time::Duration};

use octoii_client::{
    ipc::{read_frame, write_frame},
    proc_os::{Frame, PROTOCOL_VERSION, ProcRpcError, Request, SOCKET_NAME},
};
use octoii_core::proc_kernel::{SyscallReply, TerminalFrame};
use octoii_term::{AttachFrame, TermState};
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    sync::watch,
    task::JoinSet,
    time::{self, timeout},
};

use crate::{LocalProfile, ipc::LocalListener};
use runtime::{Attached, Dispatch, Runtime};
use store::service_error;

pub use pty::run_term_holder_entry;

const IO_DEADLINE: Duration = Duration::from_secs(5);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(1);
const ATTACH_CHECK: Duration = Duration::from_millis(100);
const MAX_CONNECTIONS: usize = 128;

pub(crate) struct ProcServer {
    listener: LocalListener,
    runtime: Rc<Runtime>,
    ui: ui::UiServer,
}

impl ProcServer {
    pub(crate) async fn open(profile: &LocalProfile) -> crate::Result<Self> {
        let directory = profile.directory().canonicalize()?;
        let socket = directory.join(SOCKET_NAME);
        let listener = LocalListener::bind(socket.clone()).await?;
        let runtime = Rc::new(
            Runtime::open(profile, socket)
                .await
                .map_err(service_error)?,
        );
        let ui = ui::UiServer::bind(directory, runtime.clone()).await?;
        Ok(Self {
            listener,
            runtime,
            ui,
        })
    }

    pub(crate) async fn serve(self, stopping: watch::Receiver<()>) -> crate::Result<()> {
        let Self {
            listener,
            runtime,
            ui,
        } = self;
        tokio::try_join!(
            Self::serve_proc(listener, runtime, stopping.clone()),
            ui.serve(stopping)
        )?;
        Ok(())
    }

    async fn serve_proc(
        listener: LocalListener,
        runtime: Rc<Runtime>,
        mut stopping: watch::Receiver<()>,
    ) -> crate::Result<()> {
        let mut clients = JoinSet::new();
        let (close, closing) = watch::channel(());
        let maintenance_runtime = runtime.clone();
        let mut tick_closing = closing.clone();
        let worker = tokio::task::spawn_local(async move {
            let mut tick = time::interval(RECONCILE_INTERVAL);
            tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = tick_closing.changed() => break,
                    _ = tick.tick() => maintenance_runtime.tick().await,
                }
            }
        });
        let result = loop {
            tokio::select! {
                _ = stopping.changed() => break Ok(()),
                stream = listener.accept() => match stream {
                    Ok(stream) if clients.len() < MAX_CONNECTIONS => {
                        clients.spawn_local(connection(stream, runtime.clone(), closing.clone()));
                    }
                    Ok(_) => {}
                    Err(error) => break Err(error),
                },
                Some(joined) = clients.join_next() => log_connection(joined),
            }
        };
        drop(close);
        drop(listener);
        while let Some(joined) = clients.join_next().await {
            log_connection(joined);
        }
        worker.await.map_err(io::Error::other)?;
        Ok(result?)
    }
}

fn log_connection(result: Result<io::Result<()>, tokio::task::JoinError>) {
    if let Ok(Err(error)) = result
        && !matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
        )
    {
        tracing::debug!(%error, "Agent-OS connection ended");
    }
}

async fn connection(
    mut stream: UnixStream,
    runtime: Rc<Runtime>,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    let request: Request = tokio::select! {
        biased;
        _ = closing.changed() => return Ok(()),
        frame = timeout(IO_DEADLINE, read_frame(&mut stream)) => frame??,
    };
    if request.protocol_version != PROTOCOL_VERSION {
        return send(
            &mut stream,
            &Frame::reply(Err(ProcRpcError::UnsupportedProtocol)),
        )
        .await;
    }
    let result = tokio::select! {
        biased;
        _ = closing.changed() => return Ok(()),
        result = runtime.dispatch(request.credential, request.syscall) => result,
    };
    match result {
        Ok(Dispatch::Reply(reply)) => send(&mut stream, &Frame::reply(Ok(reply))).await,
        Err(error) => send(&mut stream, &Frame::reply(Err(error))).await,
        Ok(Dispatch::Attached(mut attached)) => {
            let result = stream_attachment(&mut stream, &runtime, &mut attached, closing).await;
            let _ = runtime
                .detach(
                    &attached.principal,
                    attached.reply.target,
                    attached.reply.viewer,
                    attached.reply.attachment_gen,
                )
                .await;
            result
        }
    }
}

async fn stream_attachment(
    stream: &mut UnixStream,
    runtime: &Runtime,
    attached: &mut Attached,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    send(
        stream,
        &Frame::reply(Ok(SyscallReply::Attached(attached.reply.clone()))),
    )
    .await?;
    let mut check = time::interval(ATTACH_CHECK);
    check.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut inbound = [0; 1];
    loop {
        tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            _ = stream.read(&mut inbound) => return Ok(()),
            frame = attached.terminal.next_frame() => {
                let Some(frame) = frame else { return Ok(()); };
                if !runtime.can_stream(attached).await {
                    return Ok(());
                }
                if frame == AttachFrame::ResyncRequired {
                    let _ = runtime.detach(&attached.principal, attached.reply.target, attached.reply.viewer, attached.reply.attachment_gen).await;
                    return send(stream, &Frame::Terminal(TerminalFrame::ResyncRequired)).await;
                }
                send(stream, &Frame::Terminal(terminal::frame(frame))).await?;
            }
            _ = check.tick() => {
                if attached.handle.info().state != TermState::Running || !runtime.can_stream(attached).await {
                    return Ok(());
                }
            }
        }
    }
}

async fn send(stream: &mut UnixStream, frame: &Frame) -> io::Result<()> {
    timeout(IO_DEADLINE, write_frame(stream, frame)).await?
}
