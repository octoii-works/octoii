use std::{
    future,
    io::{self, IsTerminal},
};

use octoii_client::client::{OctoiiClient, TerminalFeed};
use octoii_core::{
    ProcRef, ProcTarget, TerminalAttachment, TerminalFrame, TerminalKey, TerminalRole,
};
use octoii_protocol::syscall::{Syscall, SyscallReply};
use serde::Serialize;
use tokio::{
    io::{AsyncWriteExt, Stdout, unix::AsyncFd},
    signal::unix::{SignalKind, signal},
};

use super::{invalid_reply, require_delivery};
use crate::{Result, tty::RawInput};

const DETACH_KEY: u8 = 0x1d;
const TERMINAL_RESET: &[u8] =
    b"\x1b[?2026l\x1b[?1049l\x1b[?1;6;9;1000;1002;1003;1004;1005;1006;1015;1016;2004l\x1b[?7;25h\x1b[r\x1b>\x1b[0m";

#[derive(PartialEq, Eq)]
enum AttachEnd {
    Detached,
    Ended,
    Resync,
}

struct AttachOptions {
    interactive: bool,
    terminal_output: bool,
    json: bool,
    role: TerminalRole,
}

pub(super) async fn attach(
    client: &OctoiiClient,
    target: ProcRef,
    observe: bool,
    json: bool,
) -> Result<()> {
    let terminal_output = !json && io::stdout().is_terminal();
    let interactive = !observe && terminal_output && io::stdin().is_terminal();
    let options = AttachOptions {
        interactive,
        terminal_output,
        json,
        role: if !observe && (interactive || json) {
            TerminalRole::Controller
        } else {
            TerminalRole::Observer
        },
    };
    let mut output = tokio::io::stdout();
    let mut displayed = false;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let result = tokio::select! {
        result = attach_stream(client, &target, &options, &mut output, &mut displayed) => result,
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        _ = hangup.recv() => Ok(()),
    };
    if displayed {
        let restored = reset_terminal(&mut output).await;
        result.and(restored)
    } else {
        result
    }
}

async fn attach_stream(
    client: &OctoiiClient,
    target: &ProcRef,
    options: &AttachOptions,
    output: &mut Stdout,
    displayed: &mut bool,
) -> Result<()> {
    let mut target = ProcTarget::Ref(target.clone());
    loop {
        let mut frames = client.observe_terminal(target, options.role).await?;
        let attachment = frames.attachment.clone();
        target = ProcTarget::Exact(attachment.target);
        if options.role == TerminalRole::Controller && attachment.owner_epoch.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "terminal input already has an owner",
            )
            .into());
        }
        if options.interactive && resize_to_terminal(client, &attachment).await? {
            // Wait for invalidation of the snapshot taken at the previous size.
            loop {
                match frames.next_frame().await? {
                    Some(TerminalFrame::Data { .. } | TerminalFrame::Metadata(_)) => (),
                    Some(TerminalFrame::ResyncRequired) => break,
                    None => return Ok(()),
                }
            }
            continue;
        }
        let input = options.interactive.then(RawInput::activate).transpose()?;
        if options.json {
            write_json_line(output, &attachment).await?;
        } else {
            if options.terminal_output {
                *displayed = true;
                reset_terminal(output).await?;
            }
            output.write_all(&attachment.ansi).await?;
            output.flush().await?;
        }
        let end = tokio::select! {
            result = render_frames(&mut frames, output, attachment.stream_offset, options.json) => result?,
            result = read_keys(input.as_ref(), client, &attachment) => result?,
            result = watch_terminal_size(options.interactive, client, &attachment) => result?,
        };
        drop(input);
        match end {
            AttachEnd::Detached => {
                let reply = client
                    .call_syscall(Syscall::Detach {
                        target: attachment.target,
                        session: attachment.session,
                        attachment_id: attachment.attachment_id,
                        attachment_gen: attachment.attachment_gen,
                    })
                    .await?;
                return match reply {
                    SyscallReply::Ack => Ok(()),
                    _ => Err(invalid_reply()),
                };
            }
            AttachEnd::Ended => return Ok(()),
            AttachEnd::Resync => {
                drop(frames);
                if options.json {
                    return Ok(());
                }
            }
        }
    }
}

