use clap::{Args, Subcommand};
use std::{
    io,
    path::{Path, PathBuf},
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
    #[command(subcommand)]
    command: DaemonCommand,
}

#[derive(Subcommand)]
enum DaemonCommand {
    Start,
    Stop,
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

fn managed_invocation() -> bool {
    [
        "OCTOII_SOCK",
        "OCTOII_TOKEN",
        "OCTOII_PROC_ID",
        "OCTOII_SESSION_ID",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some())
}

impl DaemonArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        if !matches!(&self.command, DaemonCommand::Status) && managed_invocation() {
            return Err(octoii_core::GateError::Unauthorized.into());
        }
        match self.command {
            DaemonCommand::Start => start(directory).await?,
            DaemonCommand::Stop => {
                #[cfg(target_os = "macos")]
                crate::launchd::stop(directory)?;
                #[cfg(target_os = "linux")]
                systemd::stop(directory)?;
            }
            DaemonCommand::Status => {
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
            DaemonCommand::Install => {
                use octoii_runtime::profile::{
                    CredentialStore,
                    keychain::{ClientKind, read_host_identity},
                };

                read_host_identity(directory)?;
                let credentials = crate::credentials::OsCredentialStore::selected();
                if !credentials
                    .load(ClientKind::Cli.slot(directory))?
                    .is_some_and(|token| token.with(|bytes| bytes.len() == 32))
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "profile lacks a valid CLI provisioning record",
                    )
                    .into());
                }
                crate::launchd::install(directory, &launcher()?)?;
            }
            #[cfg(target_os = "macos")]
            DaemonCommand::Uninstall => crate::launchd::uninstall()?,
            #[cfg(target_os = "linux")]
            DaemonCommand::Install {
                manual_unlock,
                unlock_key_stdin,
            } => {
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
            DaemonCommand::Uninstall => systemd::uninstall(directory)?,
            #[cfg(target_os = "linux")]
            DaemonCommand::Unlock { unlock_key_stdin } => {
                unlock::submit(directory, unlock_key_stdin).await?
            }
        }
        Ok(())
    }
}

pub(crate) async fn start(directory: &Path) -> crate::Result<()> {
    #[cfg(target_os = "macos")]
    if crate::launchd::start(directory)? {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if systemd::start(directory)? {
        return Ok(());
    }

    match crate::commands::ensure_started(directory, &launcher()?).await {
        Ok(_) => Ok(()),
        #[cfg(target_os = "linux")]
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied
                && unlock::waiting(directory).await =>
        {
            println!("Daemon waiting for unlock");
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn launcher() -> io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name(octoii_protocol::release::DAEMON_EXECUTABLE))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::Cli;

    #[test]
    fn daemon_subcommand_requires_a_lifecycle_action() {
        for action in ["start", "stop", "status"] {
            assert!(Cli::try_parse_from(["octoii", "daemon", action]).is_ok());
        }
        assert!(Cli::try_parse_from(["octoii", "daemon"]).is_err());
        assert!(Cli::try_parse_from(["octoii", "daemon", "--no-relay"]).is_err());
    }
}
