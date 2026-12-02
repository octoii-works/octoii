//! Shared execution for embedded and daemon-backed client operations.

use std::rc::Rc;

use octoii_client::{
    RuntimeOp, RuntimeReply, TurnOutcome,
    ipc::{OperationError, TurnReceipt, VaultOp, WireReply},
    workspace::ARTIFACT_LIMIT,
};
use octoii_core::{
    agent::{ApprovalIntent, INBOX_TOPIC, InboxItem},
    secrets::Redacted,
};

use crate::{
    Error, Node, Result,
    approval::{ApprovalSubmission, ResidentApproval},
    sync_client,
};

impl From<Error> for OperationError {
    fn from(error: Error) -> Self {
        match error {
            Error::SecretLabelTaken => Self::SecretLabelTaken,
            Error::UnknownThread(thread) => Self::UnknownThread(thread),
            Error::InvalidSyncEndpoint => Self::InvalidSyncEndpoint,
            Error::ApprovalPresence(error) => Self::ApprovalPresence(error),
            Error::Hub(siphon_hub::HubError::GcPublicationFenced { cutoff_ms }) => {
                Self::GcPublicationFenced { cutoff_ms }
            }
            error => Self::Rejected(error.to_string()),
        }
    }
}

pub async fn execute_op(node: &Rc<Node>, op: RuntimeOp) -> WireReply {
    dispatch(node, op, Origin::Embedded)
        .await
        .map_err(OperationError::from)
}

pub async fn execute_resident_op(
    node: &Rc<Node>,
    op: RuntimeOp,
    approval: Option<ResidentApproval>,
) -> WireReply {
    dispatch(node, op, Origin::Resident(approval))
        .await
        .map_err(OperationError::from)
}

pub async fn execute_resident_vault(
    node: &Rc<Node>,
    op: VaultOp,
    value: Redacted<String>,
    approval: Option<ResidentApproval>,
) -> WireReply {
    write_vault(node, op, value, Origin::Resident(approval))
        .await
        .map_err(Into::into)
}

pub(crate) async fn write_embedded_vault(
    node: &Rc<Node>,
    op: VaultOp,
    value: Redacted<String>,
) -> WireReply {
    let (connected, connection) = tokio::sync::watch::channel(());
    let result = write_vault(node, op, value, Origin::EmbeddedVault(connection)).await;
    drop(connected);
    result.map_err(Into::into)
}

async fn write_vault(
    node: &Rc<Node>,
    op: VaultOp,
    value: Redacted<String>,
    origin: Origin,
) -> Result<RuntimeReply> {
    match op {
        VaultOp::Set { name } => {
            node.set_secret(&name, value).await?;
            Ok(RuntimeReply::Ack)
        }
        VaultOp::Collect {
            thread,
            intent,
            options,
        } => {
            let approval = origin.approval(intent)?.collect(value)?;
            let outcome = node
                .resolve_approval_submission(
                    &thread,
                    approval,
                    options.hub.as_deref(),
                    options.reviewer_model,
                )
                .await?;
            Ok(turn_reply(outcome))
        }
    }
}

enum Origin {
    Embedded,
    EmbeddedVault(tokio::sync::watch::Receiver<()>),
    Resident(Option<ResidentApproval>),
}

impl Origin {
    fn approval(self, intent: ApprovalIntent) -> Result<ApprovalSubmission> {
        match self {
            Self::Embedded => Ok(intent.into()),
            Self::EmbeddedVault(connection) => Ok(ApprovalSubmission::for_embedded_collection(
                intent, connection,
            )),
            Self::Resident(approval) => {
                ApprovalSubmission::for_resident_operation(intent, approval)
            }
        }
    }
}

async fn dispatch(node: &Rc<Node>, op: RuntimeOp, origin: Origin) -> Result<RuntimeReply> {
    let profile = node.profile();
    match op {
        RuntimeOp::CreateThread(new) => {
            return Ok(RuntimeReply::Thread(profile.create_thread(new).await?.id));
        }
        RuntimeOp::CreateHarnessThread(new) => {
            let instance = new.descriptor.identity.clone();
            if instance.host != profile.device_id()
                || !(1..=128).contains(&instance.instance_id.len())
                || !instance.instance_id.as_bytes()[0].is_ascii_alphanumeric()
                || !instance
                    .instance_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                || !(1..=256).contains(&new.descriptor.name.len())
                || new.descriptor.notes.len() > 4096
            {
                return Err(Error::InvalidService("invalid local Harness descriptor"));
            }
            profile.workspace_root(&new.workspace).await?;
            profile
                .set_catalog(
                    octoii_core::catalog::harness_instance_key(&instance),
                    &new.descriptor,
                )
                .await?;
            let thread = profile
                .create_harness_thread(
                    new.title,
                    new.model,
                    &new.workspace,
                    new.mode,
                    instance,
                    None,
                )
                .await?;
            return Ok(RuntimeReply::Thread(thread.id));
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
        RuntimeOp::ForkThread {
            source_thread,
            at_seq,
        } => {
            return Ok(RuntimeReply::Thread(
                node.fork_thread(&source_thread, at_seq).await?,
            ));
        }
        RuntimeOp::RetryTurn { thread, turn_id } => {
            node.retry_turn(&thread, turn_id).await?;
        }
        RuntimeOp::ConfigureThread {
            thread,
            model,
            mode,
        } => node.configure_thread(&thread, model, mode).await?,
        RuntimeOp::ArchiveThread { thread, archived } => {
            profile.set_archived(&thread, archived).await?
        }
        RuntimeOp::KeepCatalogAdvisory { id } => profile.keep_catalog_advisory(&id).await?,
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
            item: InboxItem::CodeMode(_),
            ..
        }
        | RuntimeOp::Queue {
            item: InboxItem::CodeMode(_),
            ..
        } => {
            return Err(Error::InvalidService(
                "use the authenticated CodeMode operation",
            ));
        }
        RuntimeOp::Turn { item, .. } | RuntimeOp::Queue { item, .. }
            if matches!(&item, InboxItem::ResolveApproval(_))
                || matches!(&item, InboxItem::Signal(signal) if signal.topic.as_bytes() == INBOX_TOPIC) =>
        {
            return Err(Error::InvalidService("use the approval decision operation"));
        }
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
                .resolve_approval_submission(
                    &thread,
                    origin.approval(intent)?,
                    options.hub.as_deref(),
                    options.reviewer_model,
                )
                .await?;
            return Ok(turn_reply(outcome));
        }
        RuntimeOp::QueueApproval { thread, intent } => {
            node.queue_approval_submission(&thread, origin.approval(intent)?)
                .await?;
            return Ok(turn_reply(TurnOutcome::Queued));
        }
        RuntimeOp::SyncNow {
            endpoint: Some(endpoint),
        } => node.sync_with(&sync_client(&endpoint)?).await?,
        RuntimeOp::SyncNow { endpoint: None } => node.sync_now().await?,
        RuntimeOp::SyncPeer { device, config } => node.sync_peer(device, config).await?,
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
        RuntimeOp::SetWorkspaceMarker { workspace, marker } => {
            profile.set_workspace_marker(&workspace, marker).await?;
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
        RuntimeOp::Status
        | RuntimeOp::WatchChanges
        | RuntimeOp::Vault(_)
        | RuntimeOp::WatchThread(_)
        | RuntimeOp::CodeMode(_) => {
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
