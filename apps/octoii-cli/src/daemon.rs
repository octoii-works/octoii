use clap::{Args, Subcommand};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Args)]
pub(crate) struct DaemonArgs {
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
                octoii_daemon::Daemon::new(profile).run().await?;
            }
            Some(DaemonCommand::Status) => {
                match tokio::net::UnixStream::connect(
                    directory.join(octoii_client::proc_os::SOCKET_NAME),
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
                octoii_client::launchd::install(directory, &launcher()?)?;
            }
            #[cfg(target_os = "macos")]
            Some(DaemonCommand::Uninstall) => octoii_client::launchd::uninstall()?,
        }
        Ok(())
    }
}

pub(crate) fn launcher() -> io::Result<PathBuf> {
    std::env::var_os("OCTOII_DAEMON")
        .map(PathBuf::from)
        .map_or_else(std::env::current_exe, Ok)
}
