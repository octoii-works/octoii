//! Read and validate the resident's declarative configuration.

use std::{io, path::Path};

use clap::{Args, Subcommand};
use octoii_core::WorkspaceId;
use octoii_protocol::{
    config::JSON_SCHEMA,
    config_rpc::{ConfigRequest, ConfigSnapshot},
};
use serde_json::{Value, json};

#[derive(Args)]
pub(crate) struct ConfigArgs {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Show the active configuration and any pending workspace review.
    Show {
        #[arg(long)]
        workspace: Option<WorkspaceId>,
    },
    /// Validate a candidate configuration.
    Check {
        #[arg(long)]
        workspace: Option<WorkspaceId>,
    },
    /// Validate and activate the configuration.
    Reload {
        #[arg(long)]
        workspace: Option<WorkspaceId>,
    },
    /// Approve the exact checked workspace configuration.
    Approve {
        #[arg(long)]
        workspace: WorkspaceId,
        #[arg(long)]
        digest: String,
    },
    /// Print the JSON schema for octoii.jsonc.
    Schema,
}

impl ConfigArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        let request = match self.command {
            ConfigCommand::Show { workspace } => ConfigRequest::Get { workspace },
            ConfigCommand::Check { workspace } => ConfigRequest::Check { workspace },
            ConfigCommand::Reload { workspace } => ConfigRequest::Reload { workspace },
            ConfigCommand::Approve { workspace, digest } => {
                let mut decoded = [0; 32];
                hex::decode_to_slice(digest, &mut decoded).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "expected a 64-digit hex digest",
                    )
                })?;
                ConfigRequest::ApproveWorkspace {
                    workspace,
                    digest: decoded,
                }
            }
            ConfigCommand::Schema => {
                println!("{}", JSON_SCHEMA.trim_end());
                return Ok(());
            }
        };
        let client = crate::commands::client(directory).await?;
        let snapshot = client.config(request).await?;
        let output = snapshot_json(&snapshot)?;
        if self.json {
            println!("{}", serde_json::to_string(&output)?);
        } else {
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Ok(())
    }
}

fn snapshot_json(snapshot: &ConfigSnapshot) -> io::Result<Value> {
    let parse = |document: &str| {
        serde_json::from_str::<Value>(document).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "daemon returned an invalid configuration snapshot",
            )
        })
    };
    let pending = snapshot
        .pending
        .as_ref()
        .map(|review| {
            Ok::<_, io::Error>(json!({
                "workspace": review.workspace,
                "digest": hex::encode(review.digest),
                "candidate": parse(&review.candidate_json)?,
            }))
        })
        .transpose()?;
    Ok(json!({
        "workspace": snapshot.workspace,
        "digest": hex::encode(snapshot.digest),
        "effective": parse(&snapshot.effective_json)?,
        "pending": pending,
    }))
}
