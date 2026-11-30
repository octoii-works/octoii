use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use octoii_client::{PeerTunnelConfig, ReadProfile};

use crate::{Result, connect};

#[derive(Args)]
pub(crate) struct Workspaces {
    #[command(subcommand)]
    command: Option<WorkspaceCommand>,
}

#[derive(Subcommand)]
enum WorkspaceCommand {
    /// Register a directory owned by this device.
    Add { path: PathBuf },
    /// Set local reachability for a registered remote workspace.
    Remote {
        workspace_id: String,
        #[arg(long = "relay", value_name = "URL")]
        relays: Vec<String>,
        #[arg(long = "direct", value_name = "ADDR")]
        direct_addrs: Vec<SocketAddr>,
    },
}

impl Workspaces {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        match self.command {
            Some(WorkspaceCommand::Add { path }) => {
                let path = std::path::absolute(path)?;
                let workspace = connect(directory).await?.register_workspace(path).await?;
                println!("{}", workspace.id);
            }
            Some(WorkspaceCommand::Remote {
                workspace_id,
                relays,
                direct_addrs,
            }) => {
                connect(directory)
                    .await?
                    .set_remote_workspace(
                        &workspace_id,
                        PeerTunnelConfig {
                            relays,
                            direct_addrs,
                        },
                    )
                    .await?;
            }
            None => {
                for workspace in ReadProfile::open(directory).await?.workspaces().await? {
                    for (host, checkout) in workspace.host_bindings {
                        println!(
                            "{}\t{}\t{}\t{}",
                            workspace.id,
                            hex::encode(host.0),
                            workspace.name,
                            checkout.root_path
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{Command, test_support::args};

    #[test]
    fn parses_remote_workspace_direct_address() {
        let ip = "127.0.0.1:4200";
        let cli = args(
            Path::new("/tmp"),
            &["workspaces", "remote", "workspace", "--direct", ip],
        );
        assert!(matches!(cli.command, Command::Workspaces(Workspaces {
            command: Some(WorkspaceCommand::Remote { workspace_id, direct_addrs, .. })
        }) if workspace_id == "workspace" && direct_addrs == [ip.parse::<SocketAddr>().unwrap()]));
    }
}
