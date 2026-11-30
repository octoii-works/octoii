use bytes::Bytes;
use octoii_core::{
    agent::ToolEffectInput,
    declarations::ToolCaller,
    permissions::{Effect, Grants, Mode},
    routing::DeviceSelector,
    schema::{META, ThreadMeta, decode, encode},
};
use siphon_durable::{Clock, EffectId};

use crate::{
    Error, Result,
    managed_tools::{self, ManagedDispatch},
};

use super::ThreadRunner;

impl ThreadRunner {
    pub(super) async fn grant(&self, payload: &[u8]) -> Result<Bytes> {
        let calls: Vec<ToolEffectInput> = decode(payload)?;
        let project = self
            .metadata
            .workspace_id
            .as_deref()
            .ok_or(Error::InvalidService("persistent grants require a project"))?;
        self.check_workspace_binding().await?;
        let mut grants = Grants::default();
        for call in calls {
            self.check_tool_target(&call).await?;
            let tool = self.registrar.tool_for(&call).map_err(Error::Extension)?;
            grants.add(octoii_core::permissions::patterns_of(
                &tool
                    .effect(&call.call.arguments)
                    .map_err(Error::Extension)?,
            ));
        }
        self.profile.add_grants(project, grants).await?;
        Ok(encode(&self.profile.grants(project).await?)?)
    }
    pub(super) async fn tool(
        &self,
        id: EffectId,
        payload: &[u8],
        dispatch: ManagedDispatch,
    ) -> Result<Bytes> {
        let input: ToolEffectInput = decode(payload)?;
        self.check_tool_target(&input).await?;
        self.check_workspace_binding().await?;
        let tool = self.registrar.tool_for(&input).map_err(Error::Extension)?;
        let mut output = if let Some(approval) = &input.managed_approval {
            managed_tools::dispatch(self, &input, approval, dispatch).await?
        } else if let ManagedDispatch::Start = dispatch
            && let Some(output) = managed_tools::control(self, &input).await?
        {
            output
        } else {
            if matches!(dispatch, ManagedDispatch::Reconcile) {
                return Err(Error::UnsupportedTarget);
            }
            if matches!(input.selector, DeviceSelector::WorkspaceHost(_))
                && self.workspace_host != self.profile.device_id()
            {
                let effect = tool
                    .effect(&input.call.arguments)
                    .map_err(Error::Extension)?;
                if matches!(effect, Effect::Runs { .. })
                    || (input.mode != Mode::FullAccess && !matches!(effect, Effect::Reads))
                {
                    return Err(Error::InvalidService(
                        "remote tool requires managed approval",
                    ));
                }
            }
            tool.exec(id, input).await.map_err(Error::Extension)?
        };
        output.completed_ms = Some(self.profile.clock().now_ms() as i64);
        self.blobs.bound_output(id, &mut output).await?;
        if let Some(hub) = &self.hub {
            self.profile
                .upload_effect_blobs(&self.scope, hub, self.blobs.staged_blobs())
                .await?;
        }
        Ok(encode(&output)?)
    }

    pub(crate) async fn check_workspace_binding(&self) -> Result<()> {
        let Some(project) = &self.metadata.workspace_id else {
            return Ok(());
        };
        let (host, checkout) = self.profile.workspace_checkout(project).await?;
        if host != self.workspace_host || self.workspace_checkout.as_ref() != Some(&checkout) {
            return Err(Error::WorkspaceBindingChanged(project.clone()));
        }
        if host != self.profile.device_id() && self.remote_host != Some(host) {
            return Err(Error::MissingProvider("remote workspace host".into()));
        }
        Ok(())
    }

    async fn check_tool_target(&self, input: &ToolEffectInput) -> Result<()> {
        let reader = self.scope.reader();
        let snapshot = reader.snapshot().await?;
        snapshot
            .head()
            .and_then(|head| head.lease)
            .filter(|lease| {
                lease.owner == self.scope.writer()
                    && self.profile.clock().now_ms() < lease.expires_at.physical_ms
            })
            .ok_or_else(|| {
                siphon_durable::DurableError::LeaseUnavailable(
                    snapshot
                        .head()
                        .map(siphon_store::FenceInfo::from_head)
                        .map(Box::new),
                )
            })?;
        let metadata = reader
            .get(&snapshot, META)
            .await?
            .ok_or(Error::InvalidService("thread metadata is missing"))?;
        let metadata: ThreadMeta = decode(metadata.as_ref())?;
        if input.workspace_id != metadata.workspace_id
            || input.workspace_id != self.metadata.workspace_id
            || input.audience != metadata.audience
            || input.audience != self.metadata.audience
            || input.mode != metadata.mode
            || input.mode != self.metadata.mode
            || metadata.driver_binding != self.metadata.driver_binding
            || input.caller != ToolCaller::from(&metadata.driver_binding)
            || input.selector != selector(&input.call.name, metadata.workspace_id.as_deref())
        {
            return Err(Error::UnsupportedTarget);
        }
        Ok(())
    }
}

pub(crate) fn selector(name: &str, workspace: Option<&str>) -> DeviceSelector {
    if name.starts_with("fs.") || name.starts_with("shell.") {
        workspace.map_or(DeviceSelector::Local, |id| {
            DeviceSelector::WorkspaceHost(id.into())
        })
    } else {
        DeviceSelector::Local
    }
}
