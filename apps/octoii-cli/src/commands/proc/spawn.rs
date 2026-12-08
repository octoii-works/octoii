use std::{io, path::PathBuf};

use clap::{Args, ValueEnum};
use octoii_core::{
    AccessMode, AccountSource, Capability, ContextMode, DirectProvider, DriverKind,
    DriverRequirements, GateError, ProcBudget, ProcHost, ProcIsolation, ProcKind, ProcRef, PtySize,
    SessionId, SkillPrompt, SpawnRequest, WorkMode,
};
use octoii_protocol::syscall::Syscall;

use crate::Result;

#[derive(Args)]
pub(super) struct SpawnArgs {
    #[arg(long)]
    session: SessionId,
    #[arg(long, value_enum, default_value = "command")]
    kind: SpawnKind,
    #[arg(long)]
    profile: Option<String>,
    /// Start an ACP stdio profile by absolute path. Requires --kind agent --access full.
    #[arg(long, conflicts_with = "profile")]
    acp: bool,
    /// Start the Builtin driver with the profile's default model.
    #[arg(long, conflicts_with_all = ["acp", "direct", "profile", "command"])]
    builtin: bool,
    /// Start a native provider using a registered host-local account.
    #[arg(long, value_enum, conflicts_with_all = ["acp", "profile", "command"], requires = "account")]
    direct: Option<SpawnProvider>,
    #[arg(long)]
    account: Option<String>,
    #[arg(long)]
    name: Option<String>,
    #[arg(long, value_enum, default_value = "shared")]
    isolation: Isolation,
    #[arg(long)]
    base_ref: Option<String>,
    /// Send reviewed tracked text changes to the remote Worktree.
    #[arg(long, requires = "host")]
    sync_dirty: bool,
    /// JSON object containing the requested ProcBudget.
    #[arg(long, value_parser = parse_budget)]
    budget: Option<ProcBudget>,
    #[arg(long, conflicts_with_all = ["fork", "handoff"])]
    resume: Option<ProcRef>,
    #[arg(long, conflicts_with = "handoff")]
    fork: Option<ProcRef>,
    #[arg(long, requires = "fork")]
    at_seq: Option<u64>,
    #[arg(long)]
    handoff: Option<ProcRef>,
    #[arg(long, requires = "handoff")]
    include_artifacts: bool,
    #[arg(long, requires = "checkout")]
    host: Option<ProcHost>,
    #[arg(long, requires = "host")]
    checkout: Option<PathBuf>,
    /// Launch the command behind an authenticated remote PTY.
    #[arg(long, requires = "host")]
    pty: bool,
    #[arg(long)]
    pub(super) json: bool,
    #[arg(long)]
    pub(super) show: bool,
    #[arg(long, value_enum)]
    access: Option<SpawnAccess>,
    /// Start Builtin in read-only Plan mode.
    #[arg(long, requires = "builtin", conflicts_with_all = ["access", "command"])]
    plan: bool,
    /// Require the driver to enforce the native-subagent boundary.
    #[arg(long)]
    block_native_subagents: bool,
    /// Require the driver to verify precise native-subagent budgeting.
    #[arg(long)]
    precise_subagent_budget: bool,
    /// Authorize this profile to spawn within its Proc budget.
    #[arg(long)]
    grant_spawn: bool,
    /// Authorize sending ordinary input to owned descendants.
    #[arg(long)]
    grant_send: bool,
    /// Authorize stopping owned descendants.
    #[arg(long)]
    grant_stop: bool,
    /// Allow this profile to request human approval for peer changes.
    #[arg(long)]
    grant_peer_changes: bool,
    /// Request human approval for extension script edits.
    #[arg(long)]
    grant_script_changes: bool,
    /// Allow this Agent to create schedules within its existing budget.
    #[arg(long)]
    grant_schedule: bool,
    /// Allow a managed terminal profile to publish Scene blocks in its Session.
    #[arg(long, conflicts_with_all = ["acp", "builtin", "direct"])]
    grant_artifact_write: bool,
    /// Allow this managed Agent to read authorized Memory scopes.
    #[arg(long, conflicts_with = "sync_snapshot")]
    grant_memory_read: bool,
    /// Allow this managed Agent to change authorized Memory scopes.
    #[arg(long, conflicts_with = "sync_snapshot")]
    grant_memory_write: bool,
    /// Allow an Agent to open a browser in its own Session.
    #[arg(long, conflicts_with = "sync_snapshot")]
    grant_browser_open: bool,
    /// Allow an Agent to inspect its own browser.
    #[arg(long, conflicts_with = "sync_snapshot")]
    grant_browser_read: bool,
    /// Allow an Agent to control its own unclaimed browser.
    #[arg(long, conflicts_with = "sync_snapshot")]
    grant_browser_act: bool,
    /// Allow eligible screenshots of an Agent's own browser.
    #[arg(long, conflicts_with = "sync_snapshot")]
    grant_preview_capture: bool,
    /// Allow eligible visible screens from this PTY profile to sync with its Session.
    #[arg(long, conflicts_with_all = ["acp", "builtin", "direct", "initial_input", "skill_prompt"])]
    sync_snapshot: bool,
    #[arg(long)]
    initial_input: Option<String>,
    #[arg(long, conflicts_with = "skill_prompt")]
    no_skill_prompt: bool,
    #[arg(long)]
    skill_prompt: Option<String>,
    #[arg(
        required_unless_present_any = ["direct", "builtin", "profile"],
        trailing_var_arg = true,
        value_name = "PROGRAM [ARGS]"
    )]
    command: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum SpawnKind {
    Command,
    Agent,
}

