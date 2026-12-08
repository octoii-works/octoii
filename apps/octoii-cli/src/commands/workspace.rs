use std::path::PathBuf;

use octoii_client::client::OctoiiClient;
use octoii_core::{GateError, WorkspaceId};
use octoii_protocol::syscall::{Syscall, SyscallReply};

use super::{invalid_reply, print_json};
use crate::Result;

pub(super) async fn relocate(
    client: &OctoiiClient,
    workspace: WorkspaceId,
    destination: PathBuf,
) -> Result<()> {
    match client
        .call_syscall(Syscall::WorkspaceRelocate {
            workspace,
            destination,
        })
        .await?
    {
        SyscallReply::Workspace(workspace) => print_json(&workspace),
        _ => Err(invalid_reply()),
    }
}

pub(super) async fn resolve_or_register(
    client: &OctoiiClient,
    workspace: PathBuf,
    workspace_id: Option<WorkspaceId>,
) -> Result<WorkspaceId> {
    Ok(
        match workspace
            .to_str()
            .and_then(|value| value.parse::<WorkspaceId>().ok())
        {
            Some(id) if workspace_id.is_none_or(|expected| expected == id) => id,
            Some(_) => return Err(GateError::StaleWorkspace.into()),
            None => match client
                .call_syscall(Syscall::WorkspaceRegister {
                    path: std::path::absolute(workspace)?,
                    id: workspace_id,
                })
                .await?
            {
                SyscallReply::Workspace(workspace) => workspace.id,
                _ => return Err(invalid_reply()),
            },
        },
    )
}
