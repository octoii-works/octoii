pub(crate) mod tools;
use std::{
    env,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

use octoii_client::client::OctoiiClient;
use octoii_core::{GateError, ProcToken};
use octoii_protocol::rpc::{RpcCredential, SOCKET_NAME};
use serde::Serialize;

use crate::Result;

mod approval;
pub(crate) mod config;
pub(crate) mod daemon_ctl;
pub(crate) mod peer;
pub(crate) mod preferences;
pub(crate) mod proc;
pub(crate) mod schedule;
pub(crate) mod session;
mod workspace;

pub(crate) fn print_skill() {
    println!(
        "Octoii {} Agent-OS guide

Create a session with octoii session create --workspace PATH.
Run a command with octoii proc spawn --session SESSION -- PROGRAM [ARGS].
Use proc list to find processes by name. Use --name to name a process within its Session.
Use proc send REF --stdin for piped input, --wait to await this turn, and --fresh to reset an idle child.
Use proc wait REF... --any or --all to await a group. Use proc read REF --since SEQ --json for incremental output.
A settled command exits 0 on success, 1 on failure, or 2 when blocked on input.
Use proc stop REF --cascade to stop the entire descendant tree.
Use proc watch to open the Inline companion for a structured Proc.
Use proc attach to follow a terminal. Ctrl+] detaches.
Use proc approve or proc deny SESSION/TICKET to review and sign a paired-device decision.
Authorized agents can use peer list and peer status. Peer changes require explicit human approval.
Use config show, check, or reload to inspect and apply octoii.jsonc.
Use octoii do TOOL '{{JSON}}' to call a registered tool. For a Session-bound tool, pass --session SESSION.
Use mcp list and mcp approve to inspect and approve workspace MCP declarations.
Use proc spawn --profile NAME to load a declared Agent role within the current access and budget.
Use schedule list and schedule create to manage authorized Session tasks. Periodic Agent tasks need a bounded lifetime and a cadence of at least 60 seconds.
Use search_tools to discover your authorized catalog, then octoii exec to run bounded CodeMode.

Managed calls use the supplied Proc credential and are checked by the local daemon.",
        env!("CARGO_PKG_VERSION")
    );
}

pub(crate) async fn client(directory: &Path) -> Result<OctoiiClient> {
    if let Some(client) = managed_environment()? {
        return Ok(client);
    }
    let credential = ensure_started(directory, &daemon_ctl::launcher()?).await?;
    Ok(OctoiiClient::new(directory.join(SOCKET_NAME), credential))
}

pub(crate) async fn ensure_started(
    directory: &Path,
    executable: &Path,
) -> io::Result<RpcCredential> {
    #[cfg(target_os = "linux")]
    let unlock_socket = Some(directory.join(daemon_ctl::UNLOCK_SOCKET));
    #[cfg(not(target_os = "linux"))]
    let unlock_socket: Option<PathBuf> = None;
    octoii_client::daemon_launch::ensure_daemon(
        directory,
        executable,
        unlock_socket.as_deref(),
        |directory| crate::credentials::load_host(directory).map(RpcCredential::Host),
    )
    .await
}

pub(crate) fn existing_client(directory: &Path) -> Result<OctoiiClient> {
    managed_environment()?.map_or_else(|| host_client(directory), Ok)
}

fn managed_environment() -> Result<Option<OctoiiClient>> {
    managed_client(
        env::var_os("OCTOII_SOCK"),
        env::var_os("OCTOII_TOKEN"),
        env::var_os("OCTOII_PROC_ID").is_some() || env::var_os("OCTOII_SESSION_ID").is_some(),
    )
}

fn host_client(directory: &Path) -> Result<OctoiiClient> {
    let credential = crate::credentials::load_host(directory)?;
    Ok(OctoiiClient::new(
        directory.join(SOCKET_NAME),
        RpcCredential::Host(credential),
    ))
}

pub(crate) fn managed_only_client() -> Result<OctoiiClient> {
    managed_client(
        env::var_os("OCTOII_SOCK"),
        env::var_os("OCTOII_TOKEN"),
        true,
    )?
    .ok_or_else(|| GateError::Unauthorized.into())
}

fn managed_client(
    socket: Option<OsString>,
    token: Option<OsString>,
    managed: bool,
) -> Result<Option<OctoiiClient>> {
    Ok(managed_origin(socket, token, managed)?
        .map(|(socket, credential)| OctoiiClient::new(socket, credential)))
}

fn managed_origin(
    socket: Option<OsString>,
    token: Option<OsString>,
    managed: bool,
) -> Result<Option<(PathBuf, RpcCredential)>> {
    match (socket, token) {
        (None, None) if !managed => Ok(None),
        (Some(socket), Some(token)) if !socket.is_empty() => {
            let token = ProcToken::parse_env(token.to_str().ok_or(GateError::Unauthorized)?)?;
            Ok(Some((socket.into(), RpcCredential::Proc(token))))
        }
        _ => Err(GateError::Unauthorized.into()),
    }
}

fn print_json(data: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(data)?);
    Ok(())
}

pub(super) fn invalid_reply() -> Box<dyn std::error::Error> {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unexpected Agent-OS daemon response",
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_environment_must_authenticate_even_with_missing_or_invalid_bearer() {
        let token = "4f".repeat(32);
        assert!(managed_client(None, None, true).is_err());
        assert!(managed_client(Some("/tmp/octoii.sock".into()), None, true).is_err());
        assert!(managed_client(None, Some(token.clone().into()), true).is_err());
        assert!(managed_client(Some("/tmp/octoii.sock".into()), Some("bad".into()), true).is_err());
        assert!(managed_client(None, None, false).unwrap().is_none());
        assert!(
            managed_client(Some("/tmp/octoii.sock".into()), Some(token.into()), true)
                .unwrap()
                .is_some()
        );
    }
}
