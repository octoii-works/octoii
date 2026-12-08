//! Read a human-controlled role or a workspace declaration without granting authority.

use std::path::Path;

use {
    octoii_core::{
        AgentProfile, GateError, ProcBudget, ProcIsolation, ProcKind, SpawnRequest,
        WorkspaceRegistration,
    },
    octoii_protocol::syscall::AgentSummary,
};

use crate::{
    error::DaemonError,
    store::host_error,
    synced_home::{Layer, markdown_files, markdown_layers},
};

const PROFILE_LIMIT: usize = 128 * 1024;

type Result<T> = std::result::Result<T, DaemonError>;

pub(crate) fn list(root: &Path) -> Result<Vec<AgentSummary>> {
    let layers = markdown_layers(root, None, "agents").map_err(host_error)?;
    let mut summaries = Vec::new();
    for (name, layer) in markdown_files(&layers).map_err(host_error)? {
        if valid_name(&name)
            && let Some(profile) = load(layer, &name)?
        {
            summaries.push(AgentSummary::from(&profile));
        }
    }
    Ok(summaries)
}

pub(crate) fn resolve(
    user_root: &Path,
    workspace: &WorkspaceRegistration,
    human: bool,
    mut request: SpawnRequest,
) -> Result<SpawnRequest> {
    let Some(name) = request.profile.take() else {
        return Ok(request);
    };
    if !valid_name(&name) || request.kind != ProcKind::Agent {
        return Err(GateError::InvalidRequest("invalid Agent role".into()).into());
    }
    let layers = markdown_layers(user_root, Some(workspace), "agents").map_err(host_error)?;
    let (role, trusted) = resolve_role(&layers, &name)?
        .ok_or_else(|| GateError::InvalidRequest("unknown Agent role".into()))?;

    if let Some(command) = &role.command {
        if !trusted || !request.program.is_empty() {
            return Err(
                GateError::InvalidRequest("workspace roles cannot supply commands, and configured commands cannot be overridden".into()).into(),
            );
        }
        request.program = "/bin/sh".into();
        request
            .args
            .splice(0..0, ["-c".into(), command.clone(), "octoii-agent".into()]);
    }
    if let Some(mode) = role.access_mode {
        request.access_mode = if trusted && human && request.inherit_access {
            mode
        } else {
            request.access_mode.min(mode)
        };
    }
    if let Some(budget) = &role.budget {
        request.budget = Some(cap_budget(
            &request.budget.take().unwrap_or_default(),
            budget,
        ));
    }
    if let Some(isolation @ ProcIsolation::Worktree { .. }) = &role.isolation
        && request.isolation == ProcIsolation::Shared
    {
        request.isolation = isolation.clone();
    }
    request.driver = role.driver.clone();
    request.resolved_role = Some(Box::new(role));
    Ok(request)
}

fn cap_budget(base: &ProcBudget, cap: &ProcBudget) -> ProcBudget {
    ProcBudget {
        max_concurrent_children: base
            .max_concurrent_children
            .min(cap.max_concurrent_children),
        max_depth: base.max_depth.min(cap.max_depth),
        max_total_spawns: base.max_total_spawns.min(cap.max_total_spawns),
        max_turns: base.max_turns.min(cap.max_turns),
        max_cost_micros: match (base.max_cost_micros, cap.max_cost_micros) {
            (Some(base), Some(cap)) => Some(base.min(cap)),
            (base, cap) => base.or(cap),
        },
        idle_ttl_secs: match (base.idle_ttl_secs, cap.idle_ttl_secs) {
            (Some(base), Some(cap)) => Some(base.min(cap)),
            (base, cap) => base.or(cap),
        },
    }
}

fn valid_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn resolve_role(layers: &[Layer], name: &str) -> Result<Option<(AgentProfile, bool)>> {
    for layer in layers.iter().rev() {
        if let Some(role) = load(layer, name)? {
            return Ok(Some((role, layer.trusted)));
        }
    }
    Ok(None)
}

fn load(layer: &Layer, name: &str) -> Result<Option<AgentProfile>> {
    layer
        .markdown(name, PROFILE_LIMIT)
        .map_err(host_error)?
        .map(|text| {
            AgentProfile::parse(name, &text)
                .map_err(|error| GateError::InvalidRequest(error.to_string()).into())
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use octoii_core::{AccessMode, Capability};
    use std::fs;

    use super::*;

    #[test]
    fn workspace_role_does_not_grant_access_budget_or_executable_code() {
        let profile = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let workspace = WorkspaceRegistration {
            id: octoii_core::WorkspaceId([1; 16]),
            root: work.path().canonicalize().unwrap(),
            identity: crate::platform::workspace::workspace_identity(work.path()).unwrap(),
            generation: 1,
        };
        let roles = work.path().join(".octoii/agents");
        fs::create_dir_all(&roles).unwrap();
        fs::write(roles.join("review.md"), concat!(
            "---\ndriver: builtin\naccess_mode: full\nbudget:\n  max_depth: 3\n",
            "  max_total_spawns: 40\nisolation: worktree\ntags: [review]\nrequested_caps: [proc.spawn]\n---\nReview."
        )).unwrap();
        let spec = SpawnRequest {
            kind: ProcKind::Agent,
            access_mode: AccessMode::ReadOnly,
            profile: Some("review".into()),
            inherit_access: true,
            budget: Some(ProcBudget::default()),
            ..SpawnRequest::default()
        };
        let effective = resolve(profile.path(), &workspace, true, spec.clone()).unwrap();
        assert_eq!(effective.access_mode, AccessMode::ReadOnly);
        assert_eq!(effective.budget, spec.budget);
        assert!(effective.granted_caps.is_empty());
        let role = effective.resolved_role.unwrap();
        assert!(role.requested_caps.contains(&Capability::Spawn));
        assert_eq!(
            effective.isolation,
            ProcIsolation::Worktree { base_ref: None }
        );
        assert_eq!(role.tags, ["review"]);
        fs::write(
            roles.join("review.md"),
            "---\ncommand: /bin/echo untrusted\n---\n",
        )
        .unwrap();
        assert!(resolve(profile.path(), &workspace, true, spec).is_err());
    }

    #[test]
    fn matching_roles_use_workspace_then_local_then_synced_markdown() {
        let profile = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let workspace = WorkspaceRegistration {
            id: octoii_core::WorkspaceId([2; 16]),
            root: work.path().canonicalize().unwrap(),
            identity: crate::platform::workspace::workspace_identity(work.path()).unwrap(),
            generation: 1,
        };
        let spec = SpawnRequest {
            kind: ProcKind::Agent,
            profile: Some("review".into()),
            ..SpawnRequest::default()
        };
        for (directory, text) in [
            (profile.path().join("home/agents"), "shared"),
            (profile.path().join("agents"), "local"),
            (work.path().join(".octoii/agents"), "workspace"),
        ] {
            fs::create_dir_all(&directory).unwrap();
            fs::write(
                directory.join("review.md"),
                format!("---\ndriver: builtin\n---\n{text}"),
            )
            .unwrap();
            let role = resolve(profile.path(), &workspace, true, spec.clone())
                .unwrap()
                .resolved_role
                .unwrap();
            assert_eq!(role.prompt, text);
        }
        assert_eq!(list(profile.path()).unwrap().len(), 1);
    }
}
