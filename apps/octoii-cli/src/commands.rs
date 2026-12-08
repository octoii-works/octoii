use std::{
    env,
    ffi::OsString,
    fs::{File, OpenOptions},
    future,
    io::{self, IsTerminal, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand, ValueEnum};
use nix::{
    sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr},
    unistd::{read, ttyname},
};
use serde::Serialize;
use tokio::{
    io::{AsyncWriteExt, Interest, Stdout, unix::AsyncFd},
    signal::unix::{SignalKind, signal},
};
use {
    octoii_client::client::{OctoiiClient, TerminalFeed},
    octoii_protocol::rpc::{RpcCredential, SOCKET_NAME},
    octoii_protocol::window::{
        BlockPlacement, BlockTarget, RecordedFile, TerminalTarget, WindowAction,
    },
};
use {
    octoii_core::{
        AccessMode, AccountSource, Capability, Cascade, ContextMode, DirectProvider, DriverKind,
        DriverRequirements, GateError, HostId, ProcBudget, ProcHost, ProcInstance, ProcIsolation,
        ProcKind, ProcRef, ProcState, ProcTarget, ProcToken, PtySize, SendReceipt, SessionId,
        SkillPrompt, SpawnRequest, TerminalAttachment, TerminalFrame, TerminalKey, ViewerRole,
        WaitMode, WorkMode, WorkspaceId,
    },
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

use crate::Result;

#[path = "proc_watch.rs"]
mod watch;

const DETACH_KEY: u8 = 0x1d;
const TERMINAL_RESET: &[u8] =
    b"\x1b[?2026l\x1b[?1049l\x1b[?1;6;9;1000;1002;1003;1004;1005;1006;1015;1016;2004l\x1b[?7;25h\x1b[r\x1b>\x1b[0m";

#[derive(Args)]
pub(crate) struct ProcArgs {
    #[command(subcommand)]
    command: ProcCommand,
}

#[derive(Args)]
struct WatchArgs {
    target: ProcRef,
    #[arg(long)]
    since: Option<u64>,
    /// Emit newline-delimited JSON even on a terminal.
    #[arg(long)]
    json: bool,
}

impl WatchArgs {
    async fn follow(self, client: &OctoiiClient) -> Result<()> {
        watch::run(client, self.target, self.since, self.json).await
    }
}

#[derive(Subcommand)]
enum ProcCommand {
    /// Start a command or agent in a Session.
    Spawn(Box<SpawnArgs>),
    /// Deliver text to a Proc or request approval for an exact input.
    Send {
        target: ProcRef,
        #[arg(required_unless_present = "stdin", conflicts_with = "stdin")]
        text: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long = "artifact", conflicts_with = "approval_for")]
        artifacts: Vec<String>,
        #[arg(long)]
        fresh: bool,
        #[arg(long)]
        wait: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, conflicts_with_all = ["fresh", "wait"])]
        approval_for: Option<HostId>,
    },
    /// Wait for any or all targets to settle.
    Wait {
        #[arg(required = true, num_args = 1..)]
        targets: Vec<ProcRef>,
        #[arg(long, conflicts_with = "all")]
        any: bool,
        #[arg(long)]
        all: bool,
        #[arg(long, value_name = "MILLISECONDS")]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Read structured entries or a terminal snapshot and metadata.
    Read {
        target: ProcRef,
        #[arg(long)]
        since: Option<u64>,
        #[arg(long, default_value_t = 0)]
        history: usize,
        #[arg(long)]
        json: bool,
        /// Read committed settled PTY snapshots.
        #[arg(long)]
        snapshots: bool,
        /// Request a settled PTY snapshot now.
        #[arg(long, conflicts_with = "snapshots")]
        capture: bool,
        /// Read the finished remote Worktree diff without applying it.
        #[arg(long, conflicts_with_all = ["since", "history", "snapshots", "capture"])]
        diff: bool,
    },
    /// Stop the target and optionally its entire descendant tree.
    Stop {
        target: ProcRef,
        #[arg(long)]
        cascade: bool,
        #[arg(long)]
        json: bool,
    },
    /// Follow structured entries and open the Inline companion on a terminal.
    Watch(WatchArgs),
    /// Follow a live terminal. Press Ctrl+] to detach.
    Attach {
        target: ProcRef,
        #[arg(long)]
        observe: bool,
        #[arg(long)]
        json: bool,
    },
    /// Review and sign approval for one Session ticket.
    Approve { ticket: String },
    /// Review and sign denial for one Session ticket.
    Deny { ticket: String },
    /// List processes visible to the caller.
    List {
        #[arg(long)]
        session: Option<SessionId>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
struct SpawnArgs {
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
    json: bool,
    #[arg(long)]
    show: bool,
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
    fn into_syscall(self) -> Result<Syscall> {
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

impl ProcArgs {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let client = client(directory).await?;
        let json = match &self.command {
            ProcCommand::Send { json, .. }
            | ProcCommand::Wait { json, .. }
            | ProcCommand::Read { json, .. }
            | ProcCommand::Stop { json, .. }
            | ProcCommand::List { json, .. } => *json,
            ProcCommand::Spawn(args) => args.json,
            _ => false,
        };
        let result = self.execute(&client).await;
        if let Err(error) = &result
            && let Some(gate) = remote_gate(error.as_ref())
            && (json
                || matches!(
                    gate,
                    GateError::ProcBlocked { .. } | GateError::ChildQuotaExceeded { .. }
                ))
        {
            eprintln!("{}", serde_json::to_string(gate)?);
            return Err(Box::new(crate::CommandExit(
                if matches!(gate, GateError::ProcBlocked { .. }) {
                    2
                } else {
                    1
                },
            )));
        }
        result
    }

    async fn execute(self, client: &OctoiiClient) -> Result<()> {
        let (call, json, show) = match self.command {
            ProcCommand::Spawn(args) => {
                let (json, show) = (args.json, args.show);
                let call = args.into_syscall()?;
                if show && matches!(call, Syscall::SpawnRemote(_)) {
                    return Err(GateError::Unsupported(
                        "remote pipe output has no window surface".into(),
                    )
                    .into());
                }
                (call, json, show)
            }
            ProcCommand::Watch(args) => return args.follow(client).await,
            ProcCommand::Send {
                target,
                text,
                stdin,
                artifacts,
                fresh,
                wait,
                json,
                approval_for,
            } => {
                let text = if stdin {
                    read_input()?
                } else {
                    text.ok_or_else(invalid_reply)?
                };
                let call = if let Some(approver) = approval_for {
                    Syscall::RequestApproval {
                        target,
                        approver,
                        text,
                    }
                } else {
                    Syscall::Send {
                        target: ProcTarget::Ref(target),
                        text,
                        artifacts,
                        fresh,
                        wait,
                    }
                };
                (call, json, false)
            }
            ProcCommand::Wait {
                targets,
                any,
                all: _,
                timeout,
                json,
            } => (
                Syscall::Wait {
                    targets,
                    mode: if any { WaitMode::Any } else { WaitMode::All },
                    timeout_ms: timeout,
                },
                json,
                false,
            ),
            ProcCommand::Read {
                target,
                since,
                history,
                json,
                snapshots,
                capture,
                diff,
            } => {
                let call = if let Some(hash) = target.handle.strip_prefix("artifact:") {
                    if since.is_some() || history != 0 || snapshots || capture || diff {
                        return Err(GateError::InvalidRequest(
                            "artifact reads do not accept terminal options".into(),
                        )
                        .into());
                    }
                    let mut digest = [0; 32];
                    hex::decode_to_slice(hash, &mut digest)?;
                    Syscall::ReadArtifact {
                        session: None,
                        host: target.host,
                        digest,
                    }
                } else if diff {
                    Syscall::ReadWorktreeDiff { target }
                } else if snapshots || capture {
                    let target = proc_instance(client, target).await?;
                    if snapshots {
                        Syscall::PtySnapshots {
                            target,
                            after: since,
                        }
                    } else {
                        Syscall::PublishPtySnapshot { target }
                    }
                } else {
                    Syscall::Read {
                        target,
                        since,
                        history_lines: history,
                    }
                };
                (call, json, false)
            }
            ProcCommand::Stop {
                target,
                cascade,
                json,
            } => (
                Syscall::Stop {
                    target,
                    cascade: if cascade { Cascade::All } else { Cascade::No },
                },
                json,
                false,
            ),
            ProcCommand::Attach {
                target,
                observe,
                json,
            } => {
                return attach(client, target, observe, json).await;
            }
            ProcCommand::Approve { ticket } => return decide(client, ticket, true).await,
            ProcCommand::Deny { ticket } => return decide(client, ticket, false).await,
            ProcCommand::List { session, json } => (Syscall::List { session }, json, false),
        };
        match client.call_syscall(call).await? {
            SyscallReply::Spawned(record) => {
                if json {
                    print_json(&record)?;
                } else if matches!(
                    record.driver,
                    DriverKind::RemoteCommand | DriverKind::RemoteTerminal
                ) {
                    println!(
                        "{}/{}",
                        record.host,
                        record.name.as_deref().unwrap_or(&record.display_ref)
                    );
                } else {
                    println!("{}", record.id);
                }
                if show {
                    let reference = ProcRef::local(record.id.to_string());
                    let target = if record.driver.has_entries() {
                        BlockTarget::Agent(reference)
                    } else {
                        BlockTarget::Terminal(reference)
                    };
                    client
                        .window_action(WindowAction::Open {
                            session: record.session_id,
                            target,
                            place: BlockPlacement::Right,
                            focus: Some(false),
                        })
                        .await?;
                }
                if record.state == ProcState::Unknown {
                    return Err(Box::new(crate::CommandExit(1)));
                }
            }
            SyscallReply::Processes(records) => print_json(&records)?,
            SyscallReply::Entries(page) => print_json(&page)?,
            SyscallReply::ArtifactData(bytes) => {
                if json {
                    print_json(&bytes)?;
                } else {
                    io::stdout().write_all(&bytes)?;
                }
            }

            SyscallReply::PtySnapshots(page) => print_json(&page)?,
            SyscallReply::PtySnapshotPublished(receipt) => print_json(&receipt)?,
            SyscallReply::Approval(ticket) => {
                print_json(&serde_json::json!({
                    "locator": format!("{}/{}", ticket.session, hex::encode(ticket.id.0)),
                    "ticket": ticket,
                }))?;
            }
            SyscallReply::Sent(receipt) => {
                print_json(&receipt)?;
                require_delivery(receipt)?;
            }
            SyscallReply::Waited(waited) => {
                print_json(&waited)?;
                let records = waited.processes;
                if records
                    .iter()
                    .any(|record| matches!(record.state, ProcState::Blocked { .. }))
                {
                    for record in &records {
                        if matches!(record.state, ProcState::Blocked { .. }) {
                            eprintln!(
                                "{}",
                                serde_json::to_string(&GateError::ProcBlocked {
                                    ticket_id: record.state.blocked_ticket().map(str::to_owned),
                                })?
                            );
                        }
                    }
                    return Err(Box::new(crate::CommandExit(2)));
                }
                if waited
                    .turn
                    .is_some_and(|turn| turn.outcome != octoii_core::NoticeKind::Completed)
                    || records.iter().any(|record| {
                        !matches!(
                            record.state,
                            ProcState::Idle | ProcState::Exited { code: Some(0) }
                        )
                    })
                {
                    return Err(Box::new(crate::CommandExit(1)));
                }
            }
            SyscallReply::Pipe(read) => print_json(&read)?,
            SyscallReply::WorktreeDiff(diff) if json => print_json(&diff)?,
            SyscallReply::WorktreeDiff(diff) => print!("{}", diff.patch),
            SyscallReply::Terminal(read) if json => print_json(&read)?,
            SyscallReply::Terminal(read) => {
                let screen = read.screen;
                if let Some(history) = screen.history_tail.filter(|history| !history.is_empty()) {
                    println!("{history}");
                }
                for fragment in read.fragments {
                    println!("{}", fragment.text);
                }
                println!("{}", screen.visible_text);
                if let Some(reason) = screen.incomplete_reason {
                    eprintln!("Partial terminal read ({reason:?})");
                }
                if read.scrollback_gap {
                    eprintln!("Some requested scrollback is unavailable");
                }
            }
            SyscallReply::Stopped(instances) => print_json(&instances)?,
            _ => return Err(invalid_reply()),
        }
        Ok(())
    }
}

fn remote_gate<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a GateError> {
    use {octoii_client::client::RpcClientError, octoii_protocol::rpc::RpcError};
    match error.downcast_ref::<RpcClientError>() {
        Some(RpcClientError::Remote(error)) => match error.as_ref() {
            RpcError::Gate(gate) => Some(gate),
            _ => None,
        },
        _ => None,
    }
}

fn read_input() -> Result<String> {
    const MAX: u64 = 128 * 1024;
    let mut input = String::new();
    io::stdin().take(MAX + 1).read_to_string(&mut input)?;
    if input.len() as u64 > MAX {
        return Err(
            GateError::InvalidRequest("standard input exceeds the input budget".into()).into(),
        );
    }
    Ok(input)
}

async fn decide(client: &OctoiiClient, ticket: String, approved: bool) -> Result<()> {
    let (review, script) = match client
        .call_syscall(Syscall::ReviewApproval {
            ticket: ticket.clone(),
        })
        .await?
    {
        SyscallReply::ApprovalReview(review) => (review, false),
        SyscallReply::ScriptApprovalReview(review) => (review, true),
        _ => return Err(invalid_reply()),
    };
    let mut tty = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    let decision = if approved { "approve" } else { "deny" };
    writeln!(tty, "Ticket {ticket} for {:?}", review.ticket.target)?;
    if script {
        for line in review.text.lines() {
            let color = match line.as_bytes().first() {
                Some(b'+') => "\x1b[32m",
                Some(b'-') => "\x1b[31m",
                _ => "",
            };
            let mut escaped = String::new();
            for ch in line.chars() {
                if ch.is_control()
                    || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                {
                    escaped.extend(ch.escape_default());
                } else {
                    escaped.push(ch);
                }
            }
            writeln!(tty, "{color}{escaped}\x1b[0m")?;
        }
    } else {
        writeln!(tty, "Input: {:?}", review.text)?;
    }
    writeln!(tty, "Type {decision} to sign:")?;
    tty.flush()?;
    let mut confirmation = String::new();
    io::BufRead::read_line(&mut io::BufReader::new(tty), &mut confirmation)?;
    if confirmation.trim_end() != decision {
        return Err(io::Error::other("approval decision cancelled").into());
    }
    let review_digest = review.ticket.review_digest();
    match client
        .call_syscall(Syscall::DecideApproval {
            ticket,
            approved,
            review_digest,
        })
        .await?
    {
        SyscallReply::Ack => println!("Submitted for settlement"),
        SyscallReply::Peer(reply) => print_json(&reply)?,
        _ => return Err(invalid_reply()),
    }
    Ok(())
}

async fn proc_instance(client: &OctoiiClient, target: ProcRef) -> Result<ProcInstance> {
    let SyscallReply::Process(record) = client.call_syscall(Syscall::Get { target }).await? else {
        return Err(invalid_reply());
    };
    Ok(record.instance())
}

fn require_delivery(receipt: SendReceipt) -> Result<()> {
    match receipt {
        SendReceipt::Written | SendReceipt::Queued => Ok(()),
        SendReceipt::Cancelled(reason) => {
            Err(io::Error::other(format!("input was cancelled ({reason:?})")).into())
        }
        SendReceipt::PendingTimeout => {
            Err(io::Error::new(io::ErrorKind::TimedOut, "input is still pending").into())
        }
    }
}

#[derive(Args)]
pub(crate) struct SessionArgs {
    #[command(subcommand)]
    command: SessionCommand,
}

#[derive(Subcommand)]
enum SessionCommand {
    /// List sessions visible to the caller.
    List,
    /// Inspect a session.
    Read { session: SessionId },
    /// Relocate a Workspace after its active Procs have settled.
    RelocateWorkspace {
        workspace: WorkspaceId,
        destination: PathBuf,
    },
    /// Create a session and print its ID.
    Create {
        /// Registered workspace ID or local path to register.
        #[arg(long, value_name = "PATH_OR_ID")]
        workspace: PathBuf,
        /// Register a local checkout under an exact shared Workspace ID.
        #[arg(long)]
        workspace_id: Option<WorkspaceId>,
        #[arg(long)]
        title: Option<String>,
    },
}

impl SessionArgs {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let client = client(directory).await?;
        match self.command {
            SessionCommand::List => match client.call_syscall(Syscall::SessionList).await? {
                SyscallReply::Sessions(sessions) => print_json(&sessions),
                _ => Err(invalid_reply()),
            },
            SessionCommand::Read { session } => {
                match client
                    .call_syscall(Syscall::SessionRead { session })
                    .await?
                {
                    SyscallReply::Session(record) => print_json(&record),
                    _ => Err(invalid_reply()),
                }
            }
            SessionCommand::RelocateWorkspace {
                workspace,
                destination,
            } => {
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
            SessionCommand::Create {
                workspace,
                workspace_id,
                title,
            } => {
                let title = title.unwrap_or_else(|| "Untitled session".into());
                let workspace = match workspace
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
                        SyscallReply::Workspace(record) => record.id,
                        _ => return Err(invalid_reply()),
                    },
                };
                match client
                    .call_syscall(Syscall::SessionCreate { workspace, title })
                    .await?
                {
                    SyscallReply::Session(record) => {
                        println!("{}", record.id);
                        Ok(())
                    }
                    _ => Err(invalid_reply()),
                }
            }
        }
    }
}

#[derive(Args)]
pub(crate) struct UiArgs {
    /// Print the Display Server command guide.
    #[arg(long)]
    skill: bool,
    #[command(subcommand)]
    command: Option<UiVerb>,
}

#[derive(Subcommand)]
enum UiVerb {
    /// List visible controlled panes.
    Ls,
    /// Show the current mode and Follow state.
    Status,
    /// Open a controlled Block.
    Open {
        #[arg(value_enum)]
        kind: UiKind,
        #[arg(long)]
        session: SessionId,
        #[arg(long)]
        target: String,
        #[arg(long)]
        focus: Option<bool>,
        #[arg(long, value_enum, default_value = "replace")]
        place: UiPlacement,
        /// Committed entry sequence for a recorded diff.
        #[arg(long)]
        seq: Option<u64>,
        /// Recorded file path within the file-edit item.
        #[arg(long)]
        path: Option<String>,
    },
    /// Focus the pane containing this Block.
    Focus { block: octoii_core::BlockRef },
    /// Execute a registered action supported by the Display Server.
    Action {
        #[arg(value_name = "ID")]
        id: String,
        enabled: Option<bool>,
    },
    /// Export the authorized panes in the current window.
    Shot {
        path: Option<PathBuf>,
        /// Request terminal pixels, subject to separate capture authorization.
        #[arg(long)]
        include_terminal: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum UiKind {
    Terminal,
    Agent,
    Diff,
    File,
    Artifact,
    Scene,
}

#[derive(Clone, Copy, ValueEnum)]
enum UiPlacement {
    Replace,
    Right,
    Down,
    Peek,
}

impl UiArgs {
    pub(crate) fn wants_skill(&self) -> bool {
        self.skill
    }

    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        self.execute(directory).await.map_err(structured_ui_error)
    }

    async fn execute(self, directory: &Path) -> Result<()> {
        if self.skill {
            if self.command.is_some() {
                return Err(ui_argument("--skill expects no display command"));
            }
            println!(
                "Octoii {} Display Server guide

Start Octoii Desktop for this profile. Use octoii ui ls or status to inspect its window.
Open a Proc's host-generated report with ui open artifact --session ID --target PROC_ID.
Use ui open terminal or ui open agent with the same session and target options.
Use ui open diff or ui open file with --seq SEQUENCE and --path PATH for a recorded edit.
Use ui open scene with the view_id returned by tools.view.open. A managed terminal agent
needs --grant-artifact-write at launch to publish Scenes.
Use ui focus SESSION/BLOCK, ui action chrome.focus, or ui action chrome.follow true.
Use ui shot [PATH] to export the active authorized Artifact pane.",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        let command = match self
            .command
            .ok_or_else(|| ui_argument("supply a display command or --skill"))?
        {
            UiVerb::Ls => WindowAction::List,
            UiVerb::Status => WindowAction::Status,
            UiVerb::Open {
                kind,
                session,
                target,
                focus,
                place,
                seq,
                path,
            } => {
                let target = match kind {
                    UiKind::Terminal => BlockTarget::Terminal(target.parse()?),
                    UiKind::Agent => BlockTarget::Agent(target.parse()?),
                    UiKind::Diff | UiKind::File => {
                        let file = RecordedFile {
                            proc: target.parse()?,
                            seq: seq
                                .ok_or_else(|| ui_argument("a recorded file requires --seq"))?,
                            path: path
                                .ok_or_else(|| ui_argument("a recorded file requires --path"))?,
                        };
                        match kind {
                            UiKind::Diff => BlockTarget::Diff(file),
                            _ => BlockTarget::File(file),
                        }
                    }
                    UiKind::Artifact => BlockTarget::Artifact(target),
                    UiKind::Scene => BlockTarget::Scene(target),
                };
                let place = match place {
                    UiPlacement::Replace => BlockPlacement::Replace,
                    UiPlacement::Right => BlockPlacement::Right,
                    UiPlacement::Down => BlockPlacement::Down,
                    UiPlacement::Peek => BlockPlacement::Peek,
                };
                WindowAction::Open {
                    session,
                    target,
                    place,
                    focus,
                }
            }
            UiVerb::Focus { block } => WindowAction::Focus { block },
            UiVerb::Action { id, enabled } => match (id.as_str(), enabled) {
                ("chrome.focus", None) => WindowAction::ToggleFocus,
                ("chrome.follow", enabled) => WindowAction::FocusFollow {
                    enabled: enabled.unwrap_or(true),
                },
                ("chrome.focus", Some(_)) => {
                    return Err(ui_argument("chrome.focus takes no argument"));
                }
                _ => {
                    return Err(ui_argument(
                        "ui action supports chrome.focus and chrome.follow [true|false]",
                    ));
                }
            },
            UiVerb::Shot {
                path,
                include_terminal,
            } => WindowAction::Shot {
                path,
                include_terminal,
            },
        };
        let (directory, credential) = display_origin(directory, false).await?;
        let reply = OctoiiClient::new(directory.join(SOCKET_NAME), credential)
            .window_action(command)
            .await?;
        print_json(&reply)
    }
}

pub(crate) async fn issue_window_ticket(directory: &Path, launch_daemon: bool) -> Result<()> {
    let (directory, credential) = display_origin(directory, launch_daemon)
        .await
        .map_err(structured_ui_error)?;
    let ticket = OctoiiClient::new(directory.join(SOCKET_NAME), credential)
        .issue_window_ticket()
        .await
        .map_err(|error| structured_ui_error(Box::new(error)))?;
    let mut output = tokio::io::stdout();
    output.write_all(ticket.bytes()).await?;
    output.flush().await?;
    Ok(())
}

async fn display_origin(directory: &Path, launch_daemon: bool) -> Result<(PathBuf, RpcCredential)> {
    if let Some((socket, credential)) = managed_origin(
        env::var_os("OCTOII_SOCK"),
        env::var_os("OCTOII_TOKEN"),
        env::var_os("OCTOII_PROC_ID").is_some() || env::var_os("OCTOII_SESSION_ID").is_some(),
    )? {
        if socket.file_name() != Some(std::ffi::OsStr::new(SOCKET_NAME)) {
            return Err(GateError::Unauthorized.into());
        }
        let directory = socket.parent().ok_or(GateError::Unauthorized)?.to_owned();
        Ok((directory, credential))
    } else {
        let credential = if launch_daemon {
            ensure_started(directory, &crate::daemon::launcher()?).await?
        } else {
            RpcCredential::Host(crate::credentials::load_host(directory)?)
        };
        Ok((directory.to_owned(), credential))
    }
}

fn ui_argument(message: &'static str) -> Box<dyn std::error::Error> {
    io::Error::new(io::ErrorKind::InvalidInput, message).into()
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct StructuredUiError(String);

fn structured_ui_error(error: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
    use {octoii_client::client::RpcClientError, octoii_protocol::rpc::RpcError};
    let details = match error.downcast_ref::<RpcClientError>() {
        Some(RpcClientError::Remote(error)) => match error.as_ref() {
            RpcError::Window(error) => serde_json::to_value(error).unwrap_or_default(),
            error => serde_json::to_value(error).unwrap_or_default(),
        },
        _ => serde_json::Value::Null,
    };
    let output =
        serde_json::json!({"error": "display", "message": error.to_string(), "detail": details});
    Box::new(StructuredUiError(output.to_string()))
}

pub(crate) fn print_skill() {
    println!(
        "Octoii {} Agent-OS guide

Create a session with octoii session create --workspace PATH.
Run a command with octoii proc spawn --session SESSION -- PROGRAM [ARGS].
Use proc list to find processes by name. Use --name to name a process within its Session.
Use proc send REF --stdin for piped input, --wait to await this turn, and --fresh to reset an idle child.
Use proc wait REF... --any or --all to await a group. Use proc read REF --since SEQ --json for incremental output.
A settled command exits 0 on success, 1 on failure, or 2 when blocked on input.
Use proc stop REF --cascade to stop the entire descendant tree.
Use proc watch to open the Inline companion for a structured Proc.
Use proc attach to follow a terminal. Ctrl+] detaches the viewer.
Use proc approve or proc deny SESSION/TICKET to review and sign a paired-device decision.
Authorized agents can use peer list and peer status. Peer changes require explicit human approval.
Use memory list or memory search QUERY to find scoped notes, then memory get ID for the body.
Use memory set ID --scope SCOPE --title TITLE --stdin to share durable knowledge. Keep credentials out of Memory.
Use proc spawn --profile NAME to load a declared Agent role within the current access and budget.
Use browser open --client URL or browser open --host HOST --port PORT, then browser observe HANDLE for element refs and diagnostics.
Use browser act HANDLE OP only on your own unclaimed ephemeral Browser, and browser close HANDLE to release it.
Use browser list --json to find visible Browser handles. HostPort needs a receiver-approved port in the same workspace.
Use browser observe HANDLE --screenshot --json to record authorized Host evidence. Read the PNG with proc read HOST/artifact:DIGEST.
Use schedule list and schedule create to manage authorized Session tasks. Periodic Agent tasks need a bounded lifetime and a cadence of at least 60 seconds.
Use config edit FILE.ts --stdin to request a reviewed script change. A separate human signs the exact diff.
Use octoii exec --help for CodeMode. Run octoii ui --skill for the desktop guide.

Managed calls use the supplied Proc credential and are checked by the local daemon.",
        env!("CARGO_PKG_VERSION")
    );
}

pub(crate) async fn client(directory: &Path) -> Result<OctoiiClient> {
    if let Some(client) = managed_environment()? {
        return Ok(client);
    }
    let credential = ensure_started(directory, &crate::daemon::launcher()?).await?;
    Ok(OctoiiClient::new(directory.join(SOCKET_NAME), credential))
}

pub(crate) async fn ensure_started(
    directory: &Path,
    executable: &Path,
) -> io::Result<RpcCredential> {
    #[cfg(target_os = "linux")]
    let unlock_socket = Some(directory.join(crate::daemon::UNLOCK_SOCKET));
    #[cfg(not(target_os = "linux"))]
    let unlock_socket: Option<PathBuf> = None;
    octoii_client::daemon_launch::ensure_daemon(
        directory,
        executable,
        unlock_socket.as_deref(),
        |directory| crate::credentials::load_host(directory).map(RpcCredential::Host),
    )
    .await
}

pub(crate) fn existing_client(directory: &Path) -> Result<OctoiiClient> {
    managed_environment()?.map_or_else(|| host_client(directory), Ok)
}

fn managed_environment() -> Result<Option<OctoiiClient>> {
    managed_client(
        env::var_os("OCTOII_SOCK"),
        env::var_os("OCTOII_TOKEN"),
        env::var_os("OCTOII_PROC_ID").is_some() || env::var_os("OCTOII_SESSION_ID").is_some(),
    )
}

fn host_client(directory: &Path) -> Result<OctoiiClient> {
    let credential = crate::credentials::load_host(directory)?;
    Ok(OctoiiClient::new(
        directory.join(SOCKET_NAME),
        RpcCredential::Host(credential),
    ))
}

pub(crate) fn managed_only_client() -> Result<OctoiiClient> {
    managed_client(
        env::var_os("OCTOII_SOCK"),
        env::var_os("OCTOII_TOKEN"),
        true,
    )?
    .ok_or_else(|| GateError::Unauthorized.into())
}

fn managed_client(
    socket: Option<OsString>,
    token: Option<OsString>,
    managed: bool,
) -> Result<Option<OctoiiClient>> {
    Ok(managed_origin(socket, token, managed)?
        .map(|(socket, credential)| OctoiiClient::new(socket, credential)))
}

fn managed_origin(
    socket: Option<OsString>,
    token: Option<OsString>,
    managed: bool,
) -> Result<Option<(PathBuf, RpcCredential)>> {
    match (socket, token) {
        (None, None) if !managed => Ok(None),
        (Some(socket), Some(token)) if !socket.is_empty() => {
            let token = ProcToken::parse_env(token.to_str().ok_or(GateError::Unauthorized)?)?;
            Ok(Some((socket.into(), RpcCredential::Proc(token))))
        }
        _ => Err(GateError::Unauthorized.into()),
    }
}

fn print_json(data: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(data)?);
    Ok(())
}

fn invalid_reply() -> Box<dyn std::error::Error> {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unexpected Agent-OS daemon response",
    )
    .into()
}

#[derive(PartialEq, Eq)]
enum AttachEnd {
    Detached,
    Ended,
    Resync,
}

struct AttachOptions {
    interactive: bool,
    terminal_output: bool,
    json: bool,
    role: ViewerRole,
}

async fn attach(client: &OctoiiClient, target: ProcRef, observe: bool, json: bool) -> Result<()> {
    let terminal_output = !json && io::stdout().is_terminal();
    let interactive = !observe && terminal_output && io::stdin().is_terminal();
    let options = AttachOptions {
        interactive,
        terminal_output,
        json,
        role: if !observe && (interactive || json) {
            ViewerRole::Controller
        } else {
            ViewerRole::Observer
        },
    };
    let mut output = tokio::io::stdout();
    let mut displayed = false;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let result = tokio::select! {
        result = attach_stream(client, &target, &options, &mut output, &mut displayed) => result,
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        _ = hangup.recv() => Ok(()),
    };
    if displayed {
        let restored = reset_terminal(&mut output).await;
        result.and(restored)
    } else {
        result
    }
}

async fn attach_stream(
    client: &OctoiiClient,
    target: &ProcRef,
    options: &AttachOptions,
    output: &mut Stdout,
    displayed: &mut bool,
) -> Result<()> {
    loop {
        let mut frames = client
            .observe_terminal(TerminalTarget::Proc {
                target: target.clone(),
                role: options.role,
            })
            .await?;
        let attachment = frames.attachment.clone();
        if options.role == ViewerRole::Controller && attachment.owner_epoch.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "terminal input already has an owner",
            )
            .into());
        }
        if options.interactive && resize_to_terminal(client, &attachment).await? {
            // Wait for invalidation of the snapshot taken at the previous size.
            loop {
                match frames.next_frame().await? {
                    Some(TerminalFrame::Data { .. } | TerminalFrame::Metadata(_)) => (),
                    Some(TerminalFrame::ResyncRequired) => break,
                    None => return Ok(()),
                }
            }
            continue;
        }
        let input = options.interactive.then(RawInput::activate).transpose()?;
        if options.json {
            write_json_line(output, &attachment).await?;
        } else {
            if options.terminal_output {
                *displayed = true;
                reset_terminal(output).await?;
            }
            output.write_all(&attachment.ansi).await?;
            output.flush().await?;
        }
        let end = tokio::select! {
            result = render_frames(&mut frames, output, attachment.stream_offset, options.json) => result?,
            result = read_keys(input.as_ref(), client, &attachment) => result?,
            result = watch_terminal_size(options.interactive, client, &attachment) => result?,
        };
        drop(input);
        match end {
            AttachEnd::Detached => {
                let reply = client
                    .call_syscall(Syscall::Detach {
                        target: attachment.target,
                        viewer: attachment.viewer,
                        attachment_gen: attachment.attachment_gen,
                    })
                    .await?;
                return match reply {
                    SyscallReply::Ack => Ok(()),
                    _ => Err(invalid_reply()),
                };
            }
            AttachEnd::Ended => return Ok(()),
            AttachEnd::Resync => {
                drop(frames);
                if options.json {
                    return Ok(());
                }
            }
        }
    }
}

