use std::{
    env, io,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand, ValueEnum};
use octoii_core::proc_kernel::{AccessMode, HostId, WorkspaceId};
use octoii_daemon::exec_peer;
use octoii_runtime::{ExecPeerGrant, LocalProfile};

#[derive(Args)]
pub(crate) struct PeerArgs {
    #[command(subcommand)]
    command: PeerCommand,
}

#[derive(Subcommand)]
enum PeerCommand {
    /// Print this host's public identity to verify out of band.
    Identity,
    /// Export the local daemon's published tunnel contact as JSON.
    Address,
    /// Save a target's contact JSON and optionally give it a local name.
    Route {
        host: HostId,
        contact: PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Authorize a peer for an exact local workspace registration.
    Grant {
        host: HostId,
        workspace: WorkspaceId,
        generation: u64,
        #[arg(long, value_enum)]
        ceiling: Ceiling,
    },
    /// End authorization for a workspace or for every workspace on this peer.
    Revoke {
        host: HostId,
        #[arg(long)]
        workspace: Option<WorkspaceId>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Ceiling {
    ReadOnly,
    Ask,
    Auto,
    Full,
}

impl From<Ceiling> for AccessMode {
    fn from(value: Ceiling) -> Self {
        match value {
            Ceiling::ReadOnly => Self::ReadOnly,
            Ceiling::Ask => Self::Ask,
            Ceiling::Auto => Self::Auto,
            Ceiling::Full => Self::Full,
        }
    }
}

impl PeerArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        if env::var_os("OCTOII_TOKEN").is_some() || env::var_os("OCTOII_SOCK").is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer management requires a local operator",
            )
            .into());
        }
        let profile = LocalProfile::open(directory).await?;
        match self.command {
            PeerCommand::Identity => println!("{}", HostId(profile.device_id().0)),
            PeerCommand::Address => {
                println!(
                    "{}",
                    serde_json::to_string(&exec_peer::published_address(&profile)?)?
                );
            }
            PeerCommand::Route {
                host,
                contact,
                name,
            } => {
                exec_peer::set_route(&profile, host, &contact, name.as_deref())?;
            }
            PeerCommand::Grant {
                host,
                workspace,
                generation,
                ceiling,
            } => {
                profile.grant_exec_peer(
                    host,
                    ExecPeerGrant {
                        workspace,
                        generation,
                        ceiling: ceiling.into(),
                    },
                )?;
            }
            PeerCommand::Revoke { host, workspace } => profile.revoke_exec_peer(host, workspace)?,
        }
        Ok(())
    }
}
