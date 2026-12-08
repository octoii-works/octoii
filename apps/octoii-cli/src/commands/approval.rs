use std::{
    fs::OpenOptions,
    io::{self, Write},
};

use octoii_client::client::OctoiiClient;
use octoii_protocol::syscall::{Syscall, SyscallReply};

use super::{invalid_reply, print_json};
use crate::Result;

pub(super) async fn decide(client: &OctoiiClient, ticket: String, approved: bool) -> Result<()> {
    let review = match client
        .call_syscall(Syscall::ReviewApproval {
            ticket: ticket.clone(),
        })
        .await?
    {
        SyscallReply::ApprovalReview(review) => review,
        _ => return Err(invalid_reply()),
    };
    let mut tty = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    let decision = if approved { "approve" } else { "deny" };
    writeln!(tty, "Ticket {ticket} for {:?}", review.ticket.target)?;
    writeln!(tty, "Input: {:?}", review.text)?;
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
