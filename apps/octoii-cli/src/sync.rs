use std::{io, net::SocketAddr, path::Path, time::Duration};

use clap::Args;
use octoii_client::{DeviceId, PeerTunnelConfig, RuntimeHandle};

use crate::{Result, connect, devices::parse_device_id};

#[derive(Args)]
pub(crate) struct Sync {
    #[arg(required_unless_present = "peer", conflicts_with = "peer")]
    endpoint: Option<String>,
    #[arg(long, value_name = "DEVICE_ID", value_parser = parse_device_id)]
    peer: Option<DeviceId>,
    #[arg(long = "relay", value_name = "URL", requires = "peer")]
    relays: Vec<String>,
    #[arg(long = "direct", value_name = "ADDR", requires = "peer")]
    direct_addrs: Vec<SocketAddr>,
    #[arg(long)]
    continuous: bool,
}

impl Sync {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let target = match (self.endpoint, self.peer) {
            (Some(endpoint), None) => {
                endpoint.parse::<octoii_client::SyncEndpoint>()?;
                SyncTarget::Hub(endpoint)
            }
            (None, Some(device)) => SyncTarget::Peer {
                device,
                addresses: PeerTunnelConfig {
                    relays: self.relays,
                    direct_addrs: self.direct_addrs,
                },
            },
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "select a hub endpoint or a peer",
                )
                .into());
            }
        };
        let runtime = connect(directory).await?;
        if self.continuous {
            tokio::select! {
                result = runtime_sync_loop(&runtime, &target) => result,
                interrupted = tokio::signal::ctrl_c() => interrupted.map_err(Into::into),
            }
        } else {
            target.sync(&runtime).await.map_err(Into::into)
        }
    }
}

enum SyncTarget {
    Hub(String),
    Peer {
        device: DeviceId,
        addresses: PeerTunnelConfig,
    },
}

impl SyncTarget {
    async fn sync(&self, runtime: &RuntimeHandle) -> octoii_client::Result<()> {
        match self {
            Self::Hub(endpoint) => runtime.sync_to(endpoint).await,
            Self::Peer { device, addresses } => runtime.sync_peer(*device, addresses.clone()).await,
        }
    }
}

async fn runtime_sync_loop(runtime: &RuntimeHandle, target: &SyncTarget) -> Result<()> {
    loop {
        match target.sync(runtime).await {
            Ok(()) => {}
            Err(error @ octoii_client::Error::InvalidSyncEndpoint) => return Err(error.into()),
            Err(error) => tracing::warn!(%error, "sync attempt failed"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Command, test_support::args};

    #[test]
    fn parses_key_addressed_tunnel_options() {
        let device = "31".repeat(32);
        let ip = "127.0.0.1:4200";
        let relay = "https://relay.example.invalid";
        let cli = args(
            Path::new("/tmp"),
            &["sync", "--peer", &device, "--relay", relay, "--direct", ip],
        );
        let Command::Sync(Sync {
            endpoint,
            peer,
            relays,
            direct_addrs,
            ..
        }) = cli.command
        else {
            panic!("expected peer sync");
        };
        assert_eq!(endpoint, None);
        assert_eq!(peer, Some(DeviceId([0x31; 32])));
        assert_eq!(relays, [relay]);
        assert_eq!(direct_addrs, [ip.parse::<SocketAddr>().unwrap()]);

        let hub = args(Path::new("/tmp"), &["sync", "tcp://127.0.0.1:4000"]);
        assert!(matches!(
            hub.command,
            Command::Sync(Sync {
                endpoint: Some(_),
                peer: None,
                ..
            })
        ));
        assert!(
            Cli::try_parse_from(["octoii", "sync", "tcp://127.0.0.1:4000", "--peer", &device])
                .is_err()
        );
    }
}
