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
                send(stream, &RpcFrame::Entry(Box::new(frame))).await?;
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

pub(super) async fn overview(
    wire: &mut UnixStream,
    manager: &ProcManager,
    caller: &octoii_core::CallerPrincipal,
    mut closing: watch::Receiver<()>,
) -> io::Result<()> {
    use crate::hub::overview::changes;
    use octoii_protocol::overview::OverviewEvent;
    use tokio::sync::broadcast::error::RecvError;

    // Subscribe before reading authority. A racing change is either already in
    // the snapshot or synchronizes the next projection against that snapshot.
    let mut updates = manager.kernel.subscribe_overview();
    let mut config = manager.state.config.subscribe();
    let mut previous = match manager.overview(caller).await {
        Ok(snapshot) => snapshot,
        Err(error) => return send_reply(wire, Err(error)).await,
    };
    send_reply(wire, Ok(SyscallReply::Ack)).await?;
    let snapshot = OverviewEvent::Snapshot(previous.clone());
    if let Err(error) = manager.check_overview_event(caller, &snapshot) {
        return send_reply(wire, Err(error)).await;
    }
    send(wire, &RpcFrame::Overview(Box::new(snapshot))).await?;

    // The peer transport's online hint can expire without a Catalog commit.
    let presence_interval = std::time::Duration::from_secs(5);
    let mut presence = time::interval(presence_interval);
    presence.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let expiry = async {
        if let Some(claims) = caller.proc_claims() {
            time::sleep(std::time::Duration::from_millis(
                claims
                    .expires_ms
                    .saturating_sub(manager.now())
                    .saturating_add(1),
            ))
            .await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(expiry);
    loop {
        let result = tokio::select! {
            biased;
            _ = closing.changed() => return Ok(()),
            _ = wire.read_u8() => return Ok(()),
            _ = &mut expiry => return send_reply(wire, Err(octoii_core::GateError::Expired.into())).await,
            event = updates.recv() => event,
            event = config.recv() => event.map(drop),
            _ = presence.tick(), if previous.hosts.len() > 1 => Ok(()),
        };
        if let Err(error) = manager.check_overview(caller) {
            return send_reply(wire, Err(error)).await;
        }
        match result {
            Ok(()) => {}
            Err(RecvError::Lagged(_)) => {
                return send(
                    wire,
                    &RpcFrame::Overview(Box::new(OverviewEvent::ResyncRequired)),
                )
                .await;
            }
            Err(RecvError::Closed) => return Ok(()),
        }
        let current = match manager.overview(caller).await {
            Ok(snapshot) => snapshot,
            Err(error) => return send_reply(wire, Err(error)).await,
        };
        let events = changes(previous, &current);
        previous = current;
        for event in events {
            if let Err(error) = manager.check_overview_event(caller, &event) {
                return send_reply(wire, Err(error)).await;
            }
            let resync = event == OverviewEvent::ResyncRequired;
            send(wire, &RpcFrame::Overview(Box::new(event))).await?;
            if resync {
                return Ok(());
            }
        }
    }
}
