use clap::{Args, Subcommand};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Args)]
pub(crate) struct DaemonArgs {
    /// Relay URL for the authenticated exec tunnel. May be repeated.
    #[arg(long, value_name = "URL")]
    exec_relay: Vec<String>,
    #[command(subcommand)]
    command: Option<DaemonCommand>,
}

#[derive(Subcommand)]
enum DaemonCommand {
    Status,
    #[cfg(target_os = "macos")]
    Install,
    #[cfg(target_os = "macos")]
    Uninstall,
}

impl DaemonArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        match self.command {
            None => {
                let profile = octoii_runtime::LocalProfile::open(directory).await?;
                let relays = self
                    .exec_relay
                    .iter()
                    .map(|url| url.parse())
                    .collect::<Result<_, _>>()?;
                octoii_daemon::Daemon::new(profile)
                    .with_exec_relays(relays)
                    .run()
                    .await?;
            }
            Some(DaemonCommand::Status) => {
                match tokio::net::UnixStream::connect(
                    directory.join(octoii_client::rpc::SOCKET_NAME),
                )
                .await
                {
                    Ok(_) => println!("Daemon running"),
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        println!("Daemon stopped")
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            #[cfg(target_os = "macos")]
            Some(DaemonCommand::Install) => {
                octoii_runtime::LocalProfile::open(directory).await?;
                crate::launchd::install(directory, &launcher()?)?;
            }
            #[cfg(target_os = "macos")]
            Some(DaemonCommand::Uninstall) => crate::launchd::uninstall()?,
        }
        Ok(())
    }
}

pub(crate) fn launcher() -> io::Result<PathBuf> {
    std::env::var_os("OCTOII_DAEMON")
        .map(PathBuf::from)
        .map_or_else(std::env::current_exe, Ok)
}
