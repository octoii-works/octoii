use std::{
    env, io,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand, ValueEnum};
use octoii_core::{AccessMode, HostId, WorkspaceId};
use octoii_daemon::exec_peer;
use octoii_e2ee::XWingPublicKey;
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
    /// Print the public X-Wing recipient key as hex for peer grants.
    AgreementKey,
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
        /// Enrolled X-Wing public key printed by the peer.
        #[arg(long, value_parser = parse_agreement_key)]
        agreement_key: Box<XWingPublicKey>,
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
            PeerCommand::Identity => println!("{}", profile.host_id()),
            PeerCommand::AgreementKey => {
                println!("{}", hex::encode(profile.exec_agreement_key().as_bytes()))
            }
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
                agreement_key,
                ceiling,
            } => {
                profile.grant_exec_peer(
                    host,
                    *agreement_key,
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

fn parse_agreement_key(value: &str) -> Result<Box<XWingPublicKey>, String> {
    if value.len() != XWingPublicKey::ENCODED_LEN * 2 {
        return Err("incorrect X-Wing public key length".into());
    }
    let bytes = hex::decode(value).map_err(|error| error.to_string())?;
    XWingPublicKey::decode(&bytes)
        .map(Box::new)
        .map_err(|error| error.to_string())
}
