use std::io;

use octoii_client::proc_os::{Frame, TranscriptFrame};
use octoii_core::proc_kernel::SyscallReply;
use tokio::{io::AsyncReadExt, net::UnixStream, sync::watch};

use super::{runtime::Runtime, send, send_reply, transcript::TranscriptTail};

pub(super) async fn serve(
    stream: &mut UnixStream,
    runtime: &Runtime,
    mut tail: TranscriptTail,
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
                    TranscriptFrame::ResyncRequired
                        | TranscriptFrame::ColdGap
                        | TranscriptFrame::Ended
                );
                send(stream, &Frame::Transcript(frame)).await?;
                if terminal {
                    return Ok(());
                }
            }
            Ok(None) => return Ok(()),
            Err(error) => return send_reply(stream, Err(error)).await,
        }
    }
}