async fn reset_terminal(output: &mut Stdout) -> Result<()> {
    output.write_all(TERMINAL_RESET).await?;
    output.flush().await?;
    Ok(())
}

async fn write_json_line(output: &mut Stdout, data: &impl Serialize) -> Result<()> {
    let mut encoded = serde_json::to_vec(data)?;
    encoded.push(b'\n');
    output.write_all(&encoded).await?;
    output.flush().await?;
    Ok(())
}

async fn render_frames(
    frames: &mut TerminalFeed,
    output: &mut Stdout,
    mut next_offset: u64,
    json: bool,
) -> Result<AttachEnd> {
    while let Some(frame) = frames.next_frame().await? {
        if matches!(frame, TerminalFrame::Metadata(_)) {
            if json {
                write_json_line(output, &frame).await?;
            }
            continue;
        }
        let TerminalFrame::Data {
            stream_offset,
            ref bytes,
        } = frame
        else {
            if json {
                write_json_line(output, &frame).await?;
            }
            return Ok(AttachEnd::Resync);
        };
        if stream_offset != next_offset {
            if json {
                write_json_line(output, &TerminalFrame::ResyncRequired).await?;
            }
            return Ok(AttachEnd::Resync);
        }
        next_offset = next_offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(invalid_reply)?;
        if json {
            write_json_line(output, &frame).await?;
        } else {
            output.write_all(bytes).await?;
            output.flush().await?;
        }
    }
    Ok(AttachEnd::Ended)
}

