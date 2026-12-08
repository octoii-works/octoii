//! Durable commitments to exact checked workspace configuration.

use bytes::Bytes;
use octoii_core::WorkspaceId;
use octoii_storage::{
    ReadView, Volume,
    codec::{RecordFamily, VersionedRecord, families},
};
use serde::{Deserialize, Serialize};

use super::{Result, StateStore, StoreActor, decode, put};

const PREFIX: &[u8] = b"config/workspace-approval/";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct WorkspaceConfigApproval {
    pub(crate) workspace: WorkspaceId,
    pub(crate) generation: u64,
    pub(crate) digest: [u8; 32],
}

impl VersionedRecord for WorkspaceConfigApproval {
    const FAMILY: RecordFamily = families::WORKSPACE_CONFIG_APPROVAL;
}

fn key(workspace: WorkspaceId) -> Bytes {
    [PREFIX, workspace.0.as_slice()].concat().into()
}

impl StateStore {
    async fn workspace_config_approval(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Option<WorkspaceConfigApproval>> {
        let view = self.volumes.open_view(Volume::Catalog).await?;
        let row: Option<WorkspaceConfigApproval> = view
            .get(&key(workspace))
            .await?
            .as_deref()
            .map(decode)
            .transpose()?;
        if row.is_some_and(|commitment| commitment.workspace != workspace) {
            return Err(super::invalid_store(
                "workspace configuration commitment belongs to another scope",
            ));
        }
        Ok(row)
    }

    async fn approve_workspace_config(&self, approval: WorkspaceConfigApproval) -> Result<()> {
        self.commit(
            Volume::Catalog,
            vec![put(key(approval.workspace), &approval)?],
        )
        .await
    }
}

impl StoreActor {
    pub(crate) async fn workspace_config_approval(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Option<WorkspaceConfigApproval>> {
        self.call(move |store| {
            Box::pin(async move { store.workspace_config_approval(workspace).await })
        })
        .await
    }

    pub(crate) async fn approve_workspace_config(
        &self,
        approval: WorkspaceConfigApproval,
    ) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move { store.approve_workspace_config(approval).await })
        })
        .await
    }
}
