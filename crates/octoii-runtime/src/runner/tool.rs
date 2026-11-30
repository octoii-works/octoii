use bytes::Bytes;
use octoii_core::{
    agent::ToolEffectInput,
    permissions::Grants,
    routing::DeviceSelector,
    schema::{decode, encode},
};
use siphon_durable::{Clock, EffectId};

use crate::{Error, Result};

use super::ThreadRunner;

impl ThreadRunner {
    pub(super) async fn grant(&self, payload: &[u8]) -> Result<Bytes> {
        let calls: Vec<ToolEffectInput> = decode(payload)?;
        let project = self
            .metadata
            .workspace_id
            .as_deref()
            .ok_or(Error::InvalidService("persistent grants require a project"))?;
        let mut grants = Grants::default();
        for call in calls {
            self.check_tool_target(&call)?;
            let tool = self
                .registrar
                .tools
                .get(&call.call.name)
                .ok_or(Error::UnsupportedTarget)?;
            grants.add(octoii_core::permissions::patterns_of(
                &tool
                    .effect(&call.call.arguments)
                    .map_err(Error::Extension)?,
            ));
        }
        self.profile.add_grants(project, grants).await?;
        Ok(encode(&self.profile.grants(project).await?)?)
    }
    pub(super) async fn tool(&self, id: EffectId, payload: &[u8]) -> Result<Bytes> {
        let input: ToolEffectInput = decode(payload)?;
        self.check_tool_target(&input)?;
        if let Some(project) = &self.metadata.workspace_id {
            let workspace = self.profile.workspace(project).await?;
            if workspace.host_device_id != self.workspace_host {
                return Err(Error::WorkspaceBindingChanged(project.clone()));
            }
            if self.workspace_host != self.profile.device_id()
                && self.remote_host != Some(self.workspace_host)
            {
                return Err(Error::MissingProvider("remote workspace host".into()));
            }
        }
        let tool = self.registrar.tool_for(&input).map_err(Error::Extension)?;
        let mut output = tool.exec(id, input).await.map_err(Error::Extension)?;
        output.completed_ms = Some(self.profile.clock().now_ms() as i64);
        self.blobs.bound_output(id, &mut output).await?;
        if let Some(hub) = &self.hub {
            self.profile
                .upload_effect_blobs(&self.scope, hub, self.blobs.staged_blobs())
                .await?;
        }
        Ok(encode(&output)?)
    }

    fn check_tool_target(&self, input: &ToolEffectInput) -> Result<()> {
        if input.workspace_id != self.metadata.workspace_id
            || input.audience != self.metadata.audience
            || input.selector != selector(&input.call.name, self.metadata.workspace_id.as_deref())
        {
            return Err(Error::UnsupportedTarget);
        }
        Ok(())
    }
}

pub(crate) fn selector(name: &str, workspace: Option<&str>) -> DeviceSelector {
    if matches!(
        name,
        "read" | "write" | "edit" | "glob" | "grep" | "shell" | "terminal"
    ) {
        workspace.map_or(DeviceSelector::Local, |id| {
            DeviceSelector::WorkspaceHost(id.into())
        })
    } else {
        DeviceSelector::Local
    }
}
