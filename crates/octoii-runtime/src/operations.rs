//! Shared execution for embedded and daemon-backed client operations.

use std::rc::Rc;

use octoii_client::{
    RuntimeOp, RuntimeReply, TurnOutcome,
    ipc::{OperationError, TurnReceipt, WireReply},
    workspace::ARTIFACT_LIMIT,
};

use crate::{Error, Node, Result, sync_client};

impl From<Error> for OperationError {
    fn from(error: Error) -> Self {
        match error {
            Error::UnknownThread(thread) => Self::UnknownThread(thread),
            Error::InvalidSyncEndpoint => Self::InvalidSyncEndpoint,
            error => Self::Rejected(error.to_string()),
        }
    }
}

pub async fn execute_op(node: &Rc<Node>, op: RuntimeOp) -> WireReply {
    dispatch(node, op).await.map_err(OperationError::from)
}

async fn dispatch(node: &Rc<Node>, op: RuntimeOp) -> Result<RuntimeReply> {
    let profile = node.profile();
    match op {
        RuntimeOp::CreateThread(new) => {
            return Ok(RuntimeReply::Thread(profile.create_thread(new).await?.id));
        }
        RuntimeOp::CreateThreadInWorkspace {
            title,
            model,
            workspace,
            mode,
        } => {
            let thread = profile
                .create_thread_in_workspace(title, model, &workspace, mode)
                .await?;
            return Ok(RuntimeReply::Thread(thread.id));
        }
        RuntimeOp::OpenThread(thread) => {
            return Ok(RuntimeReply::Thread(profile.thread(&thread).await?.id));
        }
        RuntimeOp::DeleteThread(thread) => node.delete_thread(&thread).await?,
        RuntimeOp::RevertThreadCheckpoint { thread, turn_id } => {
            node.revert_thread_checkpoint(&thread, turn_id).await?
        }
        RuntimeOp::ConfigureThread {
            thread,
            model,
            mode,
        } => node.configure_thread(&thread, model, mode).await?,
        RuntimeOp::ArchiveThread { thread, archived } => {
            profile.set_archived(&thread, archived).await?
        }
        RuntimeOp::WorkspaceAction { thread, action } => {
            return Ok(RuntimeReply::WorkspaceData(
                node.workspace_action(&thread, action).await?,
            ));
        }
        RuntimeOp::Attach { thread, attachment } => {
            return Ok(RuntimeReply::Attachment(
                node.attachment(&thread, attachment).await?,
            ));
        }
        RuntimeOp::McpTools(name) => {
            return Ok(RuntimeReply::ToolNames(
                profile.mcp_tool_names(&name).await?,
            ));
        }
        RuntimeOp::SaveSkill { title, body } => node.save_skill(title, body).await?,
        RuntimeOp::EditSkill { id, title, body } => node.edit_skill(id, title, body).await?,
        RuntimeOp::DeleteSkill(id) => node.delete_skill(id).await?,
        RuntimeOp::Turn {
            thread,
            item,
            options,
        } => {
            let outcome = node
                .submit_with_options(
                    &thread,
                    item,
                    options.hub.as_deref(),
                    options.reviewer_model,
                )
                .await?;
            return Ok(turn_reply(outcome));
        }
        RuntimeOp::Queue { thread, item } => node.queue(&thread, &item).await?,
        RuntimeOp::ResolveApproval {
            thread,
            intent,
            options,
        } => {
            let outcome = node
                .resolve_approval(
                    &thread,
                    intent,
                    options.hub.as_deref(),
                    options.reviewer_model,
                )
                .await?;
            return Ok(turn_reply(outcome));
        }
        RuntimeOp::QueueApproval { thread, intent } => {
            node.queue_approval(&thread, intent).await?;
            return Ok(turn_reply(TurnOutcome::Queued));
        }
        RuntimeOp::SyncNow {
            endpoint: Some(endpoint),
        } => node.sync_with(&sync_client(&endpoint)?).await?,
        RuntimeOp::SyncNow { endpoint: None } => node.sync_now().await?,
        RuntimeOp::SyncPeer { device, config } => node.sync_peer(device, config).await?,
        RuntimeOp::SetSecret { name, value } => node.set_secret(&name, value).await?,
        RuntimeOp::SetModelDefaults { model, reasoning } => {
            profile.set_model_defaults(model, reasoning).await?;
        }
        RuntimeOp::SetMcp { name, config } => node.set_mcp(&name, &config).await?,
        RuntimeOp::RemoveMcp(name) => node.remove_mcp(&name).await?,
        RuntimeOp::RegisterWorkspace(path) => {
            return Ok(RuntimeReply::Workspace(
                profile.register_workspace(path).await?.id,
            ));
        }
        RuntimeOp::SetRemoteWorkspace { workspace, config } => {
            node.set_remote_workspace(&workspace, config).await?
        }
        RuntimeOp::AddDevice(request) => {
            return Ok(RuntimeReply::Grant(profile.add_device(&request).await?));
        }
        RuntimeOp::RevokeDevice(device) => profile.revoke_device(device).await?,
        RuntimeOp::ExportDevice(device) => {
            return Ok(RuntimeReply::Grant(profile.export_device(device)?));
        }
        RuntimeOp::PublishRosters(endpoint) => {
            let hub = sync_client(&endpoint)?;
            profile.publish_hub_rosters(&hub).await?;
        }
        RuntimeOp::ReadArtifact {
            thread,
            artifact,
            path,
            range,
            endpoint,
        } => {
            if range.1 > ARTIFACT_LIMIT {
                return Err(Error::InvalidService(
                    "artifact read exceeds the per-request byte limit",
                ));
            }
            let configured_hub = endpoint.as_deref().map(sync_client).transpose()?;
            let hub = configured_hub.as_ref().or_else(|| node.hub_client());
            let bytes = profile
                .read_artifact_file(&thread, &artifact, &path, range, hub)
                .await?;
            return Ok(RuntimeReply::Bytes(bytes.to_vec()));
        }
        RuntimeOp::Status | RuntimeOp::WatchChanges | RuntimeOp::WatchThread(_) => {
            return Err(Error::InvalidService(
                "daemon control operations require a socket connection",
            ));
        }
    }
    Ok(RuntimeReply::Ack)
}

fn turn_reply(outcome: TurnOutcome) -> RuntimeReply {
    let receipt = match outcome {
        TurnOutcome::Queued => TurnReceipt::Queued,
        TurnOutcome::Complete(events) => TurnReceipt::Complete(
            events
                .first()
                .zip(events.last())
                .map(|(first, last)| (first.0, last.0)),
        ),
    };
    RuntimeReply::Turn(receipt)
}
