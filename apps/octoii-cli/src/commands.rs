use std::{
    env,
    ffi::OsString,
    fs::{File, OpenOptions},
    future,
    io::{self, IsTerminal},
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
use octoii_client::rpc::{OctoiiClient, RpcCredential, SOCKET_NAME, TerminalFeed, TerminalTarget};
use octoii_core::{
    AccessMode, AccountSource, Capability, Cascade, DeliveryMode, DirectProvider, DispatchId,
    DriverKind, DriverRequirements, GateError, HostId, ProcHost, ProcId, ProcInstance, ProcKind,
    ProcRef, ProcToken, PtySize, ScheduleRequest, SendReceipt, SessionId, SkillPrompt,
    SpawnRequest, Syscall, SyscallReply, TerminalAttachment, TerminalFrame, TerminalKey, ViewerId,
    ViewerRole, WorkMode, WorkspaceId,
};
use serde::Serialize;
use tokio::{
    io::{AsyncWriteExt, Interest, Stdout, unix::AsyncFd},
    signal::unix::{SignalKind, signal},
};

use crate::Result;
use octoii_runtime::profile::{CredentialKey, load_credential};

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
pub(crate) struct WatchArgs {
    target: ProcRef,
    #[arg(long)]
    after: Option<u64>,
    /// Emit newline-delimited JSON even on a terminal.
    #[arg(long)]
    json: bool,
}

impl WatchArgs {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        self.follow(&client(directory).await?).await
    }

    async fn follow(self, client: &OctoiiClient) -> Result<()> {
        watch::run(client, self.target, self.after, self.json).await
    }
}

#[derive(Subcommand)]
enum ProcCommand {
    /// Start a command or agent in a session. Prints its process ID.
    Spawn(SpawnArgs),
    /// Start an explicitly authorized pipe command on a paired host.
    SpawnRemote {
        #[arg(long)]
        session: SessionId,
        #[arg(long)]
        host: ProcHost,
        #[arg(long)]
        checkout: PathBuf,
        #[arg(
            required = true,
            trailing_var_arg = true,
            value_name = "PROGRAM [ARGS]"
        )]
        command: Vec<String>,
    },
    /// Read the current state of an existing remote command from its execution host.
    RefreshRemote { target: ProcRef },
    /// List processes visible to the caller.
    Ls {
        #[arg(long)]
        session: Option<SessionId>,
    },
    /// Inspect a process.
    Get { target: ProcRef },
    /// Follow structured entries and open the Inline companion on a terminal.
    Watch(WatchArgs),
    /// Deliver text to a process.
    Send {
        target: ProcRef,
        text: String,
        #[arg(long, value_enum, default_value = "queue")]
        mode: SendMode,
    },
    /// Request mobile approval to deliver text to a process. Prints the ticket as JSON.
    RequestApproval {
        #[arg(value_name = "PROC")]
        target: ProcRef,
        /// The approver's 64-digit hexadecimal host ID.
        #[arg(long, value_name = "HOST_ID")]
        approver: HostId,
        text: String,
    },
    /// Persist input for a local structured process in another Session.
    Enqueue {
        target: ProcRef,
        text: String,
        #[arg(long)]
        from: SessionId,
        /// A 32-digit hex ID. Reuse it when retrying the same request.
        #[arg(long)]
        id: String,
    },
    /// Schedule a wake for the current process instance at a Unix millisecond timestamp.
    WakeAt { target: ProcRef, at_ms: u64 },
    /// Send keys using an active controller attachment.
    Keys {
        #[command(flatten)]
        attachment: AttachmentArgs,
        #[arg(long)]
        owner_epoch: u64,
        /// Enter, Escape, Backspace, or text. Prefix with text: to send a key name literally.
        #[arg(required = true, num_args = 1..)]
        keys: Vec<String>,
    },
    /// Interrupt a process without terminating its terminal.
    Interrupt { target: ProcRef },
    /// Wait for a process to exit.
    Wait { target: ProcRef },
    /// Read the visible screen and optionally include recent scrollback.
    Read {
        target: ProcRef,
        #[arg(long, default_value_t = 0)]
        history: usize,
        #[arg(long)]
        json: bool,
    },
    /// Read one page of the process's durable entries as JSON.
    Entries {
        target: ProcRef,
        #[arg(long)]
        after: Option<u64>,
    },
    /// Publish the current screen of a PTY agent launched with snapshot sync.
    Snapshot { target: ProcRef },
    /// Read a page of committed PTY snapshots as JSON.
    Snapshots {
        target: ProcRef,
        #[arg(long)]
        after: Option<u64>,
    },
    /// Search the local index of committed entries.
    Search { query: String },
    /// Restore an idle Builtin Proc's private state to a completed entry sequence.
    Rewind { target: ProcRef, checkpoint: u64 },
    /// Follow the terminal. Press Ctrl+] to detach an interactive attachment.
    Attach {
        target: ProcRef,
        #[arg(long)]
        observe: bool,
        /// Print the attachment and subsequent frames as JSON lines.
        #[arg(long)]
        json: bool,
    },
    /// Close an attachment by its identity and generation.
    Detach(AttachmentArgs),
    /// Terminate a process and optionally its spawned agents or all direct descendants.
    Kill {
        target: ProcRef,
        #[arg(long, value_enum, num_args = 0..=1, require_equals = true, default_missing_value = "agents")]
        cascade: Option<CascadeScope>,
    },
    /// List configured agent profiles.
    Agents,
}

