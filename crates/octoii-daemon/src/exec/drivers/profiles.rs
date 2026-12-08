//! Read a human-controlled role or a workspace declaration without granting authority.

use crate::error::DaemonError;
use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use nix::{libc, unistd::geteuid};
use {
    octoii_core::{AgentProfile, GateError, ProcBudget, ProcIsolation, ProcKind, SpawnRequest},
    octoii_protocol::syscall::AgentSummary,
};

use crate::store::host_error;

const PROFILE_LIMIT: u64 = 128 * 1024;

type Result<T> = std::result::Result<T, DaemonError>;

pub(crate) fn list(root: &Path) -> Result<Vec<AgentSummary>> {
    let root = root.join("agents");
    if !check_directory(&root)? {
        return Ok(Vec::new());
    }
    let mut summaries = Vec::new();
    for entry in fs::read_dir(root).map_err(host_error)? {
        let path = entry.map_err(host_error)?.path();
        if path.extension().is_some_and(|extension| extension == "md")
            && let Some(name) = path.file_stem().and_then(|name| name.to_str())
            && let Some(profile) = load(&path, name)?
        {
            summaries.push(AgentSummary::from(&profile));
        }
    }
    summaries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    Ok(summaries)
}

pub(crate) fn resolve(
    user_root: &Path,
    workspace: &Path,
    human: bool,
    mut request: SpawnRequest,
) -> Result<SpawnRequest> {
    let Some(name) = request.profile.take() else {
        return Ok(request);
    };
    if !valid_name(&name) || request.kind != ProcKind::Agent {
        return Err(GateError::InvalidRequest("invalid Agent role".into()).into());
    }
    let file = format!("{name}.md");
    let profiles = user_root.join("agents");
    let user = if check_directory(&profiles)? {
        load(&profiles.join(&file), &name)?
    } else {
        None
    };
    let (role, trusted) = if let Some(role) = user {
        (role, true)
    } else {
        let settings = workspace.join(".octoii");
        let directory = settings.join("agents");
        if !check_directory(&settings)? || !check_directory(&directory)? {
            return Err(GateError::InvalidRequest("unknown Agent role".into()).into());
        }
        let role = load(&directory.join(file), &name)?
            .ok_or_else(|| GateError::InvalidRequest("unknown Agent role".into()))?;
        (role, false)
    };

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

fn check_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_dir()
                && metadata.uid() == geteuid().as_raw()
                && metadata.mode() & 0o022 == 0 =>
        {
            Ok(true)
        }
        Ok(_) => Err(GateError::InvalidRequest(
            "Agent role directory is not controlled by the local user".into(),
        )
        .into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(host_error(error)),
    }
}

fn load(path: &Path, name: &str) -> Result<Option<AgentProfile>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(host_error(error)),
    };
    let metadata = file.metadata().map_err(host_error)?;
    if !metadata.is_file() || metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
        return Err(GateError::InvalidRequest(
            "Agent role is not controlled by the local user".into(),
        )
        .into());
    }
    let mut text = String::new();
    file.take(PROFILE_LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(host_error)?;
    if text.len() as u64 > PROFILE_LIMIT {
        return Err(GateError::InvalidRequest("Agent role exceeds the size limit".into()).into());
    }
    AgentProfile::parse(name, &text)
        .map(Some)
        .map_err(|error| GateError::InvalidRequest(error.to_string()).into())
}

#[cfg(test)]
mod tests {
    use octoii_core::{AccessMode, Capability};

    use super::*;

    #[test]
    fn workspace_role_does_not_grant_access_budget_or_executable_code() {
        let profile = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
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
        let effective = resolve(profile.path(), work.path(), true, spec.clone()).unwrap();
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
        assert!(resolve(profile.path(), work.path(), true, spec).is_err());
    }
}
