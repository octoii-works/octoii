use std::{ffi::OsString, fs::File, io, os::fd::AsRawFd, path::PathBuf, process::Stdio, sync::Arc};

use agent_client_protocol::{Agent, ByteStreams, Client, ConnectTo, Error};
use nix::libc;
use octoii_core::{DriverAdmission, DriverCaps, GateError, SpawnRequest, WorkspaceRegistration};
use tokio::process::Command;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::acp::{AcpDriver, AcpSession};
use super::{Result, SESSION_TIMEOUT, host_error, pty};

#[derive(Clone)]
struct StdioAgent {
    program: PathBuf,
    args: Vec<String>,
    directory: Arc<File>,
    environment: Vec<(OsString, OsString)>,
}

impl ConnectTo<Client> for StdioAgent {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> std::result::Result<(), Error> {
        let mut command = Command::new(&self.program);
        command
            .args(self.args)
            .env_clear()
            .envs(self.environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let directory = self.directory;
        // SAFETY: the hook only calls async-signal-safe fchdir on an owned directory FD.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(directory.as_raw_fd()) == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
        }
        let mut child = command.spawn().map_err(Error::into_internal_error)?;
        let stdin = child.stdin.take().expect("ACP stdin configured as piped");
        let stdout = child.stdout.take().expect("ACP stdout configured as piped");
        let streams = ByteStreams::new(stdin.compat_write(), stdout.compat());
        ConnectTo::<Client>::connect_to(streams, client).await
    }
}

pub(crate) async fn open(
    request: &SpawnRequest,
    workspace: &WorkspaceRegistration,
    admission: DriverAdmission,
    mcp: Option<octoii_harness_core::McpStdio>,
) -> Result<(AcpSession, DriverCaps)> {
    let directory =
        crate::platform::workspace::open_workspace(&workspace.root).map_err(host_error)?;
    if crate::platform::workspace::identity(&directory).map_err(host_error)? != workspace.identity {
        return Err(GateError::StaleWorkspace.into());
    }
    let transport = StdioAgent {
        program: PathBuf::from(&request.program),
        args: request.args.clone(),
        directory: Arc::new(directory),
        environment: std::env::vars_os()
            .filter(|(name, _)| pty::pass_default_environment(name))
            .collect(),
    };
    let peer = AcpDriver::connect(move || transport.clone())
        .await
        .map_err(host_error)?;
    let caps = peer.caps();
    let session = tokio::time::timeout(
        SESSION_TIMEOUT,
        peer.open_session_with_mcp(workspace.root.clone(), admission, request.requirements, mcp),
    )
    .await
    .map_err(host_error)?
    .map_err(host_error)?;
    Ok((session, caps))
}