#[derive(Args)]
struct SpawnArgs {
    #[arg(long)]
    session: SessionId,
    #[arg(long, value_enum, default_value = "command")]
    kind: SpawnKind,
    #[arg(long)]
    agent: Option<String>,
    /// Start an ACP stdio agent by absolute path. Requires --kind agent --access full.
    #[arg(long, conflicts_with = "agent")]
    acp: bool,
    /// Start the Builtin driver with the profile's default model.
    #[arg(long, conflicts_with_all = ["acp", "direct", "agent", "command"])]
    builtin: bool,
    /// Start a native provider using a registered host-local account.
    #[arg(long, value_enum, conflicts_with_all = ["acp", "agent", "command"], requires = "account")]
    direct: Option<SpawnProvider>,
    #[arg(long, requires = "direct")]
    account: Option<String>,
    #[arg(long)]
    alias: Option<String>,
    #[arg(long, value_enum, default_value = "ask")]
    access: SpawnAccess,
    /// Start Builtin in read-only Plan mode.
    #[arg(long, requires = "builtin", conflicts_with_all = ["access", "command"])]
    plan: bool,
    /// Require the driver to enforce the native-subagent boundary.
    #[arg(long)]
    block_native_subagents: bool,
    /// Require the driver to verify precise native-subagent budgeting.
    #[arg(long)]
    precise_subagent_budget: bool,
    /// Authorize this agent to spawn one level of child processes.
    #[arg(long)]
    grant_spawn: bool,
    /// Allow a managed terminal agent to publish Scene blocks in its Session.
    #[arg(long, conflicts_with_all = ["acp", "builtin", "direct"])]
    grant_artifact_write: bool,
    /// Allow eligible visible screens from this PTY agent to sync with its Session.
    #[arg(long, conflicts_with_all = ["acp", "builtin", "direct", "initial_input", "skill_prompt"])]
    sync_snapshot: bool,
    #[arg(long)]
    initial_input: Option<String>,
    #[arg(long, conflicts_with = "skill_prompt")]
    no_skill_prompt: bool,
    #[arg(long)]
    skill_prompt: Option<String>,
    #[arg(
        required_unless_present_any = ["direct", "builtin", "agent"],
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
enum SendMode {
    Queue,
    Steer,
    Immediate,
}

#[derive(Clone, Copy, ValueEnum)]
enum CascadeScope {
    Agents,
    All,
}

#[derive(Args)]
struct AttachmentArgs {
    proc_id: ProcId,
    #[arg(long)]
    instance_gen: u64,
    #[arg(long)]
    viewer: u64,
    #[arg(long)]
    attachment_gen: u64,
}

impl AttachmentArgs {
    fn instance(&self) -> ProcInstance {
        ProcInstance {
            proc_id: self.proc_id,
            instance_gen: self.instance_gen,
        }
    }
}

impl SpawnArgs {
    fn into_syscall(self) -> Result<Syscall> {
        let Self {
            session,
            kind,
            agent,
            acp,
            builtin,
            direct,
            account,
            alias,
            access,
            plan,
            block_native_subagents,
            precise_subagent_budget,
            grant_spawn,
            grant_artifact_write,
            sync_snapshot,
            initial_input,
            no_skill_prompt,
            skill_prompt,
            command,
        } = self;
        let kind = match kind {
            SpawnKind::Command => ProcKind::Command,
            SpawnKind::Agent => ProcKind::Agent,
        };
        if plan && (!builtin || !command.is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Plan mode requires --builtin without a program",
            )
            .into());
        }
        if kind == ProcKind::Command
            && (agent.is_some()
                || acp
                || builtin
                || direct.is_some()
                || grant_spawn
                || grant_artifact_write
                || sync_snapshot)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Agent launch options require --kind agent",
            )
            .into());
        }
        let (work_mode, access_mode) = match (plan, access) {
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
            None => DriverKind::Pty { agent },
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
            alias,
            work_mode,
            access_mode,
            driver,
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
                .chain(grant_artifact_write.then_some(Capability::WriteArtifact))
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
        let (call, screen_json) = match self.command {
            ProcCommand::Spawn(args) => (args.into_syscall()?, false),
            ProcCommand::SpawnRemote {
                session,
                host,
                checkout,
                command,
            } => (
                Syscall::SpawnRemote {
                    session,
                    executor: host,
                    checkout,
                    command,
                },
                false,
            ),
            ProcCommand::RefreshRemote { target } => (Syscall::RefreshRemote { target }, false),
            ProcCommand::Ls { session } => (Syscall::List { session }, false),
            ProcCommand::Get { target } => (Syscall::Get { target }, false),
            ProcCommand::Watch(args) => return args.follow(&client).await,
            ProcCommand::Entries { target, after } => {
                (Syscall::ReadEntries { target, after }, false)
            }
            ProcCommand::Snapshot { target } => {
                let target = proc_instance(&client, target).await?;
                (Syscall::PublishPtySnapshot { target }, false)
            }
            ProcCommand::Snapshots { target, after } => {
                let target = proc_instance(&client, target).await?;
                (Syscall::PtySnapshots { target, after }, false)
            }
            ProcCommand::Search { query } => (Syscall::SearchEntries { query }, false),
            ProcCommand::Rewind { target, checkpoint } => {
                (Syscall::RewindBuiltin { target, checkpoint }, false)
            }
            ProcCommand::Send { target, text, mode } => (
                Syscall::Send {
                    target,
                    text,
                    mode: match mode {
                        SendMode::Queue => DeliveryMode::Queue,
                        SendMode::Steer => DeliveryMode::Steer,
                        SendMode::Immediate => DeliveryMode::Immediate,
                    },
                },
                false,
            ),
            ProcCommand::RequestApproval {
                target,
                approver,
                text,
            } => (
                Syscall::RequestApproval {
                    target,
                    approver,
                    text,
                },
                false,
            ),
            ProcCommand::Enqueue {
                target,
                text,
                from,
                id,
            } => {
                let mut bytes = [0; 16];
                hex::decode_to_slice(&id, &mut bytes)?;
                (
                    Syscall::EnqueueInput {
                        target,
                        text,
                        source: from,
                        id: DispatchId(bytes),
                    },
                    false,
                )
            }
            ProcCommand::WakeAt { target, at_ms } => {
                let SyscallReply::Process(record) =
                    client.call_syscall(Syscall::Get { target }).await?
                else {
                    return Err(invalid_reply());
                };
                (
                    Syscall::ScheduleCreate {
                        schedule: ScheduleRequest::Wake {
                            target: record.instance(),
                            at_ms,
                        },
                    },
                    false,
                )
            }
            ProcCommand::Keys {
                attachment,
                owner_epoch,
                keys,
            } => (
                Syscall::Keys {
                    target: attachment.instance(),
                    viewer: ViewerId(attachment.viewer),
                    attachment_gen: attachment.attachment_gen,
                    owner_epoch,
                    keys: keys.into_iter().map(parse_key).collect(),
                },
                false,
            ),
            ProcCommand::Interrupt { target } => (Syscall::Interrupt { target }, false),
            ProcCommand::Wait { target } => (Syscall::Wait { target }, false),
            ProcCommand::Read {
                target,
                history,
                json,
            } => (
                Syscall::Read {
                    target,
                    history_lines: history,
                },
                json,
            ),
            ProcCommand::Attach {
                target,
                observe,
                json,
            } => return attach(&client, target, observe, json).await,
            ProcCommand::Detach(attachment) => (
                Syscall::Detach {
                    target: attachment.instance(),
                    viewer: ViewerId(attachment.viewer),
                    attachment_gen: attachment.attachment_gen,
                },
                false,
            ),
            ProcCommand::Kill { target, cascade } => (
                Syscall::Kill {
                    target,
                    cascade: match cascade {
                        None => Cascade::No,
                        Some(CascadeScope::Agents) => Cascade::Agents,
                        Some(CascadeScope::All) => Cascade::All,
                    },
                },
                false,
            ),
            ProcCommand::Agents => (Syscall::Agents, false),
        };
        match client.call_syscall(call).await? {
            SyscallReply::Spawned(record) if record.driver == DriverKind::RemoteCommand => {
                if record.state == octoii_core::ProcState::Unknown {
                    eprintln!("Remote launch outcome is unknown");
                }
                println!("{}/{}", record.host, record.display_ref);
            }
            SyscallReply::Spawned(record) => println!("{}", record.id),
            SyscallReply::Processes(records) => print_json(&records)?,
            SyscallReply::Process(record) => print_json(&record)?,
            SyscallReply::Entries(page) => print_json(&page)?,
            SyscallReply::PtySnapshots(page) => print_json(&page)?,
            SyscallReply::PtySnapshotPublished(receipt) => print_json(&receipt)?,
            SyscallReply::EntryMatches(hits) => print_json(&hits)?,
            SyscallReply::Approval(ticket) => print_json(&ticket)?,
            SyscallReply::Sent(receipt) => {
                print_json(&receipt)?;
                require_delivery(receipt)?;
            }
            SyscallReply::Screen(screen) if screen_json => print_json(&screen)?,
            SyscallReply::Screen(screen) => {
                if let Some(history) = screen.history_tail.filter(|history| !history.is_empty()) {
                    println!("{history}");
                }
                println!("{}", screen.visible_text);
                if let Some(reason) = screen.incomplete_reason {
                    eprintln!("Partial terminal read ({reason:?})");
                }
            }
            SyscallReply::Stopped(instances) => print_json(&instances)?,
            SyscallReply::Profiles(profiles) => print_json(&profiles)?,
            SyscallReply::Ack => (),
            _ => return Err(invalid_reply()),
        }
        Ok(())
    }
}

