//! Clean Octoii Ring 0 CLI speaking unified `octoii/v1`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use octoii_client::OctoiiClient;
use octoii_core::{
    AccessMode, AskId, AskKind, DeliveryMode, FsScope, GrepQuery, MountMode, NetScope,
    ParentExitPolicy, ProcId, ProcInstance, ProcIo, PtySize, QueueItemId, SessionId,
    SessionStatus, StopSignal, VerifiedMount,
};
use octoii_protocol::{
    OpenAskRequest, RpcCall, RpcReply, SendProcMessageRequest, SpawnProcRequest,
};
use octoii_runtime::LocalNode;
use octoii_services::home;

type CliResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Parser)]
#[command(name = "octoii", about = "Octoii Agent OS CLI (octoii/v1)")]
struct Cli {
    /// Override profile directory (defaults to $OCTOII_HOME or ~/.octoii).
    #[arg(long, global = true)]
    home: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Query node identity or live host metrics.
    Node {
        #[command(subcommand)]
        action: NodeCommand,
    },
    /// Manage Ring 0 sessions.
    Session {
        #[command(subcommand)]
        action: SessionCommand,
    },
    /// Manage Ring 0 processes.
    Proc {
        #[command(subcommand)]
        action: ProcCommand,
    },
    /// Inspect or mutate Ring 0 delivery queues.
    Queue {
        #[command(subcommand)]
        action: QueueCommand,
    },
    /// Manage human-in-the-loop ask requests and replies.
    Ask {
        #[command(subcommand)]
        action: AskCommand,
    },
    /// Store, inspect, and retrieve content-addressed session artifacts.
    Artifact {
        #[command(subcommand)]
        action: ArtifactCommand,
    },
    /// Stream Ring 0 kernel events as NDJSON.
    Events {
        #[command(subcommand)]
        action: EventsCommand,
    },
    /// Inspect and validate offline User Home configuration and state.
    Home {
        #[command(subcommand)]
        action: HomeCommand,
    },
    /// Show concise overview of node info, host pressure, active sessions, procs, and pending asks.
    Status,
    /// Show pending human-in-the-loop asks and pending delivery queue items.
    Inbox {
        #[arg(long)]
        session: Option<SessionId>,
    },
    /// Verify local node identity, UDS connectivity, protocol capabilities, vault proxy, and home hygiene.
    Doctor,
    /// Ergonomic top-level shortcut for `octoii ask reply`.
    Reply {
        ask_id: AskId,
        #[arg(long, value_parser = parse_digest_hex)]
        digest: [u8; 32],
        #[arg(long)]
        answer: String,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Ergonomic top-level shortcut for `octoii proc wait`.
    Wait {
        #[arg(required = true)]
        proc_ids: Vec<ProcId>,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    /// Emit zero-pollution RFC-0003 shell integration (OSC 133 + OSC 7) for zsh, bash, or fish.
    ShellInit {
        #[arg(value_enum)]
        shell: CliShellKind,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum CliShellKind {
    Zsh,
    Bash,
    Fish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum CliAccessMode {
    ReadOnly,
    Ask,
    Auto,
    Full,
}

impl From<CliAccessMode> for AccessMode {
    fn from(m: CliAccessMode) -> Self {
        match m {
            CliAccessMode::ReadOnly => Self::ReadOnly,
            CliAccessMode::Ask => Self::Ask,
            CliAccessMode::Auto => Self::Auto,
            CliAccessMode::Full => Self::Full,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum CliNetScope {
    None,
    ProxyOnly,
    Full,
}

impl From<CliNetScope> for NetScope {
    fn from(n: CliNetScope) -> Self {
        match n {
            CliNetScope::None => Self::None,
            CliNetScope::ProxyOnly => Self::ProxyOnly,
            CliNetScope::Full => Self::Full,
        }
    }
}

#[derive(Debug, Subcommand)]
enum NodeCommand {
    Info,
    Metrics,
}

#[derive(Debug, Subcommand)]
enum SessionCommand {
    Create {
        #[arg(long, default_value = "default")]
        title: String,
        #[arg(long)]
        root: Option<PathBuf>,
    },
    List,
    Get {
        session_id: SessionId,
    },
    Archive {
        session_id: SessionId,
        #[arg(long)]
        expected_rev: u64,
    },
    Delete {
        session_id: SessionId,
        #[arg(long)]
        expected_rev: u64,
    },
    Reopen {
        session_id: SessionId,
        #[arg(long)]
        expected_rev: u64,
    },
    FsRead {
        session_id: SessionId,
        path: PathBuf,
        #[arg(long, default_value_t = 1)]
        start_line: u32,
        #[arg(long, default_value_t = 10)]
        max_lines: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum CliStopSignal {
    Interrupt,
    Terminate,
    Kill,
}

impl From<CliStopSignal> for StopSignal {
    fn from(signal: CliStopSignal) -> Self {
        match signal {
            CliStopSignal::Interrupt => Self::Interrupt,
            CliStopSignal::Terminate => Self::Terminate,
            CliStopSignal::Kill => Self::Kill,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum CliDeliveryMode {
    Enqueue,
    Steer,
    Coalesce,
}

impl From<CliDeliveryMode> for DeliveryMode {
    fn from(mode: CliDeliveryMode) -> Self {
        match mode {
            CliDeliveryMode::Enqueue => Self::Enqueue,
            CliDeliveryMode::Steer => Self::Steer,
            CliDeliveryMode::Coalesce => Self::Coalesce,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum CliAskKind {
    Confirm,
    Text,
    Secret,
}

impl From<CliAskKind> for AskKind {
    fn from(kind: CliAskKind) -> Self {
        match kind {
            CliAskKind::Confirm => Self::Confirm,
            CliAskKind::Text => Self::Text,
            CliAskKind::Secret => Self::Secret,
        }
    }
}

#[derive(Debug, Subcommand)]
enum ProcCommand {
    Spawn {
        /// Owning session ID (defaults to `$OCTOII_SESSION` when running inside Octoii).
        #[arg(long)]
        session: Option<SessionId>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        sandboxed: bool,
        #[arg(long)]
        pipe: bool,
        #[arg(long, value_enum, default_value_t = CliAccessMode::Auto)]
        access: CliAccessMode,
        #[arg(long, value_enum)]
        net: Option<CliNetScope>,
        #[arg(long = "secret-ref")]
        secret_refs: Vec<String>,
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },
    List {
        #[arg(long)]
        session: Option<SessionId>,
    },
    Get {
        proc_id: ProcId,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
    },
    Read {
        proc_id: ProcId,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
        #[arg(long, default_value_t = 0)]
        history_lines: u16,
        /// Output only the most recent `OSC 133;C..D` completed command output slice.
        #[arg(long)]
        last_cmd: bool,
        /// Output only the most recent completed `OSC 7900 region` semantic block slice.
        #[arg(long)]
        last_block: bool,
    },
    Grep {
        proc_id: ProcId,
        pattern: String,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
        #[arg(short = 'E', long)]
        regex: bool,
        #[arg(short = 'i', long)]
        ignore_case: bool,
        #[arg(short = 'S', long)]
        smart_case: bool,
        #[arg(short = 'w', long)]
        word: bool,
        #[arg(short = 'v', long)]
        invert_match: bool,
        /// Lines of leading context (defaults to 0, or -C/--context if set).
        #[arg(short = 'B', long)]
        before: Option<u8>,
        /// Lines of trailing context (defaults to 0, or -C/--context if set).
        #[arg(short = 'A', long)]
        after: Option<u8>,
        /// Lines of leading and trailing context.
        #[arg(short = 'C', long)]
        context: Option<u8>,
        #[arg(short = 'm', long, default_value_t = 100)]
        max_matches: u16,
    },
    Send {
        #[arg(long)]
        session: SessionId,
        #[arg(long)]
        proc: Option<ProcId>,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
        #[arg(long, value_enum, default_value_t = CliDeliveryMode::Enqueue)]
        mode: CliDeliveryMode,
        #[arg(long)]
        idempotency_key: Option<String>,
        text: String,
    },
    Stop {
        proc_id: ProcId,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
        #[arg(long, value_enum, default_value_t = CliStopSignal::Terminate)]
        signal: CliStopSignal,
        #[arg(long)]
        cascade: bool,
    },
    Pause {
        proc_id: ProcId,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
    },
    Resume {
        proc_id: ProcId,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
    },
    Wait {
        #[arg(required = true)]
        proc_ids: Vec<ProcId>,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    PipeWrite {
        proc_id: ProcId,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
        #[arg(long)]
        close_stdin: bool,
        #[arg(long)]
        stdin: bool,
        data: Option<String>,
    },
    PipeRead {
        proc_id: ProcId,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
        #[arg(long, default_value_t = 65_536)]
        max_bytes: u32,
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
enum QueueCommand {
    List {
        session_id: SessionId,
        #[arg(long)]
        proc: Option<ProcId>,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
        #[arg(long)]
        all: bool,
    },
    Cancel {
        session_id: SessionId,
        item_id: QueueItemId,
    },
    Clear {
        session_id: SessionId,
        #[arg(long)]
        proc: Option<ProcId>,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
    },
}

#[derive(Debug, Subcommand)]
enum AskCommand {
    List {
        #[arg(long)]
        session: Option<SessionId>,
        #[arg(long)]
        all: bool,
    },
    Open {
        #[arg(long)]
        session: SessionId,
        #[arg(long, value_enum)]
        kind: CliAskKind,
        #[arg(long)]
        summary: String,
        #[arg(long, value_parser = parse_digest_hex)]
        digest: [u8; 32],
        #[arg(long = "choice")]
        choices: Vec<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    Reply {
        ask_id: AskId,
        #[arg(long, value_parser = parse_digest_hex)]
        digest: [u8; 32],
        #[arg(long)]
        answer: String,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ArtifactCommand {
    Put {
        session_id: SessionId,
        file_path: PathBuf,
        #[arg(long, default_value = "application/octet-stream")]
        mime: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    Get {
        session_id: SessionId,
        hash_hex: String,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    Stat {
        session_id: SessionId,
        hash_hex: String,
    },
    List {
        session_id: SessionId,
    },
}

#[derive(Debug, Subcommand)]
enum EventsCommand {
    Watch {
        #[arg(long, default_value_t = 0)]
        after_seq: u64,
        #[arg(long)]
        session: Option<SessionId>,
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Debug, Subcommand)]
enum HomeCommand {
    Config,
    Check,
}

fn parse_digest_hex(raw: &str) -> Result<[u8; 32], String> {
    if raw.len() != 64 {
        return Err(format!(
            "expected 64 hexadecimal characters for 32-byte digest, got {}",
            raw.len()
        ));
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(raw, &mut out).map_err(|err| format!("invalid hex digest: {err}"))?;
    Ok(out)
}

fn proc_instance(proc_id: ProcId, instance_gen: u64) -> ProcInstance {
    ProcInstance {
        proc_id,
        instance_gen,
    }
}

fn write_stdout_line(line: &str) -> CliResult<bool> {
    let mut stdout = std::io::stdout().lock();
    match writeln!(stdout, "{line}").and_then(|()| stdout.flush()) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn emit_json(encoded: serde_json::Result<String>) -> CliResult<()> {
    write_stdout_line(&encoded?)?;
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

async fn run() -> CliResult<ExitCode> {
    let cli = Cli::parse();
    let explicit_home = cli.home.is_some();
    let root = match cli.home {
        Some(dir) => dir,
        None => LocalNode::default_root()?,
    };

    if let Command::ShellInit { shell } = cli.command {
        write_stdout_line(shell_init_snippet(shell))?;
        return Ok(ExitCode::SUCCESS);
    }

    if let Command::Home { action } = cli.command {
        return handle_home_command(&root, action);
    }

    if let Command::Doctor = cli.command {
        return handle_doctor(&root).await;
    }

    let sock_path = match std::env::var_os("OCTOII_SOCK") {
        Some(path) if !path.is_empty() && !explicit_home => PathBuf::from(path),
        _ => LocalNode::open(&root)?.socket_path(),
    };
    let client = OctoiiClient::connect_auto(&sock_path).await?;

    match cli.command {
        Command::Node { action } => handle_node(&client, action).await?,
        Command::Session { action } => handle_session(&client, action).await?,
        Command::Proc { action } => handle_proc(&client, action).await?,
        Command::Queue { action } => handle_queue(&client, action).await?,
        Command::Ask { action } => handle_ask(&client, action).await?,
        Command::Artifact { action } => handle_artifact(&client, action).await?,
        Command::Events { action } => handle_events(&client, action).await?,
        Command::Status => handle_status(&client).await?,
        Command::Inbox { session } => handle_inbox(&client, session).await?,
        Command::Reply {
            ask_id,
            digest,
            answer,
            idempotency_key,
        } => {
            handle_ask(
                &client,
                AskCommand::Reply {
                    ask_id,
                    digest,
                    answer,
                    idempotency_key,
                },
            )
            .await?;
        }
        Command::Wait {
            proc_ids,
            instance_gen,
            timeout_ms,
        } => {
            let targets = proc_ids
                .into_iter()
                .map(|id| proc_instance(id, instance_gen))
                .collect();
            let view = client.proc_wait(None, targets, timeout_ms).await?;
            emit_json(serde_json::to_string_pretty(&view))?;
        }
        Command::Home { .. } | Command::ShellInit { .. } | Command::Doctor => {
            unreachable!("handled above")
        }
    }

    Ok(ExitCode::SUCCESS)
}

async fn handle_node(client: &OctoiiClient, action: NodeCommand) -> CliResult<()> {
    match action {
        NodeCommand::Info => emit_json(serde_json::to_string_pretty(&client.node_info().await?)),
        NodeCommand::Metrics => {
            emit_json(serde_json::to_string_pretty(&client.node_metrics().await?))
        }
    }
}

async fn handle_session(client: &OctoiiClient, action: SessionCommand) -> CliResult<()> {
    match action {
        SessionCommand::Create { title, root } => {
            let cwd = match root {
                Some(dir) => std::fs::canonicalize(dir)?,
                None => std::fs::canonicalize(std::env::current_dir()?)?,
            };
            let meta = std::fs::metadata(&cwd)?;
            let mount =
                VerifiedMount::new(cwd.clone(), meta.dev(), meta.ino(), MountMode::ReadWrite)?;
            let scope = FsScope::new(cwd, vec![mount])?;
            let session = client.session_create(title, scope, vec![]).await?;
            emit_json(serde_json::to_string_pretty(&session))
        }
        SessionCommand::List => emit_json(serde_json::to_string_pretty(&client.session_list().await?)),
        SessionCommand::Get { session_id } => {
            emit_json(serde_json::to_string_pretty(&client.session_get(session_id).await?))
        }
        SessionCommand::Archive {
            session_id,
            expected_rev,
        } => {
            let updated = client
                .session_update_state(session_id, expected_rev, SessionStatus::Archived)
                .await?;
            emit_json(serde_json::to_string_pretty(&updated))
        }
        SessionCommand::Delete {
            session_id,
            expected_rev,
        } => {
            let updated = client
                .session_update_state(session_id, expected_rev, SessionStatus::Deleted)
                .await?;
            emit_json(serde_json::to_string_pretty(&updated))
        }
        SessionCommand::Reopen {
            session_id,
            expected_rev,
        } => {
            let updated = client
                .session_update_state(session_id, expected_rev, SessionStatus::Active)
                .await?;
            emit_json(serde_json::to_string_pretty(&updated))
        }
        SessionCommand::FsRead {
            session_id,
            path,
            start_line,
            max_lines,
        } => {
            let slice = client
                .session_fs_read(session_id, path, start_line, max_lines)
                .await?;
            emit_json(serde_json::to_string_pretty(&slice))
        }
    }
}

async fn handle_proc(client: &OctoiiClient, action: ProcCommand) -> CliResult<()> {
    match action {
        ProcCommand::Spawn {
            session,
            cwd,
            sandboxed,
            pipe,
            access,
            net,
            secret_refs,
            mut command,
        } => {
            let session_id = match session {
                Some(s) => s,
                None => std::env::var("OCTOII_SESSION")
                    .ok()
                    .and_then(|s| s.parse::<SessionId>().ok())
                    .ok_or("provide --session or run inside an Octoii proc with $OCTOII_SESSION")?,
            };
            let program = command.remove(0);
            let proc_view = client
                .proc_spawn(SpawnProcRequest {
                    session_id,
                    program,
                    args: command,
                    cwd,
                    env: BTreeMap::new(),
                    size: PtySize::default(),
                    access_mode: access.into(),
                    parent: None,
                    parent_exit_policy: ParentExitPolicy::Detached,
                    sandboxed,
                    io: if pipe { ProcIo::Pipe } else { ProcIo::Pty },
                    idempotency_key: None,
                    secret_refs,
                    net_scope: net.map(Into::into),
                })
                .await?;
            emit_json(serde_json::to_string_pretty(&proc_view))
        }
        ProcCommand::List { session } => {
            emit_json(serde_json::to_string_pretty(&client.proc_list(session).await?))
        }
        ProcCommand::Get {
            proc_id,
            instance_gen,
        } => {
            let target = proc_instance(proc_id, instance_gen);
            let view = match client.call(RpcCall::ProcGet { target }).await? {
                RpcReply::Proc(view) => view,
                _ => return Err(octoii_client::ClientError::UnexpectedReply.into()),
            };
            emit_json(serde_json::to_string_pretty(&view))
        }
        ProcCommand::Read {
            proc_id,
            instance_gen,
            history_lines,
            last_cmd,
            last_block,
        } => {
            let snapshot = client
                .proc_read(proc_instance(proc_id, instance_gen), history_lines)
                .await?;
            if last_cmd {
                if let Some(out) = snapshot.last_command_output {
                    write_stdout_line(out.trim_end_matches('\n'))?;
                }
                Ok(())
            } else if last_block {
                if let Some(out) = snapshot.last_region_output {
                    write_stdout_line(out.trim_end_matches('\n'))?;
                }
                Ok(())
            } else {
                emit_json(serde_json::to_string_pretty(&snapshot))
            }
        }
        ProcCommand::Grep {
            proc_id,
            pattern,
            instance_gen,
            regex,
            ignore_case,
            smart_case,
            word,
            invert_match,
            before,
            after,
            context,
            max_matches,
        } => {
            let query = GrepQuery {
                pattern,
                regex,
                case_insensitive: ignore_case,
                smart_case,
                word,
                invert_match,
                context_before: before.or(context).unwrap_or(0),
                context_after: after.or(context).unwrap_or(0),
                max_matches,
            };
            let matches = client
                .proc_grep(proc_instance(proc_id, instance_gen), query)
                .await?;
            emit_json(serde_json::to_string_pretty(&matches))
        }
        ProcCommand::Send {
            session,
            proc,
            instance_gen,
            mode,
            idempotency_key,
            text,
        } => {
            let item = client
                .proc_send(SendProcMessageRequest {
                    session_id: session,
                    target: proc.map(|proc_id| proc_instance(proc_id, instance_gen)),
                    text,
                    mode: mode.into(),
                    idempotency_key,
                    attribute_sender: false,
                })
                .await?;
            emit_json(serde_json::to_string_pretty(&item))
        }
        ProcCommand::Stop {
            proc_id,
            instance_gen,
            signal,
            cascade,
        } => {
            let stopped = client
                .proc_stop(
                    proc_instance(proc_id, instance_gen),
                    signal.into(),
                    cascade,
                )
                .await?;
            emit_json(serde_json::to_string_pretty(&stopped))
        }
        ProcCommand::Pause {
            proc_id,
            instance_gen,
        } => {
            let target = proc_instance(proc_id, instance_gen);
            client.proc_pause(target).await?;
            emit_json(serde_json::to_string_pretty(
                &serde_json::json!({ "target": target, "status": "paused" }),
            ))
        }
        ProcCommand::Resume {
            proc_id,
            instance_gen,
        } => {
            let target = proc_instance(proc_id, instance_gen);
            client.proc_resume(target).await?;
            emit_json(serde_json::to_string_pretty(
                &serde_json::json!({ "target": target, "status": "resumed" }),
            ))
        }
        ProcCommand::Wait {
            proc_ids,
            instance_gen,
            timeout_ms,
        } => {
            let targets = proc_ids
                .into_iter()
                .map(|proc_id| proc_instance(proc_id, instance_gen))
                .collect();
            let view = client.proc_wait(None, targets, timeout_ms).await?;
            emit_json(serde_json::to_string_pretty(&view))
        }
        ProcCommand::PipeWrite {
            proc_id,
            instance_gen,
            close_stdin,
            stdin,
            data,
        } => {
            if stdin && data.is_some() {
                return Err("cannot specify both DATA and --stdin".into());
            }
            let bytes = if stdin {
                let mut buf = Vec::new();
                std::io::stdin().read_to_end(&mut buf)?;
                buf
            } else if let Some(text) = data {
                text.into_bytes()
            } else if close_stdin {
                Vec::new()
            } else {
                return Err("provide DATA, --stdin, or --close-stdin".into());
            };
            let target = proc_instance(proc_id, instance_gen);
            let written_bytes = bytes.len();
            client.proc_pipe_write(target, bytes, close_stdin).await?;
            emit_json(serde_json::to_string_pretty(&serde_json::json!({
                "target": target,
                "written_bytes": written_bytes,
                "close_stdin": close_stdin,
            })))
        }
        ProcCommand::PipeRead {
            proc_id,
            instance_gen,
            max_bytes,
            timeout_ms,
        } => {
            let target = proc_instance(proc_id, instance_gen);
            let chunk = client.proc_pipe_read(target, max_bytes, timeout_ms).await?;
            emit_json(serde_json::to_string_pretty(&serde_json::json!({
                "stdout": String::from_utf8_lossy(&chunk.stdout),
                "stderr": String::from_utf8_lossy(&chunk.stderr),
                "stdout_bytes": chunk.stdout.len(),
                "stderr_bytes": chunk.stderr.len(),
                "eof": chunk.eof,
            })))
        }
    }
}

async fn handle_queue(client: &OctoiiClient, action: QueueCommand) -> CliResult<()> {
    match action {
        QueueCommand::List {
            session_id,
            proc,
            instance_gen,
            all,
        } => {
            let target = proc.map(|proc_id| proc_instance(proc_id, instance_gen));
            let items = client.queue_list(session_id, target, !all).await?;
            emit_json(serde_json::to_string_pretty(&items))
        }
        QueueCommand::Cancel {
            session_id,
            item_id,
        } => {
            let item = client.queue_cancel(session_id, item_id).await?;
            emit_json(serde_json::to_string_pretty(&item))
        }
        QueueCommand::Clear {
            session_id,
            proc,
            instance_gen,
        } => {
            let target = proc.map(|proc_id| proc_instance(proc_id, instance_gen));
            let cleared = client.queue_clear(session_id, target).await?;
            emit_json(serde_json::to_string_pretty(
                &serde_json::json!({ "cleared": cleared }),
            ))
        }
    }
}

async fn handle_ask(client: &OctoiiClient, action: AskCommand) -> CliResult<()> {
    match action {
        AskCommand::List { session, all } => {
            let asks = client.ask_list(session, !all).await?;
            emit_json(serde_json::to_string_pretty(&asks))
        }
        AskCommand::Open {
            session,
            kind,
            summary,
            digest,
            choices,
            idempotency_key,
        } => {
            let record = client
                .ask_request(OpenAskRequest {
                    session_id: session,
                    proc: None,
                    kind: kind.into(),
                    summary,
                    choices,
                    digest,
                    allowed_approvers: Vec::new(),
                    idempotency_key,
                })
                .await?;
            emit_json(serde_json::to_string_pretty(&record))
        }
        AskCommand::Reply {
            ask_id,
            digest,
            answer,
            idempotency_key,
        } => {
            let record = client
                .ask_reply(ask_id, digest, answer, idempotency_key)
                .await?;
            emit_json(serde_json::to_string_pretty(&record))
        }
    }
}

async fn handle_artifact(client: &OctoiiClient, action: ArtifactCommand) -> CliResult<()> {
    match action {
        ArtifactCommand::Put {
            session_id,
            file_path,
            mime,
            name,
            idempotency_key,
        } => {
            let bytes = std::fs::read(&file_path)?;
            let meta = client
                .artifact_put(session_id, mime, name, bytes, idempotency_key)
                .await?;
            emit_json(serde_json::to_string_pretty(&meta))
        }
        ArtifactCommand::Get {
            session_id,
            hash_hex,
            out,
        } => {
            let blob = client.artifact_get(session_id, hash_hex).await?;
            match out {
                Some(out_path) => {
                    std::fs::write(&out_path, &blob.bytes)?;
                    emit_json(serde_json::to_string_pretty(&blob.meta))
                }
                None => {
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(&blob.bytes)?;
                    stdout.flush()?;
                    Ok(())
                }
            }
        }
        ArtifactCommand::Stat {
            session_id,
            hash_hex,
        } => {
            let meta = client.artifact_stat(session_id, hash_hex).await?;
            emit_json(serde_json::to_string_pretty(&meta))
        }
        ArtifactCommand::List { session_id } => {
            let list = client.artifact_list(session_id).await?;
            emit_json(serde_json::to_string_pretty(&list))
        }
    }
}

async fn handle_events(client: &OctoiiClient, action: EventsCommand) -> CliResult<()> {
    match action {
        EventsCommand::Watch {
            after_seq,
            session,
            limit,
        } => {
            let (sub, mut rx) = client.events_watch(after_seq, session).await?;
            let mut emitted = 0usize;
            let mut stream_closed = false;

            if limit != Some(0) {
                loop {
                    match rx.recv().await {
                        Some(event) => {
                            let line = serde_json::to_string(&event)?;
                            if !write_stdout_line(&line)? {
                                break;
                            }
                            emitted += 1;
                            if limit.is_some_and(|max| emitted >= max) {
                                break;
                            }
                        }
                        None => {
                            stream_closed = true;
                            break;
                        }
                    }
                }
            }

            if !stream_closed {
                client.events_unwatch(sub.sub_id).await?;
            }
            Ok(())
        }
    }
}

fn handle_home_command(root: &Path, action: HomeCommand) -> CliResult<ExitCode> {
    match action {
        HomeCommand::Config => {
            let merged = home::load_merged_config(root)?;
            emit_json(serde_json::to_string_pretty(&merged))?;
            Ok(ExitCode::SUCCESS)
        }
        HomeCommand::Check => {
            let home_dir = root.join("home");
            let home_cfg_path = home_dir.join("octoii.jsonc");
            let local_cfg_path = root.join("local.jsonc");

            let mut findings = Vec::new();
            let mut config_errors = Vec::new();
            check_config_file(
                &home_cfg_path,
                "home/octoii.jsonc",
                &mut findings,
                &mut config_errors,
            )?;
            check_config_file(
                &local_cfg_path,
                "local.jsonc",
                &mut findings,
                &mut config_errors,
            )?;

            let skills = home::list_skill_paths(&home_dir)?;
            let memory_topics = home::list_memory_topics(&home_dir)?;
            let memory_index = match home::read_frozen_memory_index(&home_dir)? {
                Some(idx) => serde_json::json!({
                    "present": true,
                    "lines": idx.content.lines().count(),
                    "bytes": idx.content.len(),
                    "truncated": idx.truncated,
                }),
                None => serde_json::json!({
                    "present": false,
                    "lines": 0,
                    "bytes": 0,
                    "truncated": false,
                }),
            };

            let ok = findings.is_empty() && config_errors.is_empty();
            let report = serde_json::json!({
                "ok": ok,
                "root": root,
                "home_dir": home_dir,
                "secret_findings": findings,
                "config_errors": config_errors,
                "skills": skills,
                "memory_topics": memory_topics,
                "memory_index": memory_index,
            });
            emit_json(serde_json::to_string_pretty(&report))?;
            if ok {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(1))
            }
        }
    }
}

fn check_config_file(
    path: &Path,
    rel_name: &str,
    findings: &mut Vec<serde_json::Value>,
    config_errors: &mut Vec<serde_json::Value>,
) -> CliResult<()> {
    let raw = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    let file_findings = home::scan_plaintext_secrets(&raw);
    let has_secrets = !file_findings.is_empty();
    for finding in file_findings {
        findings.push(serde_json::json!({
            "file": rel_name,
            "line": finding.line,
            "kind": finding.kind,
        }));
    }

    if !has_secrets {
        let stripped = home::strip_jsonc(&raw);
        if let Err(err) = serde_json::from_str::<serde_json::Value>(&stripped) {
            config_errors.push(serde_json::json!({
                "file": rel_name,
                "error": err.to_string(),
            }));
        }
    }

    Ok(())
}

async fn handle_status(client: &OctoiiClient) -> CliResult<()> {
    let info = client.node_info().await?;
    let metrics = client.node_metrics().await?;
    let sessions = client.session_list().await?;
    let procs = client.proc_list(None).await?;
    let pending_asks = client.ask_list(None, true).await?;
    let active_sessions = sessions
        .iter()
        .filter(|s| s.status == SessionStatus::Active)
        .count();
    let running_procs = procs.iter().filter(|p| !p.state.is_terminal()).count();
    emit_json(serde_json::to_string_pretty(&serde_json::json!({
        "node": info,
        "metrics": metrics,
        "sessions_total": sessions.len(),
        "active_sessions": active_sessions,
        "procs_total": procs.len(),
        "running_procs": running_procs,
        "pending_asks": pending_asks.len(),
    })))
}

async fn handle_inbox(client: &OctoiiClient, session: Option<SessionId>) -> CliResult<()> {
    let pending_asks = client.ask_list(session, true).await?;
    let pending_queue = match session {
        Some(sid) => client.queue_list(sid, None, true).await?,
        None => {
            let mut all = Vec::new();
            for s in client.session_list().await? {
                if s.status == SessionStatus::Active
                    && let Ok(items) = client.queue_list(s.id, None, true).await
                {
                    all.extend(items);
                }
            }
            all
        }
    };
    emit_json(serde_json::to_string_pretty(&serde_json::json!({
        "pending_asks": pending_asks,
        "pending_queue": pending_queue,
    })))
}

async fn handle_doctor(root: &Path) -> CliResult<ExitCode> {
    let mut ok = true;
    let node = LocalNode::open(root)?;
    let sock_path = node.socket_path();

    let mut home_ok = true;
    let mut home_error: Option<String> = None;
    if let Err(err) = home::load_merged_config(root) {
        home_ok = false;
        ok = false;
        home_error = Some(err.to_string());
    }

    let (daemon_reachable, features, vault_proxy_addr, daemon_error) =
        match OctoiiClient::connect_auto(&sock_path).await {
            Ok(client) => {
                let feats = client.negotiate_hello().await.unwrap_or_default();
                match client.node_info().await {
                    Ok(info) => (true, feats, info.vault_proxy_addr, None),
                    Err(err) => {
                        ok = false;
                        (false, feats, None, Some(err.to_string()))
                    }
                }
            }
            Err(err) => {
                ok = false;
                (false, Vec::new(), None, Some(err.to_string()))
            }
        };

    emit_json(serde_json::to_string_pretty(&serde_json::json!({
        "ok": ok,
        "node_id": node.node_id(),
        "socket_path": sock_path,
        "daemon_reachable": daemon_reachable,
        "protocol_features": features,
        "vault_proxy_addr": vault_proxy_addr,
        "daemon_error": daemon_error,
        "home_config_ok": home_ok,
        "home_error": home_error,
    })))?;
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn shell_init_snippet(shell: CliShellKind) -> &'static str {
    match shell {
        CliShellKind::Zsh => {
            r#"# Octoii zero-pollution shell integration (OSC 133 + OSC 7)
__octoii_precmd() {
  local ec=$?
  printf '\033]133;D;%d\007\033]7;file://%s%s\007\033]133;A\007' "$ec" "${HOST:-localhost}" "$PWD"
}
__octoii_preexec() {
  printf '\033]133;C\007'
}
autoload -Uz add-zsh-hook
add-zsh-hook precmd __octoii_precmd
add-zsh-hook preexec __octoii_preexec"#
        }
        CliShellKind::Bash => {
            r#"# Octoii zero-pollution shell integration (OSC 133 + OSC 7)
__octoii_prompt_cmd() {
  local ec=$?
  printf '\033]133;D;%d\007\033]7;file://%s%s\007\033]133;A\007' "$ec" "${HOSTNAME:-localhost}" "$PWD"
}
PROMPT_COMMAND="__octoii_prompt_cmd${PROMPT_COMMAND:+;$PROMPT_COMMAND}""#
        }
        CliShellKind::Fish => {
            r#"# Octoii zero-pollution shell integration (OSC 133 + OSC 7)
function __octoii_prompt --on-event fish_prompt
  set -l ec $status
  printf '\033]133;D;%d\007\033]7;file://%s%s\007\033]133;A\007' "$ec" (hostname) "$PWD"
end
function __octoii_preexec --on-event fish_preexec
  printf '\033]133;C\007'
end"#
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session_id() -> String {
        SessionId([0x11; 16]).to_string()
    }

    fn sample_proc_id() -> String {
        ProcId([0xab; 16]).to_string()
    }

    fn sample_ask_id() -> String {
        AskId([0x22; 16]).to_string()
    }

    fn sample_item_id() -> String {
        QueueItemId([0x33; 16]).to_string()
    }

    #[test]
    fn node_and_session_subcommands_parse_correctly() {
        let sid = sample_session_id();

        assert!(matches!(
            Cli::try_parse_from(["octoii", "node", "info"]).unwrap().command,
            Command::Node {
                action: NodeCommand::Info
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["octoii", "node", "metrics"]).unwrap().command,
            Command::Node {
                action: NodeCommand::Metrics
            }
        ));

        for (subcmd, expected) in [
            ("archive", "archive"),
            ("delete", "delete"),
            ("reopen", "reopen"),
        ] {
            let cli = Cli::try_parse_from([
                "octoii",
                "session",
                subcmd,
                &sid,
                "--expected-rev",
                "7",
            ])
            .unwrap();
            match (expected, cli.command) {
                (
                    "archive",
                    Command::Session {
                        action:
                            SessionCommand::Archive {
                                session_id,
                                expected_rev,
                            },
                    },
                )
                | (
                    "delete",
                    Command::Session {
                        action:
                            SessionCommand::Delete {
                                session_id,
                                expected_rev,
                            },
                    },
                )
                | (
                    "reopen",
                    Command::Session {
                        action:
                            SessionCommand::Reopen {
                                session_id,
                                expected_rev,
                            },
                    },
                ) => {
                    assert_eq!(session_id.to_string(), sid);
                    assert_eq!(expected_rev, 7);
                }
                _ => panic!("unexpected parsed session subcommand"),
            }
        }
    }

    #[test]
    fn proc_stop_signal_cli_flags_parse_with_terminate_default() {
        let pid = sample_proc_id();

        let default_cli = Cli::try_parse_from(["octoii", "proc", "stop", &pid]).unwrap();
        match default_cli.command {
            Command::Proc {
                action: ProcCommand::Stop { signal, .. },
            } => assert_eq!(signal, CliStopSignal::Terminate),
            _ => panic!("expected proc stop command"),
        }

        for (flag, expected) in [
            ("interrupt", CliStopSignal::Interrupt),
            ("terminate", CliStopSignal::Terminate),
            ("kill", CliStopSignal::Kill),
        ] {
            let cli = Cli::try_parse_from(["octoii", "proc", "stop", &pid, "--signal", flag])
                .unwrap();
            match cli.command {
                Command::Proc {
                    action: ProcCommand::Stop { signal, .. },
                } => assert_eq!(signal, expected),
                _ => panic!("expected proc stop command"),
            }
        }
    }

    #[test]
    fn proc_get_read_grep_send_and_wait_parse_all_flags() {
        let sid = sample_session_id();
        let pid = sample_proc_id();
        let pid2 = ProcId([0xcd; 16]).to_string();

        let get_cli =
            Cli::try_parse_from(["octoii", "proc", "get", &pid, "--gen", "3"]).unwrap();
        match get_cli.command {
            Command::Proc {
                action:
                    ProcCommand::Get {
                        proc_id,
                        instance_gen,
                    },
            } => {
                assert_eq!(proc_id.to_string(), pid);
                assert_eq!(instance_gen, 3);
            }
            _ => panic!("expected proc get command"),
        }

        let read_cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "read",
            &pid,
            "--gen",
            "2",
            "--history-lines",
            "50",
        ])
        .unwrap();
        match read_cli.command {
            Command::Proc {
                action:
                    ProcCommand::Read {
                        proc_id,
                        instance_gen,
                        history_lines,
                        ..
                    },
            } => {
                assert_eq!(proc_id.to_string(), pid);
                assert_eq!(instance_gen, 2);
                assert_eq!(history_lines, 50);
            }
            _ => panic!("expected proc read command"),
        }

        let grep_cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "grep",
            &pid,
            "err_\\d+",
            "--gen",
            "4",
            "-E",
            "-S",
            "-w",
            "-v",
            "-C",
            "2",
            "-m",
            "42",
        ])
        .unwrap();
        match grep_cli.command {
            Command::Proc {
                action:
                    ProcCommand::Grep {
                        proc_id,
                        pattern,
                        instance_gen,
                        regex,
                        ignore_case,
                        smart_case,
                        word,
                        invert_match,
                        before,
                        after,
                        context,
                        max_matches,
                    },
            } => {
                assert_eq!(proc_id.to_string(), pid);
                assert_eq!(pattern, "err_\\d+");
                assert_eq!(instance_gen, 4);
                assert!(regex);
                assert!(!ignore_case);
                assert!(smart_case);
                assert!(word);
                assert!(invert_match);
                assert_eq!(before.or(context).unwrap_or(0), 2);
                assert_eq!(after.or(context).unwrap_or(0), 2);
                assert_eq!(max_matches, 42);
            }
            _ => panic!("expected proc grep command"),
        }

        let grep_long = Cli::try_parse_from([
            "octoii",
            "proc",
            "grep",
            &pid,
            "needle",
            "--ignore-case",
            "--before",
            "1",
            "--after",
            "3",
        ])
        .unwrap();
        match grep_long.command {
            Command::Proc {
                action:
                    ProcCommand::Grep {
                        ignore_case,
                        before,
                        after,
                        context,
                        max_matches,
                        ..
                    },
            } => {
                assert!(ignore_case);
                assert_eq!(before.or(context).unwrap_or(0), 1);
                assert_eq!(after.or(context).unwrap_or(0), 3);
                assert_eq!(max_matches, 100);
            }
            _ => panic!("expected proc grep command"),
        }

        let send_cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "send",
            "--session",
            &sid,
            "--proc",
            &pid,
            "--gen",
            "2",
            "--mode",
            "steer",
            "--idempotency-key",
            "idem-send",
            "continue task",
        ])
        .unwrap();
        match send_cli.command {
            Command::Proc {
                action:
                    ProcCommand::Send {
                        session,
                        proc,
                        instance_gen,
                        mode,
                        idempotency_key,
                        text,
                    },
            } => {
                assert_eq!(session.to_string(), sid);
                assert_eq!(proc.unwrap().to_string(), pid);
                assert_eq!(instance_gen, 2);
                assert_eq!(mode, CliDeliveryMode::Steer);
                assert_eq!(idempotency_key.as_deref(), Some("idem-send"));
                assert_eq!(text, "continue task");
            }
            _ => panic!("expected proc send command"),
        }

        let wait_cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "wait",
            &pid,
            &pid2,
            "--gen",
            "5",
            "--timeout-ms",
            "2500",
        ])
        .unwrap();
        match wait_cli.command {
            Command::Proc {
                action:
                    ProcCommand::Wait {
                        proc_ids,
                        instance_gen,
                        timeout_ms,
                    },
            } => {
                assert_eq!(proc_ids.len(), 2);
                assert_eq!(proc_ids[0].to_string(), pid);
                assert_eq!(proc_ids[1].to_string(), pid2);
                assert_eq!(instance_gen, 5);
                assert_eq!(timeout_ms, Some(2500));
            }
            _ => panic!("expected proc wait command"),
        }
    }

    #[test]
    fn queue_ask_artifact_events_and_home_parse_correctly() {
        let sid = sample_session_id();
        let pid = sample_proc_id();
        let item_id = sample_item_id();
        let ask_id = sample_ask_id();
        let digest_hex = "ab".repeat(32);

        let q_list = Cli::try_parse_from([
            "octoii",
            "queue",
            "list",
            &sid,
            "--proc",
            &pid,
            "--gen",
            "2",
            "--all",
        ])
        .unwrap();
        match q_list.command {
            Command::Queue {
                action:
                    QueueCommand::List {
                        session_id,
                        proc,
                        instance_gen,
                        all,
                    },
            } => {
                assert_eq!(session_id.to_string(), sid);
                assert_eq!(proc.unwrap().to_string(), pid);
                assert_eq!(instance_gen, 2);
                assert!(all);
            }
            _ => panic!("expected queue list command"),
        }

        let q_cancel =
            Cli::try_parse_from(["octoii", "queue", "cancel", &sid, &item_id]).unwrap();
        assert!(matches!(
            q_cancel.command,
            Command::Queue {
                action: QueueCommand::Cancel { .. }
            }
        ));

        let q_clear = Cli::try_parse_from(["octoii", "queue", "clear", &sid]).unwrap();
        match q_clear.command {
            Command::Queue {
                action:
                    QueueCommand::Clear {
                        session_id,
                        proc,
                        instance_gen,
                    },
            } => {
                assert_eq!(session_id.to_string(), sid);
                assert!(proc.is_none());
                assert_eq!(instance_gen, 1);
            }
            _ => panic!("expected queue clear command"),
        }

        let ask_open = Cli::try_parse_from([
            "octoii",
            "ask",
            "open",
            "--session",
            &sid,
            "--kind",
            "confirm",
            "--summary",
            "Approve deploy?",
            "--digest",
            &digest_hex,
            "--choice",
            "allow",
            "--choice",
            "deny",
            "--idempotency-key",
            "ask-1",
        ])
        .unwrap();
        match ask_open.command {
            Command::Ask {
                action:
                    AskCommand::Open {
                        session,
                        kind,
                        summary,
                        digest,
                        choices,
                        idempotency_key,
                    },
            } => {
                assert_eq!(session.to_string(), sid);
                assert_eq!(kind, CliAskKind::Confirm);
                assert_eq!(summary, "Approve deploy?");
                assert_eq!(digest, [0xab; 32]);
                assert_eq!(choices, vec!["allow", "deny"]);
                assert_eq!(idempotency_key.as_deref(), Some("ask-1"));
            }
            _ => panic!("expected ask open command"),
        }

        assert!(
            Cli::try_parse_from([
                "octoii",
                "ask",
                "reply",
                &ask_id,
                "--digest",
                "short",
                "--answer",
                "allow",
            ])
            .is_err()
        );

        let ask_reply = Cli::try_parse_from([
            "octoii",
            "ask",
            "reply",
            &ask_id,
            "--digest",
            &digest_hex,
            "--answer",
            "allow",
        ])
        .unwrap();
        match ask_reply.command {
            Command::Ask {
                action:
                    AskCommand::Reply {
                        ask_id: parsed_id,
                        digest,
                        answer,
                        idempotency_key,
                    },
            } => {
                assert_eq!(parsed_id.to_string(), ask_id);
                assert_eq!(digest, [0xab; 32]);
                assert_eq!(answer, "allow");
                assert!(idempotency_key.is_none());
            }
            _ => panic!("expected ask reply command"),
        }

        let art_put = Cli::try_parse_from([
            "octoii",
            "artifact",
            "put",
            &sid,
            "/tmp/data.bin",
            "--mime",
            "text/plain",
            "--name",
            "data.bin",
            "--idempotency-key",
            "art-1",
        ])
        .unwrap();
        match art_put.command {
            Command::Artifact {
                action:
                    ArtifactCommand::Put {
                        session_id,
                        file_path,
                        mime,
                        name,
                        idempotency_key,
                    },
            } => {
                assert_eq!(session_id.to_string(), sid);
                assert_eq!(file_path, PathBuf::from("/tmp/data.bin"));
                assert_eq!(mime, "text/plain");
                assert_eq!(name.as_deref(), Some("data.bin"));
                assert_eq!(idempotency_key.as_deref(), Some("art-1"));
            }
            _ => panic!("expected artifact put command"),
        }

        let art_get = Cli::try_parse_from([
            "octoii",
            "artifact",
            "get",
            &sid,
            &digest_hex,
            "--out",
            "/tmp/out.bin",
        ])
        .unwrap();
        match art_get.command {
            Command::Artifact {
                action:
                    ArtifactCommand::Get {
                        session_id,
                        hash_hex,
                        out,
                    },
            } => {
                assert_eq!(session_id.to_string(), sid);
                assert_eq!(hash_hex, digest_hex);
                assert_eq!(out, Some(PathBuf::from("/tmp/out.bin")));
            }
            _ => panic!("expected artifact get command"),
        }

        let ev_watch = Cli::try_parse_from([
            "octoii",
            "events",
            "watch",
            "--after-seq",
            "10",
            "--session",
            &sid,
            "--limit",
            "3",
        ])
        .unwrap();
        match ev_watch.command {
            Command::Events {
                action:
                    EventsCommand::Watch {
                        after_seq,
                        session,
                        limit,
                    },
            } => {
                assert_eq!(after_seq, 10);
                assert_eq!(session.unwrap().to_string(), sid);
                assert_eq!(limit, Some(3));
            }
            _ => panic!("expected events watch command"),
        }

        let home_check =
            Cli::try_parse_from(["octoii", "--home", "/tmp/octoii-prof", "home", "check"])
                .unwrap();
        assert_eq!(home_check.home, Some(PathBuf::from("/tmp/octoii-prof")));
        assert!(matches!(
            home_check.command,
            Command::Home {
                action: HomeCommand::Check
            }
        ));

        let home_cfg = Cli::try_parse_from(["octoii", "home", "config"]).unwrap();
        assert!(matches!(
            home_cfg.command,
            Command::Home {
                action: HomeCommand::Config
            }
        ));

        let spawn_cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "spawn",
            "--session",
            &sid,
            "--sandboxed",
            "--pipe",
            "/bin/sh",
            "-c",
            "echo hi",
        ])
        .unwrap();
        match spawn_cli.command {
            Command::Proc {
                action:
                    ProcCommand::Spawn {
                        session,
                        sandboxed,
                        pipe,
                        command,
                        ..
                    },
            } => {
                assert_eq!(session.unwrap().to_string(), sid);
                assert!(sandboxed);
                assert!(pipe);
                assert_eq!(command, vec!["/bin/sh", "-c", "echo hi"]);
            }
            _ => panic!("expected proc spawn command"),
        }

        let pipe_write_cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "pipe-write",
            &pid,
            "--gen",
            "2",
            "--close-stdin",
            "{\"ok\":true}\n",
        ])
        .unwrap();
        match pipe_write_cli.command {
            Command::Proc {
                action:
                    ProcCommand::PipeWrite {
                        proc_id,
                        instance_gen,
                        close_stdin,
                        stdin,
                        data,
                    },
            } => {
                assert_eq!(proc_id.to_string(), pid);
                assert_eq!(instance_gen, 2);
                assert!(close_stdin);
                assert!(!stdin);
                assert_eq!(data.as_deref(), Some("{\"ok\":true}\n"));
            }
            _ => panic!("expected proc pipe-write command"),
        }

        let pipe_read_cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "pipe-read",
            &pid,
            "--gen",
            "3",
            "--max-bytes",
            "4096",
            "--timeout-ms",
            "500",
        ])
        .unwrap();
        match pipe_read_cli.command {
            Command::Proc {
                action:
                    ProcCommand::PipeRead {
                        proc_id,
                        instance_gen,
                        max_bytes,
                        timeout_ms,
                    },
            } => {
                assert_eq!(proc_id.to_string(), pid);
                assert_eq!(instance_gen, 3);
                assert_eq!(max_bytes, 4096);
                assert_eq!(timeout_ms, Some(500));
            }
            _ => panic!("expected proc pipe-read command"),
        }

        let pause_cli =
            Cli::try_parse_from(["octoii", "proc", "pause", &pid, "--gen", "2"]).unwrap();
        assert!(matches!(
            pause_cli.command,
            Command::Proc {
                action: ProcCommand::Pause {
                    instance_gen: 2,
                    ..
                }
            }
        ));

        let resume_cli =
            Cli::try_parse_from(["octoii", "proc", "resume", &pid, "--gen", "2"]).unwrap();
        assert!(matches!(
            resume_cli.command,
            Command::Proc {
                action: ProcCommand::Resume {
                    instance_gen: 2,
                    ..
                }
            }
        ));

        let ask_list_cli =
            Cli::try_parse_from(["octoii", "ask", "list", "--session", &sid, "--all"]).unwrap();
        assert!(matches!(
            ask_list_cli.command,
            Command::Ask {
                action: AskCommand::List {
                    session: Some(_),
                    all: true,
                }
            }
        ));

        let art_stat_cli =
            Cli::try_parse_from(["octoii", "artifact", "stat", &sid, &digest_hex]).unwrap();
        assert!(matches!(
            art_stat_cli.command,
            Command::Artifact {
                action: ArtifactCommand::Stat { .. }
            }
        ));

        let art_list_cli = Cli::try_parse_from(["octoii", "artifact", "list", &sid]).unwrap();
        assert!(matches!(
            art_list_cli.command,
            Command::Artifact {
                action: ArtifactCommand::List { .. }
            }
        ));
    }

    #[test]
    fn ergonomic_rfc0003_commands_and_flags_parse_cleanly() {
        let sid = sample_session_id();
        let pid = sample_proc_id();
        let aid = AskId([0x99; 16]).to_string();
        let digest = hex::encode([0xaa; 32]);

        assert!(matches!(
            Cli::try_parse_from(["octoii", "status"]).unwrap().command,
            Command::Status
        ));
        assert!(matches!(
            Cli::try_parse_from(["octoii", "doctor"]).unwrap().command,
            Command::Doctor
        ));
        assert!(matches!(
            Cli::try_parse_from(["octoii", "inbox", "--session", &sid])
                .unwrap()
                .command,
            Command::Inbox { session: Some(_) }
        ));
        assert!(matches!(
            Cli::try_parse_from(["octoii", "reply", &aid, "--digest", &digest, "--answer", "yes"])
                .unwrap()
                .command,
            Command::Reply { .. }
        ));
        assert!(matches!(
            Cli::try_parse_from(["octoii", "wait", &pid, "--timeout-ms", "5000"])
                .unwrap()
                .command,
            Command::Wait {
                timeout_ms: Some(5000),
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["octoii", "shell-init", "zsh"])
                .unwrap()
                .command,
            Command::ShellInit {
                shell: CliShellKind::Zsh
            }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "octoii",
                "proc",
                "spawn",
                "--session",
                &sid,
                "--sandboxed",
                "--access",
                "read-only",
                "--net",
                "proxy-only",
                "--secret-ref",
                "openai_key",
                "--",
                "/bin/sh",
                "-c",
                "true"
            ])
            .unwrap()
            .command,
            Command::Proc {
                action: ProcCommand::Spawn {
                    sandboxed: true,
                    access: CliAccessMode::ReadOnly,
                    net: Some(CliNetScope::ProxyOnly),
                    ..
                }
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["octoii", "proc", "read", &pid, "--last-cmd"])
                .unwrap()
                .command,
            Command::Proc {
                action: ProcCommand::Read {
                    last_cmd: true,
                    last_block: false,
                    ..
                }
            }
        ));
        assert!(shell_init_snippet(CliShellKind::Zsh).contains("133;A"));
        assert!(shell_init_snippet(CliShellKind::Bash).contains("133;D"));
        assert!(shell_init_snippet(CliShellKind::Fish).contains("133;C"));
    }
}
