use std::{io, path::Path};

use octoii_client::transport::{read_frame, write_frame};
use {
    octoii_core::memory::MemoryRequest, octoii_core::schedule::ScheduleRequest,
    octoii_protocol::syscall::Syscall,
};

pub(crate) async fn operator(directory: &Path) -> crate::Result<()> {
    let call = read_frame(&mut tokio::io::stdin()).await?;
    if crate::config::managed_invocation() || !allowed(&call) {
        return Err(octoii_core::GateError::Unauthorized.into());
    }
    let reply = match crate::commands::existing_client(directory) {
        Ok(client) => client
            .call_syscall(call)
            .await
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    write_frame(&mut tokio::io::stdout(), &reply).await?;
    Ok(())
}

fn allowed(call: &Syscall) -> bool {
    match call {
        Syscall::Settings { request } => !request.is_projection(),
        Syscall::Memory {
            request: MemoryRequest::Get { .. },
        }
        | Syscall::WorkspaceRegister { id: None, .. }
        | Syscall::Schedule {
            request: ScheduleRequest::List { .. },
        }
        | Syscall::ApproveConfig { .. } => true,
        _ => false,
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum ServiceAction {
    Identity,
    Status,
    Start,
    Unlock,
    Restart,
    Stop,
}

#[derive(serde::Serialize)]
struct ServiceStatus {
    socket_listening: bool,
    launch_agent: bool,
    keychain_locked: Option<bool>,
}

pub(crate) async fn service(directory: &Path, action: ServiceAction) -> crate::Result<()> {
    use ServiceAction::*;

    // This local service command is reserved for the profile operator.
    if crate::config::managed_invocation() {
        return Err(octoii_core::GateError::Unauthorized.into());
    }
    match action {
        Identity => {
            let credentials = crate::credentials::OsCredentialStore::selected();
            let host = octoii_runtime::LocalProfile::local_host_id(directory, &credentials)?;
            println!("{}", serde_json::to_string(&host)?);
        }
        Status => {
            let socket = directory.join(octoii_protocol::rpc::SOCKET_NAME);
            let listening = match tokio::net::UnixStream::connect(socket).await {
                Ok(_) => true,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    false
                }
                Err(error) => return Err(error.into()),
            };
            let launch_agent = crate::launchd::manages(directory).unwrap_or(false);
            let keychain_locked = if listening {
                None
            } else {
                crate::credentials::OsCredentialStore::selected()
                    .locked()
                    .ok()
            };
            println!(
                "{}",
                serde_json::to_string(&ServiceStatus {
                    socket_listening: listening,
                    launch_agent,
                    keychain_locked,
                })?
            );
        }
        Unlock => crate::credentials::OsCredentialStore::selected().unlock()?,
        Start => {
            if !crate::launchd::start(directory)? {
                crate::commands::ensure_started(directory, &std::env::current_exe()?).await?;
            }
        }
        Restart => crate::launchd::restart(directory)?,
        Stop => crate::launchd::stop(directory)?,
    }
    Ok(())
}