async fn read_keys(
    input: Option<&AsyncFd<RawInput>>,
    client: &OctoiiClient,
    attachment: &TerminalAttachment,
) -> Result<AttachEnd> {
    let Some(input) = input else {
        return future::pending().await;
    };
    let owner_epoch = attachment.owner_epoch.ok_or_else(invalid_reply)?;
    let mut buffer = [0; 4096];
    loop {
        let mut ready = input.readable().await?;
        let Ok(read) =
            ready.try_io(|fd| read(&fd.get_ref().fd, &mut buffer).map_err(io::Error::from))
        else {
            continue;
        };
        let bytes = &buffer[..read?];
        let detach = bytes.iter().position(|&byte| byte == DETACH_KEY);
        let keys = &bytes[..detach.unwrap_or(bytes.len())];
        if !keys.is_empty() {
            let reply = client
                .call_syscall(Syscall::Keys {
                    target: attachment.target,
                    viewer: attachment.viewer,
                    attachment_gen: attachment.attachment_gen,
                    owner_epoch,
                    keys: vec![TerminalKey::Bytes(keys.to_vec())],
                })
                .await?;
            let SyscallReply::Sent(receipt) = reply else {
                return Err(invalid_reply());
            };
            require_delivery(receipt)?;
        }
        if bytes.is_empty() || detach.is_some() {
            return Ok(AttachEnd::Detached);
        }
    }
}

