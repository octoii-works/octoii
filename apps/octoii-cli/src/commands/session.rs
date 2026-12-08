use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use octoii_core::{SessionId, WorkspaceId};
use octoii_protocol::syscall::{Syscall, SyscallReply};

use super::{client, invalid_reply, print_json, workspace};
use crate::Result;

#[derive(Args)]
pub(crate) struct SessionArgs {
    #[command(subcommand)]
    command: SessionCommand,
}

#[derive(Subcommand)]
enum SessionCommand {
    /// List sessions visible to the caller.
    List,
    /// Inspect a session.
    Read { session: SessionId },
    /// Relocate a Workspace after its active Procs have settled.
    RelocateWorkspace {
        workspace: WorkspaceId,
        destination: PathBuf,
    },
    /// Create a session and print its ID.
    Create {
        /// Registered workspace ID or local path to register.
        #[arg(long, value_name = "PATH_OR_ID")]
        workspace: PathBuf,
        /// Register a local checkout under an exact shared Workspace ID.
        #[arg(long)]
        workspace_id: Option<WorkspaceId>,
        #[arg(long)]
        title: Option<String>,
    },
}

impl SessionArgs {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let client = client(directory).await?;
        match self.command {
            SessionCommand::List => match client.call_syscall(Syscall::SessionList).await? {
                SyscallReply::Sessions(sessions) => print_json(&sessions),
                _ => Err(invalid_reply()),
            },
            SessionCommand::Read { session } => {
                match client
                    .call_syscall(Syscall::SessionRead { session })
                    .await?
                {
                    SyscallReply::Session(record) => print_json(&record),
                    _ => Err(invalid_reply()),
                }
            }
            SessionCommand::RelocateWorkspace {
                workspace,
                destination,
            } => workspace::relocate(&client, workspace, destination).await,
            SessionCommand::Create {
                workspace,
                workspace_id,
                title,
            } => {
                let title = title.unwrap_or_else(|| "Untitled session".into());
                let workspace =
                    workspace::resolve_or_register(&client, workspace, workspace_id).await?;
                match client
                    .call_syscall(Syscall::SessionCreate { workspace, title })
                    .await?
                {
                    SyscallReply::Session(record) => {
                        println!("{}", record.id);
                        Ok(())
                    }
                    _ => Err(invalid_reply()),
                }
            }
        }
    }
}
