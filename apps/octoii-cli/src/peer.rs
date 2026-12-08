use std::path::Path;

use clap::{Args, Subcommand, ValueEnum};
use {octoii_client::client::RpcClientError, octoii_protocol::rpc::RpcError};
use {
    octoii_core::{AccessMode, GateError, ProcHost, WorkspaceId},
    octoii_protocol::peer::{PeerChange, PeerReply, PeerRequest, PeerScope},
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

#[derive(Args)]
pub(crate) struct PeerArgs {
    #[command(subcommand)]
    command: PeerCommand,
}

#[derive(Subcommand)]
enum PeerCommand {
    /// Install a signed release over SSH and return the Host's enrollment invitation.
    Bootstrap {
        target: String,
        /// Name published in the new Host's signed contact.
        #[arg(long)]
        name: Option<String>,
        /// Maximum access for explicitly granted workspaces on the new Host.
        #[arg(long, value_enum)]
        ceiling: Option<Ceiling>,
        /// Use an ephemeral SSH unlock key for this daemon run. Restart leaves it locked.
        #[arg(long)]
        manual_unlock: bool,
    },
    /// Create a signed invitation valid for five minutes.
    Invite(GrantScope),
    /// Advance enrollment using a signed token supplied by the other operator.
    Join {
        token: String,
        /// Authentication code compared on the two Hosts.
        #[arg(long)]
        sas: Option<String>,
        #[command(flatten)]
        scope: GrantScope,
    },
    /// List enrolled and connected Hosts.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show the local Host, or an exact enrolled Host.
    Status { host: Option<ProcHost> },
    /// Set the execution ceiling for one workspace on an enrolled peer.
    Grant {
        host: ProcHost,
        workspace: WorkspaceId,
        #[arg(long, value_enum)]
        ceiling: Ceiling,
    },
    /// Replace an enrolled Host's signed contact using hex-encoded bytes.
    Route {
        host: ProcHost,
        #[arg(value_parser = contact_bytes)]
        contact: SignedContact,
    },
    /// Install a publisher-signed newer release on enrolled Hosts.
    Upgrade {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        host: Option<ProcHost>,
        #[arg(long)]
        all: bool,
    },
    /// Revoke all execution grants and disconnect the peer.
    Revoke { host: ProcHost },
}

#[derive(Args)]
struct GrantScope {
    /// Exact workspace allowed to accept execution from this peer. Repeat to grant more.
    #[arg(long = "workspace")]
    workspaces: Vec<WorkspaceId>,
    #[arg(long, value_enum, default_value = "ask")]
    ceiling: Ceiling,
}

impl From<GrantScope> for PeerScope {
    fn from(scope: GrantScope) -> Self {
        Self {
            workspaces: scope.workspaces,
            ceiling: scope.ceiling.into(),
        }
    }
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
        let plain_list = matches!(&self.command, PeerCommand::List { json: false });
        let request = match self.command {
            PeerCommand::Bootstrap {
                target,
                manual_unlock,
                name,
                ceiling,
            } => PeerRequest::Change(PeerChange::Bootstrap {
                target,
                manual_unlock,
                name,
                ceiling: ceiling.map(Into::into),
            }),
            PeerCommand::Invite(scope) => PeerRequest::Change(PeerChange::Invite {
                scope: scope.into(),
            }),
            PeerCommand::Join { token, sas, scope } => PeerRequest::Change(PeerChange::Join {
                token,
                sas,
                scope: scope.into(),
            }),
            PeerCommand::List { .. } => PeerRequest::List,
            PeerCommand::Status { host } => PeerRequest::Status { host },
            PeerCommand::Grant {
                host,
                workspace,
                ceiling,
            } => PeerRequest::Change(PeerChange::Grant {
                host,
                workspace,
                ceiling: ceiling.into(),
            }),
            PeerCommand::Route { host, contact } => PeerRequest::Change(PeerChange::Route {
                host,
                contact: contact.0,
            }),
            PeerCommand::Upgrade { host, all: _ } => {
                PeerRequest::Change(PeerChange::Upgrade { host })
            }
            PeerCommand::Revoke { host } => PeerRequest::Change(PeerChange::Revoke { host }),
        };
        let client = crate::commands::client(directory).await?;
        match client.call_syscall(Syscall::Peer { request }).await {
            Ok(SyscallReply::Peer(PeerReply::Hosts(profiles))) if plain_list => {
                for profile in profiles {
                    println!(
                        "{}\t{}\t{}",
                        profile.name,
                        profile.host_id,
                        if profile.online { "online" } else { "offline" },
                    );
                }
            }
            Ok(SyscallReply::Peer(reply)) => println!("{}", serde_json::to_string(&reply)?),
            Ok(_) => return Err(std::io::Error::other("unexpected peer reply").into()),
            Err(RpcClientError::Remote(error)) => match *error {
                RpcError::Gate(GateError::ProcBlocked {
                    ticket_id: Some(ticket),
                }) => {
                    println!(
                        "{}",
                        serde_json::json!({"state": "blocked", "ticket_id": ticket})
                    );
                    return Err(crate::CommandExit(2).into());
                }
                error => return Err(error.into()),
            },
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
}

#[derive(Clone)]
struct SignedContact(Vec<u8>);

fn contact_bytes(value: &str) -> Result<SignedContact, String> {
    if value.len() > 32 * 1024 {
        return Err("signed contact is too large".into());
    }
    hex::decode(value)
        .map(SignedContact)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn bootstrap_accepts_an_explicit_ssh_destination() {
        assert!(
            crate::Cli::try_parse_from([
                "octoii",
                "peer",
                "bootstrap",
                "ssh://operator@test.invalid:2202",
                "--name",
                "vps-tokyo",
                "--ceiling",
                "auto",
                "--manual-unlock",
            ])
            .is_ok()
        );
        assert!(crate::Cli::try_parse_from(["octoii", "peer", "bootstrap"]).is_err());
    }

    #[test]
    fn peer_list_accepts_explicit_json_output() {
        assert!(crate::Cli::try_parse_from(["octoii", "peer", "list", "--json"]).is_ok());
    }
}