async fn watch_terminal_size(
    interactive: bool,
    client: &OctoiiClient,
    attachment: &TerminalAttachment,
) -> Result<AttachEnd> {
    if !interactive {
        return future::pending().await;
    }
    let mut changes = signal(SignalKind::window_change())?;
    while changes.recv().await.is_some() {
        resize_to_terminal(client, attachment).await?;
    }
    Ok(AttachEnd::Ended)
}

async fn resize_to_terminal(
    client: &OctoiiClient,
    attachment: &TerminalAttachment,
) -> Result<bool> {
    let fd = io::stdout();
    let mut winsize = nix::libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: stdout remains open and TIOCGWINSZ writes to our initialized winsize.
    let status = unsafe { nix::libc::ioctl(fd.as_raw_fd(), nix::libc::TIOCGWINSZ, &mut winsize) };
    if status < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let size = PtySize {
        cols: winsize.ws_col,
        rows: winsize.ws_row,
    };
    if !size.is_valid() || size == attachment.size {
        return Ok(false);
    }
    let owner_epoch = attachment.owner_epoch.ok_or_else(invalid_reply)?;
    let reply = client
        .call_syscall(Syscall::Resize {
            target: attachment.target,
            viewer: attachment.viewer,
            attachment_gen: attachment.attachment_gen,
            owner_epoch,
            size,
        })
        .await?;
    match reply {
        SyscallReply::Ack => Ok(true),
        _ => Err(invalid_reply()),
    }
}

