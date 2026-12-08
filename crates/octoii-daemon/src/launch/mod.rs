use std::{env, io, path::PathBuf, sync::Arc};

use clap::{Args, Parser, Subcommand};
use octoii_daemon::{Daemon, LocalProfile};
use octoii_protocol::release::BUILD_VERSION;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[derive(Parser)]
#[command(about = "Resident Octoii execution service", version = BUILD_VERSION)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Serve(Serve),
    #[cfg(target_os = "macos")]
    #[command(name = octoii_protocol::release::INIT_PROFILE_ENTRY, hide = true)]
    InitProfile {
        #[arg(long)]
        data_dir: PathBuf,
    },
}

#[derive(Args)]
struct Serve {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Relay URL for the authenticated exec tunnel. May be repeated.
    #[arg(long, value_name = "URL")]
    exec_relay: Vec<String>,
    /// Keep authenticated exec traffic off network relays.
    #[arg(long, conflicts_with = "exec_relay")]
    no_relay: bool,
    /// Publish this direct endpoint in the signed Host contact.
    #[arg(long, value_name = "HOST:PORT", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pin_endpoint: Option<String>,
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true)]
    systemd_credential: bool,
}

pub(super) fn run() -> io::Result<()> {
    let mut arguments = env::args_os().skip(1);
    if arguments
        .next()
        .is_some_and(|argument| argument == "__term-holder")
    {
        return octoii_daemon::run_term_holder_entry(arguments);
    }

    match Arguments::parse().command {
        Command::Serve(serve) => serve.run(),
        #[cfg(target_os = "macos")]
        Command::InitProfile { data_dir } => macos::initialize(&data_dir),
    }
}

impl Serve {
    #[tokio::main(flavor = "current_thread")]
    async fn run(self) -> io::Result<()> {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(io::stderr)
            .with_ansi(false)
            .init();
        let directory = self
            .data_dir
            .or_else(|| env::var_os("OCTOII_HOME").map(PathBuf::from))
            .or_else(|| env::home_dir().map(|home| home.join(".octoii")))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "could not locate the Octoii data directory",
                )
            })?;
        let relays = if self.no_relay {
            Vec::new()
        } else {
            self.exec_relay
                .iter()
                .map(|url| url.parse().map_err(io::Error::other))
                .collect::<io::Result<Vec<_>>>()?
        };
        #[cfg(target_os = "linux")]
        let (_bootstrap, credentials) = linux::prepare(&directory, self.systemd_credential).await?;
        #[cfg(target_os = "macos")]
        let public_identity = octoii_runtime::profile::keychain::read_host_identity(&directory)?;
        #[cfg(target_os = "macos")]
        let credentials = octoii_runtime::profile::keychain::OsCredentialStore::selected();
        let profile = LocalProfile::open(&directory, Arc::new(credentials)).await?;
        #[cfg(target_os = "macos")]
        if public_identity != profile.host_id() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "resident profile does not match its signed public identity",
            ));
        }
        Daemon::new(profile)
            .with_exec_relays(relays)
            .with_publish_pin(self.pin_endpoint)
            .run()
            .await
    }
}
