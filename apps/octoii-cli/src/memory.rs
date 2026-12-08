use std::{
    io::{self, Read},
    path::Path,
};

use clap::{Args, Subcommand};
use {
    octoii_core::WorkspaceId,
    octoii_core::memory::{
        BODY_LIMIT, MemoryContext, MemoryDraft, MemoryReply, MemoryRequest, MemoryScope,
        MemorySummary,
    },
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

#[derive(Args)]
pub(crate) struct MemoryArgs {
    /// Emit a structured JSON result.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct ContextArgs {
    /// Use the scope visible from this registered workspace.
    #[arg(long)]
    workspace: Option<WorkspaceId>,
    /// Select one exact scope: global, repo:<fingerprint>, or workspace:<id>.
    #[arg(long, value_parser = scope)]
    scope: Option<MemoryScope>,
}

impl From<ContextArgs> for MemoryContext {
    fn from(value: ContextArgs) -> Self {
        Self {
            workspace: value.workspace,
            scope: value.scope,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Show the exact scope names available in a workspace.
    Scopes {
        #[arg(long)]
        workspace: Option<WorkspaceId>,
    },
    /// List note titles, tags, and scope.
    List {
        #[command(flatten)]
        context: ContextArgs,
        #[arg(long)]
        include_archived: bool,
    },
    /// Search visible notes locally by keyword.
    Search {
        query: String,
        #[command(flatten)]
        context: ContextArgs,
        #[arg(long)]
        include_archived: bool,
    },
    /// Read the full Markdown body and record a hit.
    Get {
        id: String,
        #[command(flatten)]
        context: ContextArgs,
    },
    /// Create or replace a note in an exact scope.
    Set {
        id: String,
        #[arg(long, value_parser = scope)]
        scope: MemoryScope,
        #[arg(long)]
        title: String,
        #[arg(long, required_unless_present = "stdin", conflicts_with = "stdin")]
        body: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long)]
        pinned: bool,
    },
    /// Remove a note in an exact scope.
    Rm {
        id: String,
        #[arg(long, value_parser = scope)]
        scope: MemoryScope,
    },
    /// Archive a note or restore it with --restore.
    Archive {
        id: String,
        #[arg(long, value_parser = scope)]
        scope: MemoryScope,
        #[arg(long)]
        restore: bool,
    },
}

impl MemoryArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        let show_body = matches!(self.command, Command::Get { .. });
        let request = match self.command {
            Command::Scopes { workspace } => MemoryRequest::Scopes { workspace },
            Command::List {
                context,
                include_archived,
            } => MemoryRequest::List {
                context: context.into(),
                include_archived,
            },
            Command::Search {
                context,
                query,
                include_archived,
            } => MemoryRequest::Search {
                context: context.into(),
                query,
                include_archived,
            },
            Command::Get { id, context } => MemoryRequest::Get {
                context: context.into(),
                id,
            },
            Command::Set {
                id,
                scope,
                title,
                body,
                stdin,
                tags,
                pinned,
            } => {
                let body = if stdin {
                    read_body()?
                } else {
                    body.unwrap_or_default()
                };
                MemoryRequest::Set {
                    note: MemoryDraft {
                        id,
                        scope,
                        pinned,
                        title,
                        body,
                        tags,
                    },
                }
            }
            Command::Rm { id, scope } => MemoryRequest::Remove { scope, id },
            Command::Archive { id, scope, restore } => MemoryRequest::Archive {
                scope,
                id,
                archived: !restore,
            },
        };
        let client = crate::commands::client(directory).await?;
        let SyscallReply::Memory(reply) = client.call_syscall(Syscall::Memory { request }).await?
        else {
            return Err(io::Error::other("unexpected Memory reply").into());
        };
        if self.json {
            println!("{}", serde_json::to_string(&reply)?);
            return Ok(());
        }
        match reply {
            MemoryReply::Notes(notes) => notes.iter().for_each(print_summary),
            MemoryReply::Note { note, .. } if show_body => println!("{}", note.body),
            MemoryReply::Note { note, .. } => {
                println!("{}\t{}", scope_selector(note.scope), note.id)
            }
            MemoryReply::Ack => {}
            MemoryReply::Scopes(scopes) => {
                for scope in scopes {
                    println!("{}", scope_selector(scope));
                }
            }
        }
        Ok(())
    }
}

fn read_body() -> io::Result<String> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take((BODY_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > BODY_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "memory body exceeds 2 KiB",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "memory body must be UTF-8"))
}

fn scope(value: &str) -> Result<MemoryScope, String> {
    match value.split_once(':') {
        None if value == "global" => Ok(MemoryScope::Global),
        Some(("repo", id)) => id
            .parse()
            .map(MemoryScope::Repo)
            .map_err(|_| "invalid repo fingerprint".into()),
        Some(("workspace", id)) => id
            .parse()
            .map(MemoryScope::Workspace)
            .map_err(|_| "invalid workspace id".into()),
        _ => Err("use global, repo:<fingerprint>, or workspace:<id>".into()),
    }
}

fn print_summary(note: &MemorySummary) {
    let scope = scope_selector(note.scope);
    let marker = if note.archived_at_ms.is_some() {
        " [archived]"
    } else if note.pinned {
        " [pinned]"
    } else {
        ""
    };
    let tags = if note.tags.is_empty() {
        String::new()
    } else {
        format!(" ({})", note.tags.join(", "))
    };
    println!("{}\t{}\t{}{}{}", note.id, scope, note.title, tags, marker);
}

fn scope_selector(scope: MemoryScope) -> String {
    match scope {
        MemoryScope::Global => "global".into(),
        MemoryScope::Repo(repo) => format!("repo:{repo}"),
        MemoryScope::Workspace(workspace) => format!("workspace:{workspace}"),
    }
}