async fn reset_terminal(output: &mut Stdout) -> Result<()> {
    output.write_all(TERMINAL_RESET).await?;
    output.flush().await?;
    Ok(())
}

async fn write_json_line(output: &mut Stdout, data: &impl Serialize) -> Result<()> {
    let mut encoded = serde_json::to_vec(data)?;
    encoded.push(b'\n');
    output.write_all(&encoded).await?;
    output.flush().await?;
    Ok(())
}

async fn render_frames(
    frames: &mut TerminalFeed,
    output: &mut Stdout,
    mut next_offset: u64,
    json: bool,
) -> Result<AttachEnd> {
    while let Some(frame) = frames.next_frame().await? {
        if matches!(frame, TerminalFrame::Metadata(_)) {
            if json {
                write_json_line(output, &frame).await?;
            }
            continue;
        }
        let TerminalFrame::Data {
            stream_offset,
            ref bytes,
        } = frame
        else {
            if json {
                write_json_line(output, &frame).await?;
            }
            return Ok(AttachEnd::Resync);
        };
        if stream_offset != next_offset {
            if json {
                write_json_line(output, &TerminalFrame::ResyncRequired).await?;
            }
            return Ok(AttachEnd::Resync);
        }
        next_offset = next_offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(invalid_reply)?;
        if json {
            write_json_line(output, &frame).await?;
        } else {
            output.write_all(bytes).await?;
            output.flush().await?;
        }
    }
    Ok(AttachEnd::Ended)
}

async fn read_keys(
    input: Option<&AsyncFd<RawInput>>,
    client: &OctoiiClient,
    attachment: &TerminalAttachment,
) -> Result<AttachEnd> {
    let Some(input) = input else {
        return future::pending().await;
    };
    let owner_epoch = attachment.owner_epoch.ok_or_else(invalid_reply)?;
    let mut buffer = [0; 4096];
    loop {
        let count = RawInput::read(input, &mut buffer).await?;
        let bytes = &buffer[..count];
        let detach = bytes.iter().position(|&byte| byte == DETACH_KEY);
        let keys = &bytes[..detach.unwrap_or(bytes.len())];
        if !keys.is_empty() {
            let reply = client
                .call_syscall(Syscall::Keys {
                    target: attachment.target,
                    session: attachment.session,
                    attachment_id: attachment.attachment_id,
                    attachment_gen: attachment.attachment_gen,
                    owner_epoch,
                    keys: vec![TerminalKey::Bytes(keys.to_vec())],
                })
                .await?;
            let SyscallReply::Sent(receipt) = reply else {
                return Err(invalid_reply());
            };
            require_delivery(receipt)?;
        }
        if bytes.is_empty() || detach.is_some() {
            return Ok(AttachEnd::Detached);
        }
    }
}

async fn watch_terminal_size(
    interactive: bool,
    client: &OctoiiClient,
    attachment: &TerminalAttachment,
) -> Result<AttachEnd> {
    if !interactive {
        return future::pending().await;
    }
    let mut changes = signal(SignalKind::window_change())?;
    while changes.recv().await.is_some() {
        resize_to_terminal(client, attachment).await?;
    }
    Ok(AttachEnd::Ended)
}

async fn resize_to_terminal(
    client: &OctoiiClient,
    attachment: &TerminalAttachment,
) -> Result<bool> {
    let size = crate::tty::size(io::stdout())?;
    if !size.is_valid() || size == attachment.size {
        return Ok(false);
    }
    let owner_epoch = attachment.owner_epoch.ok_or_else(invalid_reply)?;
    let reply = client
        .call_syscall(Syscall::Resize {
            target: attachment.target,
            session: attachment.session,
            attachment_id: attachment.attachment_id,
            attachment_gen: attachment.attachment_gen,
            owner_epoch,
            size,
        })
        .await?;
    match reply {
        SyscallReply::Ack => Ok(true),
        _ => Err(invalid_reply()),
    }
}
