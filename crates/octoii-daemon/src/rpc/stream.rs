use crate::error::DaemonError;
use std::io;

use octoii_term::{AttachFrame, TermState};
use tokio::{io::AsyncReadExt, net::UnixStream, sync::watch};
use {
    crate::rpc::transport::write_frame,
    octoii_protocol::rpc::{EntryFrame, RpcFrame},
};
use {
    octoii_core::{TerminalFrame, TerminalMetadata},
    octoii_protocol::syscall::SyscallReply,
};

use super::{ATTACH_CHECK, IO_DEADLINE};
use crate::{
    exec::{Attached, ProcManager, drivers::terminal as term},
    hub::entry_stream::EntryTail,
};
use tokio::time::{self, timeout};

pub(super) async fn entries(
    stream: &mut UnixStream,
    runtime: &ProcManager,
    mut tail: EntryTail,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    send_reply(stream, Ok(SyscallReply::Ack)).await?;
    let mut inbound = [0; 1];
    loop {
        let next = tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            _ = stream.read(&mut inbound) => return Ok(()),
            next = tail.next(runtime) => next,
        };
        match next {
            Ok(Some(frame)) => {
                let terminal = matches!(
                    frame,
                    EntryFrame::ResyncRequired | EntryFrame::ColdGap | EntryFrame::Ended
                );
                send(stream, &RpcFrame::Entry(frame)).await?;
                if terminal {
                    return Ok(());
                }
            }
            Ok(None) => return Ok(()),
            Err(error) => return send_reply(stream, Err(error)).await,
        }
    }
}

pub(super) async fn send_reply(
    stream: &mut UnixStream,
    reply: Result<SyscallReply, DaemonError>,
) -> io::Result<()> {
    send(stream, &RpcFrame::syscall(reply.map_err(Into::into))).await
}

pub(super) async fn terminal(
    stream: &mut UnixStream,
    runtime: &ProcManager,
    attached: &mut Attached,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    if !runtime.can_stream(attached) {
        return send_reply(stream, Err(DaemonError::Unauthorized)).await;
    }
    send(
        stream,
        &RpcFrame::syscall(Ok(SyscallReply::Attached(attached.reply.clone()))),
    )
    .await?;
    let mut metadata = term::metadata(&attached.handle);
    if metadata != TerminalMetadata::default() && runtime.can_stream(attached) {
        send(
            stream,
            &RpcFrame::Terminal(TerminalFrame::Metadata(metadata.clone())),
        )
        .await?;
    }
    let mut check = time::interval(ATTACH_CHECK);
    check.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut inbound = [0; 1];
    loop {
        tokio::select! {
            _ = closing.changed() => return Ok(()),
            _ = stream.read(&mut inbound) => return Ok(()),
            frame = attached.terminal.next_frame() => {
                let Some(frame) = frame else { return Ok(()); };
                if !runtime.can_stream(attached) {
                    return Ok(());
                }
                if frame == AttachFrame::ResyncRequired {
                    runtime.release_attachment(attached).await;
                    return send(stream, &RpcFrame::Terminal(TerminalFrame::ResyncRequired)).await;
                }
                send(stream, &RpcFrame::Terminal(term::frame(frame))).await?;
            }
            _ = check.tick() => {
                if attached.handle.info().state != TermState::Running || !runtime.can_stream(attached) {
                    return Ok(());
                }
                let current = term::metadata(&attached.handle);
                if current != metadata {
                    metadata = current;
                    send(stream, &RpcFrame::Terminal(TerminalFrame::Metadata(metadata.clone()))).await?;
                }
            }
        }
    }
}

pub(super) async fn send(stream: &mut UnixStream, frame: &RpcFrame) -> io::Result<()> {
    timeout(IO_DEADLINE, write_frame(stream, frame)).await?
}
