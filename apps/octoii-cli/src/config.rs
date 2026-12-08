use std::{
    io::{self, Read},
    path::Path,
};

use clap::{Args, Subcommand};
use octoii_client::client::RpcClientError;
use octoii_protocol::{
    config::{CheckedConfig, MAX_SOURCE_BYTES},
    rpc::RpcError,
    syscall::{Syscall, SyscallReply},
};
use {octoii_core::GateError, octoii_protocol::approval::ApprovalRequest};

#[derive(Args)]
pub(crate) struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Check the resident script graph and generate TypeScript declarations.
    Check {
        #[arg(long)]
        json: bool,
    },
    /// Submit a TypeScript source from stdin for operator review.
    Edit {
        path: String,
        #[arg(long = "stdin", required = true)]
        _stdin: bool,
    },
    /// Submit removal of a script for operator review.
    Remove { path: String },
    #[command(hide = true)]
    Approved,
    #[command(hide = true)]
    Approve { digest: String },
    #[command(hide = true)]
    ReviewTicket { ticket: String },
    #[command(hide = true)]
    ApproveTicket { ticket: String, digest: String },
}

impl ConfigArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        match self.command {
            ConfigCommand::Check { json } => {
                let client = crate::commands::client(directory).await?;
                let reply = client
                    .call_syscall(Syscall::CheckConfig {
                        write_declarations: true,
                    })
                    .await?;
                let SyscallReply::CheckedConfig(checked) = reply else {
                    return Err(io::Error::other("unexpected config check reply").into());
                };
                if json {
                    println!(
                        "{}",
                        serde_json::to_string(&CheckedSummary::from(checked.as_ref()))?
                    );
                } else {
                    println!(
                        "{} shortcuts, {} pickers, {} schedules",
                        checked.shortcuts.len(),
                        checked.pickers.len(),
                        checked.schedules.len()
                    );
                }
            }
            ConfigCommand::Edit { path, .. } => {
                let mut source = String::new();
                io::stdin()
                    .lock()
                    .take((MAX_SOURCE_BYTES + 1) as u64)
                    .read_to_string(&mut source)?;
                if source.len() > MAX_SOURCE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "script source exceeds 64 KiB",
                    )
                    .into());
                }
                edit(directory, path, Some(source)).await?;
            }
            ConfigCommand::Remove { path } => edit(directory, path, None).await?,
            ConfigCommand::Approved => {
                let client = crate::commands::existing_client(directory)?;
                let SyscallReply::ApprovedConfig(data) =
                    client.call_syscall(Syscall::ApprovedConfig).await?
                else {
                    return Err(io::Error::other("unexpected approved config reply").into());
                };
                match data {
                    Some(data) => io::Write::write_all(&mut io::stdout().lock(), &data)?,
                    None => println!("null"),
                }
            }
            ConfigCommand::Approve { digest } => {
                let mut approved = [0; 32];
                hex::decode_to_slice(digest, &mut approved)?;
                let client = crate::commands::existing_client(directory)?;
                let reply = client
                    .call_syscall(Syscall::ApproveConfig { digest: approved })
                    .await?;
                if reply != SyscallReply::Ack {
                    return Err(io::Error::other("unexpected config approval reply").into());
                }
            }
            ConfigCommand::ReviewTicket { ticket } => {
                println!(
                    "{}",
                    serde_json::to_string(&review_ticket(directory, &ticket).await?)?
                );
            }
            ConfigCommand::ApproveTicket { ticket, digest } => {
                let mut review_digest = [0; 32];
                hex::decode_to_slice(digest, &mut review_digest)?;
                let review = review_ticket(directory, &ticket).await?;
                if review.ticket.review_digest() != review_digest {
                    return Err(GateError::Unauthorized.into());
                }
                let client = crate::commands::existing_client(directory)?;
                let result = client
                    .call_syscall(Syscall::DecideApproval {
                        ticket,
                        approved: true,
                        review_digest,
                    })
                    .await?;
                if result != SyscallReply::Ack {
                    return Err(io::Error::other("unexpected script decision reply").into());
                }
            }
        }
        Ok(())
    }
}

async fn review_ticket(directory: &Path, ticket: &str) -> crate::Result<ApprovalRequest> {
    let client = crate::commands::existing_client(directory)?;
    let SyscallReply::ScriptApprovalReview(review) = client
        .call_syscall(Syscall::ReviewApproval {
            ticket: ticket.into(),
        })
        .await?
    else {
        return Err(
            GateError::InvalidRequest("expected a script edit approval ticket".into()).into(),
        );
    };
    if !review.matches_ticket() {
        return Err(GateError::Unauthorized.into());
    }
    Ok(review)
}

async fn edit(directory: &Path, path: String, contents: Option<String>) -> crate::Result<()> {
    let client = crate::commands::client(directory).await?;
    match client
        .call_syscall(Syscall::ScriptEdit { path, contents })
        .await
    {
        Ok(SyscallReply::Ack) => Ok(()),
        Ok(_) => Err(io::Error::other("unexpected script edit reply").into()),
        Err(RpcClientError::Remote(error)) => match *error {
            RpcError::Gate(GateError::ProcBlocked {
                ticket_id: Some(ticket_id),
            }) => {
                println!(
                    "{}",
                    serde_json::json!({"state": "blocked", "ticket_id": ticket_id})
                );
                Err(crate::CommandExit(2).into())
            }
            error => Err(error.into()),
        },
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn managed_invocation() -> bool {
    [
        "OCTOII_SOCK",
        "OCTOII_TOKEN",
        "OCTOII_PROC_ID",
        "OCTOII_SESSION_ID",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some())
}

#[derive(serde::Serialize)]
struct CheckedSummary {
    digest: String,
    shortcuts: usize,
    pickers: usize,
    schedules: usize,
}

impl From<&CheckedConfig> for CheckedSummary {
    fn from(config: &CheckedConfig) -> Self {
        Self {
            digest: hex::encode(config.digest),
            shortcuts: config.shortcuts.len(),
            pickers: config.pickers.len(),
            schedules: config.schedules.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn config_edit_requires_explicit_stdin() {
        assert!(crate::Cli::try_parse_from(["octoii", "config", "edit", "init.ts"]).is_err());
        assert!(
            crate::Cli::try_parse_from(["octoii", "config", "edit", "init.ts", "--stdin"]).is_ok()
        );
        assert!(crate::Cli::try_parse_from(["octoii", "config", "remove", "init.ts"]).is_ok());
    }
}