#[derive(Clone, Copy, ValueEnum)]
enum SpawnProvider {
    Codex,
    Claude,
}

#[derive(Clone, Copy, ValueEnum)]
enum SpawnAccess {
    ReadOnly,
    Ask,
    Auto,
    Full,
}

#[derive(Clone, Copy, ValueEnum)]
enum Isolation {
    Shared,
    Worktree,
}

fn parse_budget(value: &str) -> std::result::Result<ProcBudget, String> {
    serde_json::from_str(value).map_err(|error| error.to_string())
}

impl SpawnArgs {
    pub(super) fn into_syscall(self) -> Result<Syscall> {
        let Self {
            session,
            kind,
            profile,
            acp,
            builtin,
            direct,
            account,
            name,
            isolation,
            base_ref,
            sync_dirty,
            budget,
            resume,
            fork,
            at_seq,
            handoff,
            include_artifacts,
            host,
            checkout,
            pty,
            json: _,
            show: _,
            access,
            plan,
            block_native_subagents,
            precise_subagent_budget,
            grant_spawn,
            grant_send,
            grant_stop,
            grant_peer_changes,
            grant_script_changes,
            grant_schedule,
            grant_artifact_write,
            grant_memory_read,
            grant_memory_write,
            grant_browser_open,
            grant_browser_read,
            grant_browser_act,
            grant_preview_capture,
            sync_snapshot,
            initial_input,
            no_skill_prompt,
            skill_prompt,
            command,
        } = self;
        let isolation = match (isolation, base_ref) {
            (Isolation::Shared, None) => ProcIsolation::Shared,
            (Isolation::Worktree, base_ref) => ProcIsolation::Worktree { base_ref },
            (Isolation::Shared, Some(_)) => {
                return Err(GateError::InvalidRequest(
                    "--base-ref requires --isolation worktree".into(),
                )
                .into());
            }
        };
        let context = match (resume, fork, handoff) {
            (Some(from), _, _) => ContextMode::Resume { from },
            (_, Some(from), _) => ContextMode::Fork { from, at_seq },
            (_, _, Some(from)) => ContextMode::Handoff {
                from,
                include_artifacts,
            },
            _ => ContextMode::Fresh,
        };
        if sync_dirty && (host.is_none() || !matches!(isolation, ProcIsolation::Worktree { .. })) {
            return Err(GateError::InvalidRequest(
                "--sync-dirty requires --host and --isolation worktree".into(),
            )
            .into());
        }
        if let (Some(executor), Some(checkout)) = (host, checkout) {
            if !matches!(kind, SpawnKind::Command)
                || context != ContextMode::Fresh
                || budget.is_some()
                || initial_input.is_some()
                || command.is_empty()
                || acp
                || builtin
                || direct.is_some()
                || profile.is_some()
                || matches!(access, Some(value) if !matches!(value, SpawnAccess::Full))
                || block_native_subagents
                || precise_subagent_budget
                || grant_spawn
                || grant_send
                || grant_stop
                || grant_peer_changes
                || grant_script_changes
                || grant_schedule
                || grant_artifact_write
                || grant_memory_read
                || grant_memory_write
                || grant_browser_open
                || grant_browser_read
                || grant_browser_act
                || grant_preview_capture
                || sync_snapshot
                || no_skill_prompt
                || skill_prompt.is_some()
            {
                return Err(GateError::Unsupported(
                    "this peer route supports host-native commands".into(),
                )
                .into());
            }
            return Ok(Syscall::SpawnRemote(
                octoii_protocol::syscall::RemoteSpawnRequest {
                    session,
                    executor,
                    checkout,
                    name,
                    command,
                    initial_pty_size: pty.then(PtySize::default),
                    isolation,
                    sync_dirty,
                },
            ));
        }
        let kind = match (kind, profile.is_some()) {
            (SpawnKind::Command, false) => ProcKind::Command,
            _ => ProcKind::Agent,
        };
        if plan && (!builtin || !command.is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Plan mode requires --builtin without a program",
            )
            .into());
        }
        if kind == ProcKind::Command
            && (profile.is_some()
                || acp
                || builtin
                || direct.is_some()
                || grant_spawn
                || grant_send
                || grant_stop
                || grant_peer_changes
                || grant_script_changes
                || grant_schedule
                || grant_artifact_write
                || grant_memory_read
                || grant_memory_write
                || grant_browser_open
                || grant_browser_read
                || grant_browser_act
                || grant_preview_capture
                || sync_snapshot)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Agent launch options require --kind agent",
            )
            .into());
        }
        let (work_mode, access_mode) = match (plan, access.unwrap_or(SpawnAccess::Ask)) {
            (true, _) => (WorkMode::Plan, AccessMode::ReadOnly),
            (false, SpawnAccess::ReadOnly) => (WorkMode::Execute, AccessMode::ReadOnly),
            (false, SpawnAccess::Ask) => (WorkMode::Execute, AccessMode::Ask),
            (false, SpawnAccess::Auto) => (WorkMode::Execute, AccessMode::Auto),
            (false, SpawnAccess::Full) => (WorkMode::Execute, AccessMode::Full),
        };
        let mut command = command.into_iter();
        let program = command.next().unwrap_or_default();
        let driver = match direct {
            Some(provider) => DriverKind::Direct {
                provider: match provider {
                    SpawnProvider::Codex => DirectProvider::Codex,
                    SpawnProvider::Claude => DirectProvider::Claude,
                },
            },
            None if acp => DriverKind::Acp {
                extension_id: "stdio".into(),
            },
            None if builtin => DriverKind::Builtin,
            None => DriverKind::Pty { agent: None },
        };
        let skill_prompt = match skill_prompt {
            Some(prompt) => SkillPrompt::Custom(prompt),
            None if no_skill_prompt => SkillPrompt::Disabled,
            None => SkillPrompt::Default,
        };
        let spec = SpawnRequest {
            program,
            args: command.collect(),
            kind,
            name,
            budget,
            isolation,
            context,
            work_mode,
            access_mode,
            driver,
            profile,
            inherit_access: access.is_none(),
            account_source: account.map(AccountSource::Isolated).unwrap_or_default(),
            requirements: DriverRequirements {
                blocks_native_subagents: block_native_subagents,
                precise_native_subagent_budget: precise_subagent_budget,
                ..DriverRequirements::default()
            },
            initial_input,
            skill_prompt,
            granted_caps: grant_spawn
                .then_some(Capability::Spawn)
                .into_iter()
                .chain(grant_send.then_some(Capability::SendInput))
                .chain(grant_stop.then_some(Capability::KillProcess))
                .chain(grant_peer_changes.then_some(Capability::RequestPeerChange))
                .chain(grant_script_changes.then_some(Capability::RequestScriptChange))
                .chain(grant_schedule.then_some(Capability::Schedule))
                .chain(grant_artifact_write.then_some(Capability::WriteArtifact))
                .chain(grant_memory_read.then_some(Capability::ReadMemory))
                .chain(grant_memory_write.then_some(Capability::WriteMemory))
                .chain(grant_browser_open.then_some(Capability::BrowserOpen))
                .chain(grant_browser_read.then_some(Capability::BrowserRead))
                .chain(grant_browser_act.then_some(Capability::BrowserAct))
                .chain(grant_preview_capture.then_some(Capability::CapturePreview))
                .collect(),
            ..SpawnRequest::default()
        };
        Ok(if sync_snapshot {
            Syscall::SpawnWithPtySnapshots { session, spec }
        } else {
            Syscall::Spawn { session, spec }
        })
    }
}