async fn proc_instance(client: &OctoiiClient, target: ProcRef) -> Result<ProcInstance> {
    let SyscallReply::Process(record) = client.call_syscall(Syscall::Get { target }).await? else {
        return Err(invalid_reply());
    };
    Ok(record.instance())
}

fn parse_key(key: String) -> TerminalKey {
    match key.as_str() {
        "Enter" => TerminalKey::Enter,
        "Escape" => TerminalKey::Escape,
        "Backspace" => TerminalKey::Backspace,
        _ => TerminalKey::Bytes(
            key.strip_prefix("text:")
                .unwrap_or(&key)
                .as_bytes()
                .to_vec(),
        ),
    }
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
    Browser,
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
        use octoii_client::rpc::WindowAction;
        use octoii_ui::model::Action;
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
                use octoii_client::rpc::{BlockPlacement, BlockTarget, RecordedFile};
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
                    UiKind::Browser => BlockTarget::Browser(target),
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
            UiVerb::Action { id, enabled } => match (id.parse::<Action>(), enabled) {
                (Ok(Action::FocusToggle), None) => WindowAction::ToggleFocus,
                (Ok(Action::FocusFollow { enabled: default }), enabled) => {
                    WindowAction::FocusFollow {
                        enabled: enabled.unwrap_or(default),
                    }
                }
                (Ok(Action::FocusToggle), Some(_)) => {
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

pub(crate) async fn issue_window_ticket(directory: &Path) -> Result<()> {
    let (directory, credential) = display_origin(directory, true)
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
        if launch_daemon {
            octoii_runtime::ensure_daemon(directory, &crate::daemon::launcher()?).await?;
        }
        let credential = load_credential(directory, CredentialKey::Host)?;
        Ok((directory.to_owned(), RpcCredential::Host(credential)))
    }
}

fn ui_argument(message: &'static str) -> Box<dyn std::error::Error> {
    io::Error::new(io::ErrorKind::InvalidInput, message).into()
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct StructuredUiError(String);

fn structured_ui_error(error: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
    use octoii_client::rpc::{RpcClientError, RpcError};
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
Use proc ls, get, read and wait to inspect work. Send text with proc send,
interrupt a running process with proc interrupt, or terminate it with proc kill.
Use proc watch or agent to open the Inline companion for a structured Proc.
Use --json for one JSON event per line on a terminal. Redirected output uses the same JSON stream.
Use --cascade to terminate spawned agents as well.
Use proc attach to follow a terminal. Ctrl+] detaches the viewer.
Use proc attach --json to get a controller receipt for proc keys or proc detach.
Use proc agents to list configured agent profiles.
Use octoii exec --help for CodeMode. Run octoii ui --skill for the desktop guide.

Managed calls use the supplied Proc credential and are checked by the local daemon.",
        env!("CARGO_PKG_VERSION")
    );
}

pub(crate) async fn client(directory: &Path) -> Result<OctoiiClient> {
    if let Some(client) = managed_client(
        env::var_os("OCTOII_SOCK"),
        env::var_os("OCTOII_TOKEN"),
        env::var_os("OCTOII_PROC_ID").is_some() || env::var_os("OCTOII_SESSION_ID").is_some(),
    )? {
        return Ok(client);
    }
    octoii_runtime::ensure_daemon(directory, &crate::daemon::launcher()?).await?;
    let credential = load_credential(directory, CredentialKey::Host)?;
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
            "--agent",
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
        assert_eq!(
            spec.driver,
            DriverKind::Pty {
                agent: Some("reviewer".into())
            }
        );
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
    fn request_approval_parses_process_approver_and_text() {
        let host = HostId([9; 32]);
        let cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "request-approval",
            "p1",
            "--approver",
            &host.to_string(),
            "Continue the review",
        ])
        .unwrap();
        let Command::Proc(ProcArgs {
            command:
                ProcCommand::RequestApproval {
                    target,
                    approver,
                    text,
                },
        }) = cli.command
        else {
            panic!("expected proc request-approval");
        };
        assert_eq!(target, ProcRef::local("p1"));
        assert_eq!(approver, host);
        assert_eq!(text, "Continue the review");
    }

    #[test]
    fn bare_cascade_requests_only_spawned_agents() {
        let cli = Cli::try_parse_from(["octoii", "proc", "kill", "p1", "--cascade"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Proc(ProcArgs {
                command: ProcCommand::Kill {
                    cascade: Some(CascadeScope::Agents),
                    ..
                }
            })
        ));
    }
}
