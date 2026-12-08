use octoii_protocol::{
    config::{McpServer, PolicyRules, TriggerSpec},
    tools::McpServerId,
};
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub(crate) enum ActionOrigin {
    Profile,
    Workspace,
    Managed,
}

pub(crate) struct ActiveAction<T> {
    pub(crate) origin: ActionOrigin,
    pub(crate) declaration: T,
}

pub(crate) struct ActiveActions {
    pub(crate) digest: [u8; 32],
    pub(crate) mcp: BTreeMap<McpServerId, ActiveAction<McpServer>>,
    pub(crate) triggers: Vec<ActiveAction<TriggerSpec>>,
    pub(crate) policy: PolicyRules,
}

impl ConfigLoader {
    pub(crate) async fn active_actions(
        &self,
        kernel: &KernelAuth,
        store: &StoreActor,
        scope: Option<&WorkspaceRegistration>,
    ) -> Result<ActiveActions> {
        let mut digest = blake3::Hasher::new_derive_key("octoii/v1/active-config-actions");
        digest.update(&kernel.host().0);
        let Some(scope) = scope else {
            let profile = self.read_profile().await.map_err(rejected)?;
            digest.update(&[0]);
            digest.update(&profile.digest);
            return Ok(project(
                profile.config,
                None,
                self.0.managed_mcp.as_ref(),
                digest,
            ));
        };
        current_workspace(kernel, scope)?;
        let (profile, repo) = tokio::join!(self.read_profile(), read_workspace(scope));
        let (profile, repo) = (profile.map_err(rejected)?, repo.map_err(rejected)?);
        let review = scope_digest(kernel.host(), profile.digest, repo.digest, scope);
        let allowed = if has_actions(&repo.config) {
            let approval = store.workspace_config_approval(scope.id).await?;
            let (latest_profile, latest_repo) =
                tokio::join!(self.read_profile(), read_workspace(scope));
            if latest_profile.map_err(rejected)?.digest != profile.digest
                || latest_repo.map_err(rejected)?.digest != repo.digest
            {
                return Err(superseded());
            }
            approved_workspace(approval, scope, review)
        } else {
            false
        };
        current_workspace(kernel, scope)?;
        let (base, candidate) =
            workspace_config(&profile.config, &repo.config).map_err(rejected)?;
        digest.update(&[1, u8::from(allowed)]);
        digest.update(&review);
        Ok(project(
            if allowed { candidate } else { base },
            allowed.then_some(&repo.config),
            self.0.managed_mcp.as_ref(),
            digest,
        ))
    }
}

fn project(
    config: OctoiiConfig,
    approved: Option<&OctoiiConfig>,
    managed: Option<&McpServer>,
    mut digest: blake3::Hasher,
) -> ActiveActions {
    let origin = |is_repo| {
        if is_repo {
            ActionOrigin::Workspace
        } else {
            ActionOrigin::Profile
        }
    };
    let mut mcp: BTreeMap<_, _> = config
        .mcp
        .into_iter()
        .map(|(id, declaration)| {
            let origin = origin(approved.is_some_and(|repo| repo.mcp.contains_key(&id)));
            (
                id,
                ActiveAction {
                    origin,
                    declaration,
                },
            )
        })
        .collect();
    if let Some(declaration) = managed {
        let id = "browser".parse().expect("valid managed MCP ID");
        if let std::collections::btree_map::Entry::Vacant(entry) = mcp.entry(id) {
            let McpServer::Stdio { command, .. } = declaration else {
                unreachable!("managed MCP uses stdio");
            };
            digest.update(command.as_bytes());
            entry.insert(ActiveAction {
                origin: ActionOrigin::Managed,
                declaration: declaration.clone(),
            });
        }
    }
    ActiveActions {
        digest: *digest.finalize().as_bytes(),
        mcp,
        triggers: config
            .triggers
            .into_iter()
            .map(|declaration| {
                let origin = origin(
                    approved
                        .is_some_and(|repo| repo.triggers.iter().any(|t| t.id == declaration.id)),
                );
                ActiveAction {
                    origin,
                    declaration,
                }
            })
            .collect(),
        policy: config.policy,
    }
}
