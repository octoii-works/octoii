use std::{
    fs::OpenOptions,
    io::{self, Write},
};

use octoii_client::client::OctoiiClient;
use octoii_protocol::syscall::{Syscall, SyscallReply};

use super::{invalid_reply, print_json};
use crate::Result;

pub(super) async fn decide(client: &OctoiiClient, ticket: String, approved: bool) -> Result<()> {
    let (review, script) = match client
        .call_syscall(Syscall::ReviewApproval {
            ticket: ticket.clone(),
        })
        .await?
    {
        SyscallReply::ApprovalReview(review) => (review, false),
        SyscallReply::ScriptApprovalReview(review) => (review, true),
        _ => return Err(invalid_reply()),
    };
    let mut tty = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    let decision = if approved { "approve" } else { "deny" };
    writeln!(tty, "Ticket {ticket} for {:?}", review.ticket.target)?;
    if script {
        for line in review.text.lines() {
            let color = match line.as_bytes().first() {
                Some(b'+') => "\x1b[32m",
                Some(b'-') => "\x1b[31m",
                _ => "",
            };
            let mut escaped = String::new();
            for ch in line.chars() {
                if ch.is_control()
                    || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                {
                    escaped.extend(ch.escape_default());
                } else {
                    escaped.push(ch);
                }
            }
            writeln!(tty, "{color}{escaped}\x1b[0m")?;
        }
    } else {
        writeln!(tty, "Input: {:?}", review.text)?;
    }
    writeln!(tty, "Type {decision} to sign:")?;
    tty.flush()?;
    let mut confirmation = String::new();
    io::BufRead::read_line(&mut io::BufReader::new(tty), &mut confirmation)?;
    if confirmation.trim_end() != decision {
        return Err(io::Error::other("approval decision cancelled").into());
    }
    let review_digest = review.ticket.review_digest();
    match client
        .call_syscall(Syscall::DecideApproval {
            ticket,
            approved,
            review_digest,
        })
        .await?
    {
        SyscallReply::Ack => println!("Submitted for settlement"),
        SyscallReply::Peer(reply) => print_json(&reply)?,
        _ => return Err(invalid_reply()),
    }
    Ok(())
}
