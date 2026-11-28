use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use octoii_client::{DeviceId, ReadProfile};

use crate::{Result, connect, init};

#[derive(Args)]
pub(crate) struct Devices {
    #[command(subcommand)]
    command: Option<DeviceCommand>,
}

#[derive(Subcommand)]
enum DeviceCommand {
    /// Create device keys and print a signed enrollment request.
    Request {
        #[arg(long)]
        name: String,
    },
    /// Approve a signed request and print a grant sealed to that device.
    Add {
        request: PathBuf,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Import a device grant using a verified account authority fingerprint.
    Join {
        grant: PathBuf,
        #[arg(long, value_parser = parse_device_id)]
        authority: DeviceId,
    },
    /// Reissue a device grant containing current rosters and key envelopes.
    Export {
        #[arg(value_parser = parse_device_id)]
        device: DeviceId,
    },
    /// Revoke a device and advance the key epoch of its scopes.
    Revoke {
        #[arg(value_parser = parse_device_id)]
        device: DeviceId,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Submit the local account's current signed rosters to a hub.
    Publish { endpoint: String },
    /// Display the public key used to verify signed rosters.
    Authority,
    /// Write a binary Siphon roster to standard output for hub provisioning.
    Roster {
        thread_id: Option<String>,
        #[arg(long, conflicts_with = "thread_id")]
        memory: bool,
    },
}

pub(crate) fn parse_device_id(input: &str) -> std::result::Result<DeviceId, String> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(input, &mut bytes)
        .map_err(|_| "expected a 64-character hexadecimal device ID".to_owned())?;
    Ok(DeviceId(bytes))
}

impl Devices {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        match self.command {
            Some(DeviceCommand::Request { name }) => init::request_device(directory, name)?,
            Some(DeviceCommand::Join { grant, authority }) => {
                init::join_device(directory, &grant, authority).await?
            }
            Some(DeviceCommand::Add { request, hub }) => {
                let request = serde_json::from_slice(&std::fs::read(request)?)?;
                let runtime = connect(directory).await?;
                let grant = runtime.add_device(request).await?;
                if let Some(hub) = hub {
                    runtime.publish_rosters(&hub).await?;
                }
                println!("{}", serde_json::to_string(&grant)?);
            }
            Some(DeviceCommand::Revoke { device, hub }) => {
                let runtime = connect(directory).await?;
                runtime.revoke_device(device).await?;
                if let Some(hub) = hub {
                    runtime.publish_rosters(&hub).await?;
                }
            }
            Some(DeviceCommand::Export { device }) => {
                let grant = connect(directory).await?.export_device(device).await?;
                println!("{}", serde_json::to_string(&grant)?);
            }
            Some(DeviceCommand::Publish { endpoint }) => {
                connect(directory).await?.publish_rosters(&endpoint).await?;
            }
            Some(DeviceCommand::Authority) => {
                let profile = ReadProfile::open(directory).await?;
                println!("{}", hex::encode(profile.authority_id().0));
            }
            Some(DeviceCommand::Roster { thread_id, memory }) => {
                let profile = ReadProfile::open(directory).await?;
                let id = match (thread_id, memory) {
                    (Some(thread), _) => profile.thread(&thread).await?.scope_id,
                    (None, true) => octoii_core::memory::memory_scope_id(profile.authority_id()),
                    (None, false) => profile.catalog_id(),
                };
                io::stdout()
                    .lock()
                    .write_all(&profile.roster(id)?.encode()?)?;
            }
            None => {
                for device in ReadProfile::open(directory).await?.devices().await? {
                    println!(
                        "{}\t{}\t{}",
                        hex::encode(device.id.0),
                        device.name,
                        device.os
                    );
                }
            }
        }
        Ok(())
    }
}
