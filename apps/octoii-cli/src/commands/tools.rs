//! Invoke registered tools and manage declarations' transport credentials.

use std::{
    io::{self, Read},
    path::Path,
};

use clap::{Args, Subcommand};
use octoii_core::{SessionId, WorkspaceId};
use octoii_protocol::{
    config::SecretRef,
    config_rpc::ConfigRequest,
    settings::ProviderKey,
    tools::{McpServerId, ToolId, ToolRequest},
};
use serde_json::Value;

#[derive(Args)]
pub(crate) struct DoArgs {
    #[arg(long)]
    session: Option<SessionId>,
    #[arg(long)]
    json: bool,
    tool: ToolId,
    #[arg(default_value = "{}")]
    arguments: String,
}

impl DoArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        let arguments: Value = serde_json::from_str(&self.arguments)?;
        let client = super::client(directory).await?;
        let result = client
            .tool(ToolRequest::Run {
                session: self.session,
                tool: self.tool,
                arguments_json: arguments.to_string(),
            })
            .await?;
        print_json(&result.json, self.json)
    }
}

#[derive(Args)]
pub(crate) struct McpArgs {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: McpCommand,
}

#[derive(Subcommand)]
enum McpCommand {
    /// List the configured MCP servers and any pending workspace review.
    List {
        #[arg(long)]
        workspace: Option<WorkspaceId>,
    },
    /// Approve the exact workspace declaration shown by config check.
    Approve {
        #[arg(long)]
        workspace: WorkspaceId,
        #[arg(long)]
        digest: String,
    },
    /// Read a transport credential from standard input into the local credential store.
    SetSecret {
        #[arg(long)]
        workspace: Option<WorkspaceId>,
        server: McpServerId,
        reference: SecretRef,
    },
    /// Remove the credential from its exact server configuration slot.
    RemoveSecret {
        #[arg(long)]
        workspace: Option<WorkspaceId>,
        server: McpServerId,
        reference: SecretRef,
    },
}

impl McpArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        let request = match self.command {
            McpCommand::List { workspace } => ToolRequest::McpList { workspace },
            McpCommand::Approve { workspace, digest } => {
                let mut expected = [0; 32];
                hex::decode_to_slice(digest, &mut expected).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "expected a 64-digit hex digest",
                    )
                })?;
                let client = super::client(directory).await?;
                let snapshot = client
                    .config(ConfigRequest::ApproveWorkspace {
                        workspace,
                        digest: expected,
                    })
                    .await?;
                return print_json(&snapshot.effective_json, self.json);
            }
            McpCommand::SetSecret {
                workspace,
                server,
                reference,
            } => ToolRequest::McpSecret {
                workspace,
                server,
                reference,
                value: Some(read_secret()?),
            },
            McpCommand::RemoveSecret {
                workspace,
                server,
                reference,
            } => ToolRequest::McpSecret {
                workspace,
                server,
                reference,
                value: None,
            },
        };
        let client = super::client(directory).await?;
        print_json(&client.tool(request).await?.json, self.json)
    }
}

fn read_secret() -> io::Result<ProviderKey> {
    let mut secret = ProviderKey(String::new());
    io::stdin()
        .lock()
        .take(4099)
        .read_to_string(&mut secret.0)?;
    let line = secret.0.strip_suffix('\n').unwrap_or(&secret.0);
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.is_empty() || line.len() > 4096 || line.contains(['\r', '\n', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected one nonempty credential line at most 4096 bytes",
        ));
    }
    let len = line.len();
    secret.0.truncate(len);
    Ok(secret)
}

fn print_json(json: &str, compact: bool) -> crate::Result<()> {
    let value: Value = serde_json::from_str(json)?;
    if compact {
        println!("{}", serde_json::to_string(&value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}