struct RawInput {
    fd: File,
    modes: Termios,
}

impl RawInput {
    fn activate() -> io::Result<AsyncFd<Self>> {
        // A fresh file description keeps nonblocking input independent of shell stdio.
        let fd = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY)
            .open(ttyname(io::stdin())?)?;
        let state = Self {
            modes: tcgetattr(&fd)?,
            fd,
        };
        let mut raw = state.modes.clone();
        cfmakeraw(&mut raw);
        tcsetattr(&state.fd, SetArg::TCSANOW, &raw)?;
        // SAFETY: RawInput owns a stable open descriptor for the registration's lifetime.
        unsafe { AsyncFd::register_with_interest(state, Interest::READABLE) }
            .map_err(io::Error::from)
    }
}

impl AsRawFd for RawInput {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Drop for RawInput {
    fn drop(&mut self) {
        let _ = tcsetattr(&self.fd, SetArg::TCSANOW, &self.modes);
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Command};

    #[test]
    fn spawn_preserves_program_arguments_and_explicit_agent_grants() {
        let session = SessionId([9; 16]).to_string();
        let cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "spawn",
            "--session",
            &session,
            "--kind",
            "agent",
            "--profile",
            "reviewer",
            "--grant-spawn",
            "--grant-artifact-write",
            "--no-skill-prompt",
            "--",
            "review",
            "--version",
        ])
        .unwrap();
        let Command::Proc(ProcArgs {
            command: ProcCommand::Spawn(args),
        }) = cli.command
        else {
            panic!("expected proc spawn");
        };
        let Syscall::Spawn { session, spec } = args.into_syscall().unwrap() else {
            panic!("expected spawn syscall");
        };
        assert_eq!(session, SessionId([9; 16]));
        assert_eq!(spec.kind, ProcKind::Agent);
        assert_eq!(spec.program, "review");
        assert_eq!(spec.args, ["--version"]);
        assert_eq!(spec.driver, DriverKind::Pty { agent: None });
        assert!(spec.granted_caps.contains(&Capability::Spawn));
        assert!(spec.granted_caps.contains(&Capability::WriteArtifact));
        assert_eq!(spec.skill_prompt, SkillPrompt::Disabled);
    }

    #[test]
    fn plan_launch_requests_read_only_builtin() {
        let session = SessionId([9; 16]).to_string();
        let cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "spawn",
            "--session",
            &session,
            "--kind",
            "agent",
            "--builtin",
            "--plan",
        ])
        .unwrap();
        let Command::Proc(ProcArgs {
            command: ProcCommand::Spawn(args),
        }) = cli.command
        else {
            panic!("expected proc spawn");
        };
        let Syscall::Spawn { spec, .. } = args.into_syscall().unwrap() else {
            panic!("expected spawn syscall");
        };
        assert_eq!(spec.driver, DriverKind::Builtin);
        assert_eq!(
            (spec.work_mode, spec.access_mode),
            (WorkMode::Plan, AccessMode::ReadOnly)
        );
        assert!(
            Cli::try_parse_from([
                "octoii",
                "proc",
                "spawn",
                "--session",
                &session,
                "--kind",
                "agent",
                "--plan",
                "--",
                "/bin/sh",
            ])
            .is_err()
        );
    }

    #[test]
    fn managed_environment_must_authenticate_even_with_missing_or_invalid_bearer() {
        let token = "4f".repeat(32);
        assert!(managed_client(None, None, true).is_err());
        assert!(managed_client(Some("/tmp/octoii.sock".into()), None, true).is_err());
        assert!(managed_client(None, Some(token.clone().into()), true).is_err());
        assert!(managed_client(Some("/tmp/octoii.sock".into()), Some("bad".into()), true).is_err());
        assert!(managed_client(None, None, false).unwrap().is_none());
        assert!(
            managed_client(Some("/tmp/octoii.sock".into()), Some(token.into()), true)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn remote_spawn_rejects_unsupported_access_and_grants() {
        let session = SessionId([3; 16]).to_string();
        for options in [
            &["--access", "read-only"][..],
            &["--grant-spawn"][..],
            &["--sync-dirty"][..],
        ] {
            let command = [
                "octoii",
                "proc",
                "spawn",
                "--session",
                &session,
                "--host",
                "vps",
                "--checkout",
                "/repo",
            ]
            .into_iter()
            .chain(options.iter().copied())
            .chain(["--", "/bin/sh"]);
            let cli = Cli::try_parse_from(command).unwrap();
            let Command::Proc(ProcArgs {
                command: ProcCommand::Spawn(args),
            }) = cli.command
            else {
                panic!("expected remote spawn");
            };
            assert!(args.into_syscall().is_err());
        }
    }

    #[test]
    fn remote_spawn_carries_explicit_worktree_and_dirty_transfer() {
        let session = SessionId([3; 16]).to_string();
        let cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "spawn",
            "--session",
            &session,
            "--host",
            "vps",
            "--checkout",
            "/repo",
            "--isolation",
            "worktree",
            "--sync-dirty",
            "--base-ref",
            "main",
            "--",
            "/bin/sh",
        ])
        .unwrap();
        let Command::Proc(ProcArgs {
            command: ProcCommand::Spawn(args),
        }) = cli.command
        else {
            panic!("expected remote spawn");
        };
        let Syscall::SpawnRemote(request) = args.into_syscall().unwrap() else {
            panic!("expected remote request");
        };
        assert!(request.sync_dirty);
        assert_eq!(
            request.isolation,
            ProcIsolation::Worktree {
                base_ref: Some("main".into())
            }
        );
        assert!(
            Cli::try_parse_from([
                "octoii", "proc", "read", "vps/task", "--diff", "--since", "1"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_pipeline_and_recursive_stop() {
        let cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "send",
            "vps/reviewer",
            "--stdin",
            "--fresh",
            "--wait",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Proc(ProcArgs {
                command: ProcCommand::Send {
                    stdin: true,
                    fresh: true,
                    wait: true,
                    json: true,
                    ..
                },
            })
        ));
        let cli = Cli::try_parse_from(["octoii", "proc", "stop", "reviewer", "--cascade"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Proc(ProcArgs {
                command: ProcCommand::Stop { cascade: true, .. },
            })
        ));
        for legacy in ["get", "ls", "kill", "entries", "spawn-remote"] {
            assert!(Cli::try_parse_from(["octoii", "proc", legacy, "reviewer"]).is_err());
        }
    }
}
