use clap::{Args, Subcommand};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(target_os = "linux")]
mod systemd;
#[cfg(target_os = "linux")]
mod unlock;
#[cfg(target_os = "linux")]
pub(crate) use unlock::{UNLOCK_SOCKET, input_key};

#[cfg(target_os = "linux")]
pub(crate) fn stage_linux_service_key(directory: &Path, key: &[u8; 32]) -> io::Result<()> {
    let sealed = octoii_runtime::profile::linux::seal_service_key(key)?;
    systemd::stage_key(directory, &sealed)
}

#[derive(Args)]
pub(crate) struct DaemonArgs {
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
    #[command(subcommand)]
    command: Option<DaemonCommand>,
}

#[derive(Subcommand)]
enum DaemonCommand {
    Status,
    #[cfg(target_os = "macos")]
    Install,
    #[cfg(target_os = "linux")]
    Install {
        /// Wait for an explicit daemon unlock instead of loading a systemd credential.
        #[arg(long, conflicts_with = "unlock_key_stdin")]
        manual_unlock: bool,
        /// Read the 64-hex-digit profile key from standard input.
        #[arg(long)]
        unlock_key_stdin: bool,
    },
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Uninstall,
    #[cfg(target_os = "linux")]
    Unlock {
        /// Read the 64-hex-digit profile key from standard input.
        #[arg(long)]
        unlock_key_stdin: bool,
    },
}

impl DaemonArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        if self.pin_endpoint.is_some() && self.command.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--pin-endpoint is a daemon startup option",
            )
            .into());
        }
        match self.command {
            None => {
                #[cfg(target_os = "linux")]
                let (_bootstrap, credentials) =
                    unlock::prepare(directory, self.systemd_credential).await?;
                #[cfg(target_os = "macos")]
                let credentials = crate::credentials::OsCredentialStore::selected();
                let profile =
                    octoii_runtime::LocalProfile::open(directory, Arc::new(credentials)).await?;
                let relays = if self.no_relay {
                    Vec::new()
                } else {
                    self.exec_relay
                        .iter()
                        .map(|url| url.parse())
                        .collect::<Result<_, _>>()?
                };
                octoii_daemon::Daemon::new(profile)
                    .with_exec_relays(relays)
                    .with_publish_pin(self.pin_endpoint)
                    .run()
                    .await?;
            }
            Some(DaemonCommand::Status) => {
                match tokio::net::UnixStream::connect(
                    directory.join(octoii_protocol::rpc::SOCKET_NAME),
                )
                .await
                {
                    Ok(_) => {
                        #[cfg(any(target_os = "macos", target_os = "linux"))]
                        {
                            use octoii_protocol::syscall::{Syscall, SyscallReply};
                            let client = match crate::commands::existing_client(directory) {
                                Ok(client) => client,
                                Err(error)
                                    if error.downcast_ref::<io::Error>().is_some_and(|error| {
                                        error.kind() == io::ErrorKind::NotFound
                                    }) =>
                                {
                                    println!("Daemon starting");
                                    return Ok(());
                                }
                                Err(error) => return Err(error),
                            };
                            let status = client.call_syscall(Syscall::HostStatus).await?;
                            let SyscallReply::HostStatus(status) = status else {
                                return Err(io::Error::other("unexpected resident status").into());
                            };
                            println!(
                                "Daemon running and unlocked, {} working Procs",
                                status.working
                            );
                            for peer in status.peers {
                                let connection = if peer.online { "online" } else { "offline" };
                                println!("{} {connection}", peer.name);
                            }
                        }
                        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                        println!("Daemon running");
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        #[cfg(target_os = "linux")]
                        let waiting = unlock::waiting(directory).await;
                        #[cfg(not(target_os = "linux"))]
                        let waiting = false;
                        println!(
                            "{}",
                            if waiting {
                                "Daemon waiting for unlock"
                            } else {
                                "Daemon stopped"
                            }
                        );
                    }
                    Err(error) => return Err(error.into()),
                }
                #[cfg(target_os = "linux")]
                systemd::status(directory)?;
            }
            #[cfg(target_os = "macos")]
            Some(DaemonCommand::Install) => {
                let credentials = crate::credentials::OsCredentialStore::selected();
                octoii_runtime::LocalProfile::open(directory, Arc::new(credentials)).await?;
                crate::launchd::install(directory, &launcher()?)?;
            }
            #[cfg(target_os = "macos")]
            Some(DaemonCommand::Uninstall) => crate::launchd::uninstall()?,
            #[cfg(target_os = "linux")]
            Some(DaemonCommand::Install {
                manual_unlock,
                unlock_key_stdin,
            }) => {
                use octoii_runtime::profile::linux;
                linux::check_encrypted_profile(directory)?;
                let key = (!manual_unlock)
                    .then(|| input_key(unlock_key_stdin))
                    .transpose()?;
                if let Some(key) = &key {
                    crate::credentials::OsCredentialStore::unlocked(key.clone())
                        .verify_profile(directory)?;
                }
                let sealed = key.as_deref().map(linux::seal_service_key).transpose()?;
                systemd::install(directory, &launcher()?, sealed.as_deref())?;
            }
            #[cfg(target_os = "linux")]
            Some(DaemonCommand::Uninstall) => systemd::uninstall(directory)?,
            #[cfg(target_os = "linux")]
            Some(DaemonCommand::Unlock { unlock_key_stdin }) => {
                unlock::submit(directory, unlock_key_stdin).await?
            }
        }
        Ok(())
    }
}

pub(crate) fn launcher() -> io::Result<PathBuf> {
    std::env::var_os("OCTOII_DAEMON")
        .map(PathBuf::from)
        .map_or_else(std::env::current_exe, Ok)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::Cli;

    #[test]
    fn daemon_no_relay_conflicts_with_relay_urls() {
        assert!(Cli::try_parse_from(["octoii", "daemon", "--no-relay"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "octoii",
                "daemon",
                "--no-relay",
                "--exec-relay",
                "https://relay.invalid"
            ])
            .is_err()
        );
    }

    #[test]
    fn daemon_accepts_a_direct_contact_pin_alongside_no_relay() {
        assert!(
            Cli::try_parse_from([
                "octoii",
                "daemon",
                "--no-relay",
                "--pin-endpoint",
                "host.test:4242",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["octoii", "daemon", "--pin-endpoint", ""]).is_err());
    }
}
