use std::collections::VecDeque;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use octoii_core::agent::{
    ApprovalDecision, ApprovalKind, ApprovalResolution, InboxItem, MessagePart, ThreadEvent,
    UserMessage,
};
use octoii_core::catalog::{McpConfig, McpTransport, ThreadSummary};
use octoii_core::llm::ReasoningEffort;
use octoii_core::stream::{LiveEvent, LiveRecvError, LiveSubscription};
use octoii_daemon::{Daemon, HostExecution, TunnelServeConfig};
use octoii_runtime::{
    LocalProfile, NewThread, NodeConfig, PeerTunnelConfig, ReadProfile, RuntimeConfig,
    RuntimeHandle, TurnOutcome, ipc::TurnOptions,
};
use siphon_store::DeviceId;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(version, about = "Local-first personal assistant")]
struct Cli {
    #[arg(long, global = true, value_name = "PATH")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize your local identity and encrypted store.
    Init,
    /// Create a thread.
    New {
        #[arg(long, conflicts_with = "workspace_id")]
        workspace: Option<PathBuf>,
        /// Attach an existing workspace by ID.
        #[arg(long)]
        workspace_id: Option<String>,
        /// Model reference. Uses the profile default when omitted.
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "New thread")]
        title: String,
        #[arg(long, default_value = "default")]
        mode: octoii_core::permissions::Mode,
    },
    /// Open a thread or send a message.
    #[command(name = "chat")]
    Interact {
        thread_id: String,
        message: Option<String>,
        /// Save inputs for a later execution session.
        #[arg(long)]
        queue: bool,
        /// Coordinate live execution through this sync hub.
        #[arg(long, conflicts_with = "queue", value_name = "URL")]
        hub: Option<String>,
        #[arg(long)]
        reviewer_model: Option<String>,
    },
    /// List threads.
    Threads,
    /// List workspaces or configure RemoteExec for a workspace on another device.
    Workspaces {
        #[command(subcommand)]
        command: Option<WorkspaceCommand>,
    },
    /// Inspect a thread's durable views.
    Views {
        thread_id: String,
        #[command(flatten)]
        artifact: ArtifactArgs,
    },
    /// Search thread titles.
    Search { query: String },
    /// Manage encrypted provider credentials.
    Secrets {
        #[command(subcommand)]
        command: SecretCommand,
    },
    /// Show or update the profile's model defaults.
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },
    /// Manage MCP servers in this profile.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    /// List devices registered with the local profile.
    Devices {
        #[command(subcommand)]
        command: Option<DeviceCommand>,
    },
    /// Synchronize encrypted scopes with a hub or a registered peer.
    Sync {
        #[arg(required_unless_present = "peer", conflicts_with = "peer")]
        endpoint: Option<String>,
        #[arg(long, value_name = "DEVICE_ID", value_parser = parse_device_id)]
        peer: Option<DeviceId>,
        #[arg(long = "relay", value_name = "URL", requires = "peer")]
        relays: Vec<String>,
        #[arg(long = "direct", value_name = "ADDR", requires = "peer")]
        direct_addrs: Vec<SocketAddr>,
        #[arg(long)]
        continuous: bool,
    },
    /// Run the local daemon or manage its resident service.
    Daemon {
        #[arg(long, value_name = "URL")]
        sync: Option<String>,
        #[arg(long = "relay", value_name = "URL")]
        relays: Vec<String>,
        #[arg(long, value_name = "LOOPBACK:PORT")]
        webhook_listen: Option<SocketAddr>,
        #[command(subcommand)]
        command: Option<DaemonCommand>,
    },
}

#[derive(Debug, Eq, PartialEq, Subcommand)]
enum DaemonCommand {
    /// Show the local daemon and macOS LaunchAgent status.
    Status,
    /// Install and start the macOS LaunchAgent. OCTOII_DAEMON can select its launcher.
    Install,
    /// Stop and remove the macOS LaunchAgent.
    Uninstall,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Set the default model and its reasoning effort.
    Model {
        model: String,
        #[arg(long, value_parser = parse_reasoning_effort)]
        reasoning: Option<ReasoningEffort>,
    },
}

#[derive(Subcommand)]
enum WorkspaceCommand {
    /// Register a directory owned by this device.
    Add { path: PathBuf },
    /// Set local reachability for a registered remote workspace.
    Remote {
        workspace_id: String,
        #[arg(long = "relay", value_name = "URL")]
        relays: Vec<String>,
        #[arg(long = "direct", value_name = "ADDR")]
        direct_addrs: Vec<SocketAddr>,
    },
}

#[derive(Subcommand)]
enum DeviceCommand {
    /// Create device keys and print a signed enrollment request.
    Request {
        #[arg(long)]
        name: String,
    },
    /// Approve a signed request and print a grant sealed to that device.
    Add {
        request: PathBuf,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Import a device grant using a verified account authority fingerprint.
    Join {
        grant: PathBuf,
        #[arg(long, value_parser = parse_device_id)]
        authority: DeviceId,
    },
    /// Reissue a device grant containing current rosters and key envelopes.
    Export {
        #[arg(value_parser = parse_device_id)]
        device: DeviceId,
    },
    /// Revoke a device and advance the key epoch of its scopes.
    Revoke {
        #[arg(value_parser = parse_device_id)]
        device: DeviceId,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Submit the local account's current signed rosters to a hub.
    Publish { endpoint: String },
    /// Display the public key used to verify signed rosters.
    Authority,
    /// Write a binary Siphon roster to standard output for hub provisioning.
    Roster {
        thread_id: Option<String>,
        #[arg(long, conflicts_with = "thread_id")]
        memory: bool,
    },
}

#[derive(Args)]
struct ArtifactArgs {
    /// Read a file from the specified artifact.
    #[arg(long, requires = "file")]
    artifact: Option<String>,
    #[arg(long, requires = "artifact")]
    file: Option<String>,
    #[arg(long, default_value_t = 0, requires = "artifact")]
    offset: u64,
    #[arg(long, default_value_t = 1024 * 1024, requires = "artifact", value_parser = clap::value_parser!(u64).range(1..=64 * 1024 * 1024))]
    limit: u64,
    /// Lazily fetch missing encrypted chunks from this hub.
    #[arg(long, requires = "artifact")]
    hub: Option<String>,
}

#[derive(Subcommand)]
enum SecretCommand {
    /// Save a credential read from standard input.
    Set { name: String },
    /// List credential names.
    List,
}

#[derive(Subcommand)]
enum McpCommand {
    /// Save an MCP server configuration.
    Add {
        #[command(subcommand)]
        transport: McpAdd,
    },
    /// List configured MCP servers.
    List,
    /// Remove an MCP server configuration.
    Remove { name: String },
}

#[derive(Subcommand)]
enum McpAdd {
    /// Launch a local stdio server from an absolute program path.
    Stdio {
        name: String,
        program: String,
        #[arg(long, value_name = "KEY=VALUE", value_parser = parse_mcp_env)]
        env: Vec<(String, String)>,
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Connect to a Streamable HTTP server.
    Http {
        name: String,
        endpoint: String,
        /// Name of a stored secret used as the bearer credential.
        #[arg(long)]
        bearer_secret: Option<String>,
    },
}

fn parse_mcp_env(value: &str) -> std::result::Result<(String, String), String> {
    let (name, value) = value
        .split_once('=')
        .filter(|(name, _)| !name.is_empty())
        .ok_or("expected an environment assignment in KEY=VALUE form")?;
    Ok((name.into(), value.into()))
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(io::stderr)
        .init();
    if let Err(error) = run(Cli::parse()).await {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    run_with_secret_reader(cli, read_secret).await
}

async fn run_with_secret_reader(cli: Cli, read_secret: fn() -> Result<String>) -> Result<()> {
    let directory = data_dir(cli.data_dir)?;
    match cli.command {
        Command::Init => {
            let profile = LocalProfile::init(&directory).await?;
            println!("{}", hex::encode(profile.device_id().0));
        }
        Command::Devices { command } => devices(&directory, command).await?,
        Command::Mcp { command } => mcp(&directory, command).await?,
        Command::Config { command } => config(&directory, command).await?,
        Command::Threads => {
            print_threads(ReadProfile::open(&directory).await?.threads().await?);
        }
        Command::Search { query } => {
            print_threads(ReadProfile::open(&directory).await?.search(&query).await?);
        }
        Command::Views {
            thread_id,
            artifact,
        } => {
            views(&ReadProfile::open(&directory).await?, &thread_id, artifact).await?;
        }
        Command::New {
            workspace,
            workspace_id,
            model,
            title,
            mode,
        } => {
            let workspace = workspace.map(std::path::absolute).transpose()?;
            let model = match model {
                Some(model) => model,
                None => ReadProfile::open(&directory)
                    .await?
                    .preferences()
                    .await?
                    .model()
                    .to_owned(),
            };
            let runtime = start_runtime(&directory).await?;
            let result = match workspace_id {
                Some(workspace_id) => {
                    runtime
                        .create_thread_in_workspace(title, model, workspace_id, mode)
                        .await
                }
                None => {
                    runtime
                        .create_thread(NewThread {
                            mode,
                            title,
                            model,
                            workspace,
                        })
                        .await
                }
            };
            runtime.shutdown().await?;
            println!("{}", result?.id);
        }
        Command::Interact {
            thread_id,
            message,
            queue,
            hub,
            reviewer_model,
        } => {
            let runtime = chat_runtime(
                directory,
                TurnOptions {
                    hub,
                    reviewer_model,
                },
            )
            .await?;
            let mode = if queue {
                InteractionMode::Queued
            } else {
                InteractionMode::Live
            };
            let result = interact(&runtime, &thread_id, message, mode).await;
            runtime.shutdown().await?;
            result?;
        }
        Command::Sync {
            endpoint,
            peer,
            relays,
            direct_addrs,
            continuous,
        } => {
            let target = match (endpoint, peer) {
                (Some(endpoint), None) => {
                    octoii_runtime::sync_client(&endpoint)?;
                    SyncTarget::Hub(endpoint)
                }
                (None, Some(device)) => SyncTarget::Peer {
                    device,
                    addresses: PeerTunnelConfig {
                        relays,
                        direct_addrs,
                    },
                },
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "select a hub endpoint or a peer",
                    )
                    .into());
                }
            };
            let runtime = start_runtime(&directory).await?;
            let result = if continuous {
                tokio::select! {
                    result = runtime_sync_loop(&runtime, &target) => result,
                    interrupted = tokio::signal::ctrl_c() => interrupted.map_err(Into::into),
                }
            } else {
                target.sync(&runtime).await.map_err(Into::into)
            };
            runtime.shutdown().await?;
            result?;
        }
        Command::Workspaces { command } => match command {
            Some(WorkspaceCommand::Add { path }) => {
                let path = std::path::absolute(path)?;
                let runtime = start_runtime(&directory).await?;
                let workspace = runtime.register_workspace(path).await;
                runtime.shutdown().await?;
                println!("{}", workspace?.id);
            }
            Some(WorkspaceCommand::Remote {
                workspace_id,
                relays,
                direct_addrs,
            }) => {
                let runtime = start_runtime(&directory).await?;
                let result = runtime
                    .set_remote_workspace(
                        &workspace_id,
                        PeerTunnelConfig {
                            relays,
                            direct_addrs,
                        },
                    )
                    .await;
                runtime.shutdown().await?;
                result?;
            }
            None => {
                for workspace in ReadProfile::open(&directory).await?.workspaces().await? {
                    println!(
                        "{}\t{}\t{}\t{}",
                        workspace.id,
                        hex::encode(workspace.host_device_id.0),
                        workspace.name,
                        workspace.root_path
                    );
                }
            }
        },
        Command::Secrets { command } => match command {
            SecretCommand::Set { name } => {
                let value = read_secret()?;
                let runtime = start_runtime(&directory).await?;
                let result = runtime.set_secret(&name, value).await;
                runtime.shutdown().await?;
                result?;
            }
            SecretCommand::List => {
                for name in ReadProfile::open(&directory).await?.secret_names().await? {
                    println!("{name}");
                }
            }
        },
        Command::Daemon {
            sync,
            relays,
            webhook_listen,
            command: Some(command),
        } => {
            if sync.is_some() || !relays.is_empty() || webhook_listen.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--sync, --relay, and --webhook-listen are foreground daemon options",
                )
                .into());
            }
            daemon_command(&directory, command).await?;
        }
        Command::Daemon {
            sync,
            relays,
            webhook_listen,
            command: None,
        } => {
            let tunnel = TunnelServeConfig {
                relays,
                ..TunnelServeConfig::default()
            };
            let profile = LocalProfile::open(&directory).await?;
            Box::pin(daemon(profile, sync, tunnel, webhook_listen)).await?;
        }
    }
    Ok(())
}

async fn config(directory: &Path, command: Option<ConfigCommand>) -> Result<()> {
    if let Some(ConfigCommand::Model { model, reasoning }) = command {
        if let Some(runtime) = connect_daemon(directory).await? {
            let result = runtime.set_model_defaults(model, reasoning).await;
            runtime.shutdown().await?;
            result?;
        } else {
            LocalProfile::open(directory)
                .await?
                .set_model_defaults(model, reasoning)
                .await?;
        }
    }
    let preferences = ReadProfile::open(directory).await?.preferences().await?;
    println!(
        "{}",
        serde_json::json!({
            "model": preferences.model(),
            "reasoning": preferences.reasoning_for(preferences.model()),
        })
    );
    Ok(())
}

fn parse_reasoning_effort(value: &str) -> std::result::Result<ReasoningEffort, serde_json::Error> {
    serde_json::from_value(serde_json::Value::String(value.into()))
}

async fn mcp(directory: &Path, command: McpCommand) -> Result<()> {
    match command {
        McpCommand::Add { transport } => {
            let (name, transport) = match transport {
                McpAdd::Stdio {
                    name,
                    program,
                    env,
                    args,
                } => (
                    name,
                    McpTransport::Stdio {
                        program,
                        args,
                        env: env.into_iter().collect(),
                    },
                ),
                McpAdd::Http {
                    name,
                    endpoint,
                    bearer_secret,
                } => (
                    name,
                    McpTransport::Http {
                        endpoint,
                        bearer_secret,
                    },
                ),
            };
            let runtime = start_runtime(directory).await?;
            let result = runtime.set_mcp(&name, &McpConfig { transport }).await;
            runtime.shutdown().await?;
            result?;
        }
        McpCommand::List => {
            for (name, config) in ReadProfile::open(directory).await?.mcp_servers().await? {
                let transport = match config.transport {
                    McpTransport::Stdio { .. } => "stdio",
                    McpTransport::Http { .. } => "http",
                };
                println!("{name}\t{transport}");
            }
        }
        McpCommand::Remove { name } => {
            let runtime = start_runtime(directory).await?;
            let result = runtime.remove_mcp(&name).await;
            runtime.shutdown().await?;
            result?;
        }
    }
    Ok(())
}

fn parse_device_id(input: &str) -> std::result::Result<DeviceId, String> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(input, &mut bytes)
        .map_err(|_| "expected a 64-character hexadecimal device ID".to_owned())?;
    Ok(DeviceId(bytes))
}

async fn devices(directory: &Path, command: Option<DeviceCommand>) -> Result<()> {
    match command {
        Some(DeviceCommand::Request { name }) => {
            let request = LocalProfile::device_request(directory, name)?;
            println!("{}", serde_json::to_string(&request)?);
        }
        Some(DeviceCommand::Join { grant, authority }) => {
            let grant = serde_json::from_slice(&std::fs::read(grant)?)?;
            let profile = LocalProfile::join(directory, grant, authority).await?;
            println!("{}", hex::encode(profile.device_id().0));
        }
        Some(DeviceCommand::Add { request, hub }) => {
            let request = serde_json::from_slice(&std::fs::read(request)?)?;
            let runtime = start_runtime(directory).await?;
            let grant = runtime.add_device(request).await;
            runtime.shutdown().await?;
            let grant = grant?;
            if let Some(hub) = hub {
                publish_rosters(directory, &hub).await?;
            }
            println!("{}", serde_json::to_string(&grant)?);
        }
        Some(DeviceCommand::Revoke { device, hub }) => {
            let runtime = start_runtime(directory).await?;
            let result = runtime.revoke_device(device).await;
            runtime.shutdown().await?;
            result?;
            if let Some(hub) = hub {
                publish_rosters(directory, &hub).await?;
            }
        }
        Some(DeviceCommand::Export { device }) => {
            let grant = ReadProfile::open(directory).await?.export_device(device)?;
            println!("{}", serde_json::to_string(&grant)?);
        }
        Some(DeviceCommand::Publish { endpoint }) => publish_rosters(directory, &endpoint).await?,
        Some(DeviceCommand::Authority) => {
            let profile = ReadProfile::open(directory).await?;
            println!("{}", hex::encode(profile.authority_id().0));
        }
        Some(DeviceCommand::Roster { thread_id, memory }) => {
            let profile = ReadProfile::open(directory).await?;
            let id = match (thread_id, memory) {
                (Some(thread), _) => profile.thread(&thread).await?.scope_id,
                (None, true) => octoii_core::memory::memory_scope_id(profile.authority_id()),
                (None, false) => profile.catalog_id(),
            };
            io::stdout()
                .lock()
                .write_all(&profile.roster(id)?.encode()?)?;
        }
        None => {
            for device in ReadProfile::open(directory).await?.devices().await? {
                println!(
                    "{}\t{}\t{}",
                    hex::encode(device.id.0),
                    device.name,
                    device.os
                );
            }
        }
    }
    Ok(())
}

async fn publish_rosters(directory: &Path, endpoint: &str) -> Result<()> {
    let hub = octoii_runtime::sync_client(endpoint)?;
    for roster in ReadProfile::open(directory).await?.current_rosters()? {
        hub.publish_roster(&roster).await?;
    }
    Ok(())
}

async fn views(profile: &ReadProfile, thread: &str, args: ArtifactArgs) -> Result<()> {
    if let (Some(artifact), Some(path)) = (args.artifact, args.file) {
        let hub = args
            .hub
            .as_deref()
            .map(octoii_runtime::sync_client)
            .transpose()?;
        let bytes = profile
            .read_artifact_file(
                thread,
                &artifact,
                &path,
                (args.offset, usize::try_from(args.limit)?),
                hub.as_ref(),
            )
            .await?;
        io::stdout().lock().write_all(&bytes)?;
    } else {
        for view in profile.views(thread).await? {
            println!("{}", serde_json::to_string_pretty(&view)?);
        }
    }
    Ok(())
}

fn data_dir(explicit: Option<PathBuf>) -> Result<PathBuf> {
    explicit
        .or_else(|| std::env::var_os("OCTOII_HOME").map(Into::into))
        .or_else(|| std::env::home_dir().map(|home| home.join(".octoii")))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "specify --data-dir or OCTOII_HOME").into()
        })
}

fn print_threads(threads: Vec<ThreadSummary>) {
    for thread in threads {
        println!("{}\t{:?}\t{}", thread.id, thread.status, thread.title);
    }
}

fn read_secret() -> Result<String> {
    let stdin = io::stdin();
    let mut value = if stdin.is_terminal() {
        rpassword::prompt_password("Secret: ")?
    } else {
        let mut buf = String::new();
        stdin.lock().read_to_string(&mut buf)?;
        buf
    };
    value.truncate(value.trim_end_matches(['\r', '\n']).len());
    if value.is_empty() {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "provide a non-empty secret").into(),
        );
    }
    Ok(value)
}

enum InteractionMode {
    Queued,
    Live,
}

enum Input {
    Item(InboxItem),
    Exit,
    Skip,
}

#[cfg(unix)]
async fn connect_daemon(directory: &Path) -> Result<Option<RuntimeHandle>> {
    match RuntimeHandle::connect_daemon(directory).await {
        Ok(runtime) => Ok(Some(runtime)),
        Err(octoii_runtime::Error::DaemonUnavailable(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(unix))]
async fn connect_daemon(_: &Path) -> Result<Option<RuntimeHandle>> {
    Ok(None)
}

async fn start_runtime(directory: &Path) -> Result<RuntimeHandle> {
    match connect_daemon(directory).await? {
        Some(runtime) => Ok(runtime),
        None => standalone_runtime(RuntimeConfig::new(directory.to_owned())).await,
    }
}

async fn standalone_runtime(config: RuntimeConfig) -> Result<RuntimeHandle> {
    Ok(RuntimeHandle::start(config, || Box::new(HostExecution)).await?)
}

async fn chat_runtime(directory: PathBuf, options: TurnOptions) -> Result<RuntimeHandle> {
    if let Some(runtime) = connect_daemon(&directory).await? {
        return Ok(runtime.with_daemon_turn_options(options));
    }
    let mut config = RuntimeConfig::new(directory);
    config.hub = options
        .hub
        .as_deref()
        .map(octoii_runtime::sync_client)
        .transpose()?;
    let needs_sync = config.hub.is_some();
    config.node = NodeConfig {
        lease: NonZeroU64::new(if needs_sync { 15_000 } else { 2_000 })
            .expect("positive execution lease"),
        reviewer_model: options.reviewer_model,
    };
    let runtime = standalone_runtime(config).await?;
    if needs_sync && let Err(error) = runtime.sync_now().await {
        runtime.shutdown().await?;
        return Err(error.into());
    }
    Ok(runtime)
}

async fn interact(
    runtime: &RuntimeHandle,
    thread: &str,
    message: Option<String>,
    mode: InteractionMode,
) -> Result<()> {
    let device = runtime.device_id();
    if let Some(input) = message {
        return handle_input(runtime, thread, parse_input(&input, device)?, &mode)
            .await
            .map(|_| ());
    }
    runtime.open_thread(thread).await?;
    if let Some(projection) = runtime.reactive().snapshot().threads.get(thread) {
        for event in projection.events.values() {
            show_event(event);
        }
    }
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        if stdin.is_terminal() {
            print!("> ");
            io::stdout().flush()?;
        }
        let Some(line) = lines.next().transpose()? else {
            return Ok(());
        };
        let input = parse_input(&line, device)?;
        match handle_input(runtime, thread, input, &mode).await {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) if error.is::<TurnFailed>() => eprintln!("{error}"),
            Err(error) => return Err(error),
        }
    }
}

fn parse_input(text: &str, device: DeviceId) -> Result<Input> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Input::Skip);
    }
    let (command, args) = text.split_once(' ').unwrap_or((text, ""));
    let message = |value: &str| UserMessage {
        parts: vec![MessagePart::Content(octoii_core::llm::InputContent::text(
            value,
        ))],
        active_view: None,
        sender_device: device,
    };
    let item = match command {
        "/exit" | "/quit" => return Ok(Input::Exit),
        "/cancel" => InboxItem::Cancel,
        "/steer" if !args.is_empty() => InboxItem::Steer(message(args)),
        "/steer" => {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "usage /steer TEXT").into());
        }
        "/approve" | "/always" | "/deny" => {
            let (id, answer) = args.split_once(' ').unwrap_or((args, ""));
            if id.is_empty() {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "provide the approval ID").into(),
                );
            }
            let decision = match command {
                "/approve" => ApprovalDecision::Approve,
                "/always" => ApprovalDecision::Always,
                _ => ApprovalDecision::Deny,
            };
            InboxItem::ResolveApproval(ApprovalResolution {
                id: id.into(),
                decision,
                answer: (!answer.is_empty()).then(|| answer.into()),
            })
        }
        _ => InboxItem::SubmitMessage(message(text)),
    };
    Ok(Input::Item(item))
}

async fn handle_input(
    runtime: &RuntimeHandle,
    thread: &str,
    input: Input,
    mode: &InteractionMode,
) -> Result<bool> {
    let item = match input {
        Input::Item(item) => item,
        Input::Exit => return Ok(false),
        Input::Skip => return Ok(true),
    };
    match mode {
        InteractionMode::Queued => {
            runtime.queue(thread, item).await?;
            println!("Queued");
        }
        InteractionMode::Live => stream_turn(runtime, thread, item).await?,
    }
    Ok(true)
}

#[derive(Default)]
struct StreamingOutput {
    current: String,
    completed: VecDeque<String>,
    reasoning: ReasoningLine,
}

#[derive(Default)]
enum ReasoningLine {
    #[default]
    Closed,
    Open,
}

impl StreamingOutput {
    fn close_reasoning(&mut self, diagnostics: &mut impl Write) -> io::Result<()> {
        if matches!(self.reasoning, ReasoningLine::Open) {
            writeln!(diagnostics)?;
            self.reasoning = ReasoningLine::Closed;
        }
        Ok(())
    }

    fn finish_line(
        &mut self,
        answer: &mut impl Write,
        diagnostics: &mut impl Write,
    ) -> io::Result<String> {
        self.close_reasoning(diagnostics)?;
        if !self.current.is_empty() {
            writeln!(answer)?;
        }
        Ok(std::mem::take(&mut self.current))
    }

    fn event(
        &mut self,
        event: LiveEvent,
        answer: &mut impl Write,
        diagnostics: &mut impl Write,
    ) -> io::Result<()> {
        match event {
            LiveEvent::TokenDelta(delta) => {
                self.close_reasoning(diagnostics)?;
                write!(answer, "{delta}")?;
                answer.flush()?;
                self.current.push_str(&delta);
            }
            LiveEvent::ReasoningDelta(delta) => {
                if matches!(self.reasoning, ReasoningLine::Closed) {
                    write!(diagnostics, "Reasoning · ")?;
                    self.reasoning = ReasoningLine::Open;
                }
                write!(diagnostics, "{delta}")?;
                diagnostics.flush()?;
            }
            LiveEvent::TurnStateChanged { phase } if phase == "llm_finished" => {
                let completed = self.finish_line(answer, diagnostics)?;
                self.completed.push_back(completed);
            }
            LiveEvent::TurnStateChanged { phase } if phase == "llm_failed" => {
                self.finish_line(answer, diagnostics)?;
            }
            LiveEvent::ToolProgress { message, .. } => writeln!(diagnostics, "Running {message}")?,
            _ => {}
        }
        Ok(())
    }

    fn already_displayed(&mut self, text: &str) -> bool {
        self.completed
            .pop_front()
            .is_some_and(|streamed| streamed == text)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct TurnFailed(String);

async fn stream_turn(runtime: &RuntimeHandle, thread: &str, item: InboxItem) -> Result<()> {
    let LiveSubscription {
        receiver: mut live, ..
    } = runtime.subscribe_live(thread).await?;
    let mut work = Box::pin(async {
        match item {
            InboxItem::SubmitMessage(message) => runtime.submit(thread, message).await,
            InboxItem::Steer(message) => runtime.steer(thread, message).await,
            InboxItem::Cancel => runtime.cancel(thread).await,
            InboxItem::ResolveApproval(resolution) => {
                runtime.resolve_approval(thread, resolution).await
            }
            InboxItem::SetViewVisibility { id, visibility } => {
                runtime.set_view_visibility(thread, id, visibility).await
            }
            InboxItem::Watch(control) => runtime.control_watch(thread, control).await,
            InboxItem::Signal(_) => Err(octoii_runtime::Error::UnsupportedTarget),
        }
    });
    let mut output = StreamingOutput::default();
    let outcome = loop {
        tokio::select! {
            outcome = &mut work => break outcome?,
            event = live.recv() => match event {
                Ok(event) => output.event(event, &mut io::stdout(), &mut io::stderr())?,
                Err(LiveRecvError::Empty | LiveRecvError::Lagged(_)) => {},
                Err(LiveRecvError::Closed) => break work.await?,
            },
        }
    };
    loop {
        match live.try_recv() {
            Ok(event) => output.event(event, &mut io::stdout(), &mut io::stderr())?,
            Err(LiveRecvError::Lagged(_)) => {}
            Err(LiveRecvError::Empty | LiveRecvError::Closed) => break,
        }
    }
    output.finish_line(&mut io::stdout(), &mut io::stderr())?;
    display_turn(outcome, &mut output)
}

fn display_turn(outcome: TurnOutcome, output: &mut StreamingOutput) -> Result<()> {
    match outcome {
        TurnOutcome::Queued => println!("Queued"),
        TurnOutcome::Complete(events) => {
            for (_, event) in events {
                match event {
                    ThreadEvent::TurnFailed { summary } => return Err(TurnFailed(summary).into()),
                    ThreadEvent::AssistantTurn(ref answer)
                        if output.already_displayed(&answer.text) => {}
                    _ => show_event(&event),
                }
            }
        }
    }
    Ok(())
}

fn show_event(event: &ThreadEvent) {
    match event {
        ThreadEvent::UserMessage { parts, .. } => {
            for part in parts {
                if let MessagePart::Content(octoii_core::llm::InputContent::InputText { text }) =
                    part
                {
                    println!("> {text}");
                }
            }
        }
        ThreadEvent::AssistantTurn(answer) if !answer.text.is_empty() => {
            println!("{}", answer.text)
        }
        ThreadEvent::ToolResult {
            tool_name,
            output,
            interrupted,
            ..
        } => {
            if *interrupted {
                println!("{tool_name} was interrupted");
            } else {
                println!("{tool_name} {output}");
            }
        }
        ThreadEvent::ViewUpdated { view_id, title, .. } => println!("{title} · {view_id}"),
        ThreadEvent::ApprovalRequested(request) => {
            match &request.kind {
                ApprovalKind::Question { prompt, .. } => println!("{prompt}"),
                ApprovalKind::ToolCalls(calls) => {
                    let tools = calls
                        .iter()
                        .map(|call| call.call.name.as_str())
                        .collect::<Vec<_>>();
                    println!("Approve {}", tools.join(", "));
                }
            }
            println!("/approve {} [answer] or /deny {}", request.id, request.id);
        }
        ThreadEvent::TurnFailed { summary } | ThreadEvent::InterruptNotice { summary, .. } => {
            eprintln!("{summary}");
        }
        _ => {}
    }
}

enum SyncTarget {
    Hub(String),
    Peer {
        device: DeviceId,
        addresses: PeerTunnelConfig,
    },
}

impl SyncTarget {
    async fn sync(&self, runtime: &RuntimeHandle) -> octoii_runtime::Result<()> {
        match self {
            Self::Hub(endpoint) => runtime.sync_to(endpoint).await,
            Self::Peer { device, addresses } => runtime.sync_peer(*device, addresses.clone()).await,
        }
    }
}

async fn runtime_sync_loop(runtime: &RuntimeHandle, target: &SyncTarget) -> Result<()> {
    loop {
        if let Err(error) = target.sync(runtime).await {
            tracing::warn!(%error, "sync attempt failed");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn daemon_command(directory: &Path, command: DaemonCommand) -> Result<()> {
    match command {
        DaemonCommand::Status => {
            if let Some(runtime) = connect_daemon(directory).await? {
                let status = runtime.daemon_status().await;
                runtime.shutdown().await?;
                let status = status?;
                println!(
                    "Daemon running (PID {}, device {}, IPC {}, {})",
                    status.pid,
                    hex::encode(status.device.0),
                    status.protocol_version,
                    status.build
                );
            } else {
                println!("Daemon stopped");
            }
            #[cfg(target_os = "macos")]
            {
                let status = octoii_daemon::launchd::status()?;
                let state = match (status.installed, status.loaded) {
                    (true, true) => "installed and loaded",
                    (true, false) => "installed",
                    (false, true) => "loaded",
                    (false, false) => "absent",
                };
                println!("LaunchAgent {state} ({})", status.plist.display());
            }
        }
        #[cfg(target_os = "macos")]
        DaemonCommand::Install => {
            ReadProfile::open(directory).await?;
            if !octoii_daemon::launchd::status()?.loaded
                && let Some(runtime) = connect_daemon(directory).await?
            {
                runtime.shutdown().await?;
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "stop the running daemon for this profile before installing the LaunchAgent",
                )
                .into());
            }
            let launcher = std::env::var_os("OCTOII_DAEMON")
                .map(PathBuf::from)
                .map_or_else(std::env::current_exe, Ok)?;
            octoii_daemon::launchd::install(directory, &launcher)?;
            println!("LaunchAgent installed");
        }
        #[cfg(target_os = "macos")]
        DaemonCommand::Uninstall => {
            octoii_daemon::launchd::uninstall()?;
            println!("LaunchAgent removed");
        }
        #[cfg(not(target_os = "macos"))]
        DaemonCommand::Install | DaemonCommand::Uninstall => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "daemon install and uninstall require macOS. Use octoii daemon to run in the foreground.",
            )
            .into());
        }
    }
    Ok(())
}

async fn daemon(
    profile: LocalProfile,
    endpoint: Option<String>,
    tunnel: TunnelServeConfig,
    webhook_listen: Option<SocketAddr>,
) -> Result<()> {
    let client = endpoint
        .as_deref()
        .map(octoii_runtime::sync_client)
        .transpose()?;
    let (webhook, inbox) = match webhook_listen {
        Some(address) => {
            let (service, inbox) = octoii_daemon::WebhookService::bind(address, &profile).await?;
            (Some(service), Some(inbox))
        }
        None => (None, None),
    };
    let daemon = Daemon::new(profile, client);
    let ingest = async {
        match webhook {
            Some(service) => service.serve().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        result = Box::pin(daemon.run(tunnel, inbox)) => result?,
        result = ingest => result?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn streaming_prints_reasoning_and_only_once_matches_the_persisted_answer() {
        let mut stream = StreamingOutput::default();
        let mut answer = Vec::new();
        let mut diagnostics = Vec::new();
        for event in [
            LiveEvent::ReasoningDelta("one ".into()),
            LiveEvent::ReasoningDelta("two".into()),
            LiveEvent::TokenDelta("exact ".into()),
            LiveEvent::TokenDelta("answer".into()),
            LiveEvent::TurnStateChanged {
                phase: "llm_finished".into(),
            },
        ] {
            stream.event(event, &mut answer, &mut diagnostics).unwrap();
        }
        assert_eq!(answer, b"exact answer\n");
        assert_eq!(
            String::from_utf8(diagnostics).unwrap(),
            "Reasoning · one two\n"
        );
        assert!(stream.already_displayed("exact answer"));
        assert!(!stream.already_displayed("exact answer"));
    }

    #[test]
    fn failed_durable_turn_is_reported_to_the_command_caller() {
        let failure = display_turn(
            TurnOutcome::Complete(vec![(
                0,
                ThreadEvent::TurnFailed {
                    summary: "provider disconnected".into(),
                },
            )]),
            &mut StreamingOutput::default(),
        )
        .unwrap_err();
        assert!(failure.is::<TurnFailed>());
        assert_eq!(failure.to_string(), "provider disconnected");
    }

    fn test_tunnel() -> TunnelServeConfig {
        TunnelServeConfig {
            relays: vec![],
            stun: vec![],
        }
    }

    async fn commit_test_view(
        profile: &LocalProfile,
        thread: &ThreadSummary,
    ) -> octoii_core::view::DurableView {
        use octoii_core::view::{DurableView, SurfaceContent, ViewPayload};

        let view = DurableView {
            id: "live".into(),
            title: "new view".into(),
            revision: 1,
            open: true,
            content: ViewPayload::Surface(SurfaceContent::Detail {
                summary: None,
                markdown: "committed while daemon runs".into(),
                metadata: vec![],
            }),
        };
        let scope = profile.scope(thread.scope_id).unwrap();
        let mut tx = scope.begin().await.unwrap();
        tx.put(
            octoii_core::schema::view_key(&view.id),
            octoii_core::schema::encode(&view).unwrap(),
        );
        let at = profile.commit_time(tx.snapshot()).unwrap();
        scope
            .commit(tx, at, siphon_store::Durability::FullSync)
            .await
            .unwrap();
        view
    }

    fn args(directory: &Path, command: &[&str]) -> Cli {
        Cli::try_parse_from(
            ["octoii", "--data-dir", directory.to_str().unwrap()]
                .into_iter()
                .chain(command.iter().copied()),
        )
        .unwrap()
    }

    #[test]
    fn sync_and_daemon_parse_key_addressed_tunnel_options() {
        let device = "31".repeat(32);
        let ip = "127.0.0.1:4200";
        let relay = "https://relay.example.invalid";
        let peer = args(
            Path::new("/tmp"),
            &["sync", "--peer", &device, "--relay", relay, "--direct", ip],
        );
        let Command::Sync {
            endpoint,
            peer,
            relays,
            direct_addrs,
            ..
        } = peer.command
        else {
            panic!("expected peer sync");
        };
        assert_eq!(endpoint, None);
        assert_eq!(peer, Some(DeviceId([0x31; 32])));
        assert_eq!(relays, [relay]);
        assert_eq!(direct_addrs, [ip.parse::<SocketAddr>().unwrap()]);

        let hub = args(Path::new("/tmp"), &["sync", "tcp://127.0.0.1:4000"]);
        assert!(matches!(
            hub.command,
            Command::Sync {
                endpoint: Some(_),
                peer: None,
                ..
            }
        ));
        assert!(
            Cli::try_parse_from(["octoii", "sync", "tcp://127.0.0.1:4000", "--peer", &device])
                .is_err()
        );
        let daemon = args(Path::new("/tmp"), &["daemon", "--relay", relay]);
        assert!(matches!(
            daemon.command,
            Command::Daemon { relays, command: None, .. } if relays == [relay]
        ));
        let workspace = args(
            Path::new("/tmp"),
            &["workspaces", "remote", "workspace", "--direct", ip],
        );
        assert!(matches!(workspace.command, Command::Workspaces {
            command: Some(WorkspaceCommand::Remote { workspace_id, direct_addrs, .. })
        } if workspace_id == "workspace" && direct_addrs == [ip.parse::<SocketAddr>().unwrap()]));
    }

    #[tokio::test]
    async fn daemon_accepts_lifecycle_commands_and_separates_foreground_options() {
        let path = Path::new("/tmp");
        for (subcommand, expected) in [
            ("status", DaemonCommand::Status),
            ("install", DaemonCommand::Install),
            ("uninstall", DaemonCommand::Uninstall),
        ] {
            let cli = args(path, &["daemon", subcommand]);
            assert!(matches!(
                cli.command,
                Command::Daemon { command: Some(command), .. } if command == expected
            ));
        }
        assert!(Cli::try_parse_from(["octoii", "daemon", "--data-dir", "/tmp", "status"]).is_ok());
        let invalid = args(path, &["daemon", "--relay", "https://x.invalid", "status"]);
        assert!(
            run(invalid)
                .await
                .unwrap_err()
                .to_string()
                .contains("foreground")
        );
    }

    #[tokio::test]
    async fn mcp_commands_round_trip_stdio_and_http_and_list_during_daemon_execution() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        run(args(path, &["init"])).await.unwrap();
        let program = path.join("fixture-mcp");
        let program = program.to_str().unwrap();
        run(args(
            path,
            &[
                "mcp",
                "add",
                "stdio",
                "local",
                program,
                "--env",
                "EMPTY=",
                "--env",
                "FORMAT=a=b",
                "--",
                "--mode",
                "stdio",
                "--env",
            ],
        ))
        .await
        .unwrap();
        let endpoint = "https://service.example.invalid/mcp";
        run(args(
            path,
            &[
                "mcp",
                "add",
                "http",
                "remote",
                endpoint,
                "--bearer-secret",
                "mcp-token",
            ],
        ))
        .await
        .unwrap();
        let configured = [
            (
                "local".into(),
                McpConfig {
                    transport: McpTransport::Stdio {
                        program: program.into(),
                        args: ["--mode", "stdio", "--env"].map(str::to_owned).into(),
                        env: [
                            ("EMPTY".into(), String::new()),
                            ("FORMAT".into(), "a=b".into()),
                        ]
                        .into(),
                    },
                },
            ),
            (
                "remote".into(),
                McpConfig {
                    transport: McpTransport::Http {
                        endpoint: endpoint.into(),
                        bearer_secret: Some("mcp-token".into()),
                    },
                },
            ),
        ]
        .into();
        let profile = LocalProfile::open(path).await.unwrap();
        assert_eq!(profile.mcp_servers().await.unwrap(), configured);
        let reader = ReadProfile::open(path).await.unwrap();
        let daemon = Daemon::new(profile, None);
        let list_while_running = async {
            tokio::task::yield_now().await;
            assert!(LocalProfile::open(path).await.is_err());
            run(args(path, &["mcp", "list"])).await.unwrap();
            assert_eq!(reader.mcp_servers().await.unwrap(), configured);
            daemon.profile().remove_mcp("remote").await.unwrap();
            assert_eq!(
                reader
                    .mcp_servers()
                    .await
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>(),
                ["local"]
            );
        };
        tokio::select! {
            result = daemon.run(test_tunnel(), None) => panic!("daemon stopped: {result:?}"),
            () = list_while_running => {}
        }
        drop(daemon);
        run(args(path, &["mcp", "remove", "local"])).await.unwrap();
        run(args(path, &["mcp", "list"])).await.unwrap();
        assert!(reader.mcp_servers().await.unwrap().is_empty());
    }

    #[test]
    fn mcp_env_parser_rejects_missing_assignment_or_empty_name() {
        assert!(parse_mcp_env("MISSING").is_err());
        assert!(parse_mcp_env("=value").is_err());
        assert_eq!(
            parse_mcp_env("A=one=two").unwrap(),
            ("A".into(), "one=two".into())
        );
    }

    #[tokio::test]
    async fn real_pack_store_reopens_for_each_local_cli_command() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        run(args(path, &["init"])).await.unwrap();
        run(args(path, &["new", "--title", "PackStore smoke"]))
            .await
            .unwrap();
        let profile = LocalProfile::open(path).await.unwrap();
        let thread = profile.threads().await.unwrap().pop().unwrap();
        profile
            .set_secret("test", "hidden-string".into())
            .await
            .unwrap();
        drop(profile);
        run(args(
            path,
            &["chat", &thread.id, "offline message", "--queue"],
        ))
        .await
        .unwrap();
        run(args(path, &["threads"])).await.unwrap();
        run(args(path, &["views", &thread.id])).await.unwrap();
        run(args(path, &["search", "smoke"])).await.unwrap();
        run(args(path, &["secrets", "list"])).await.unwrap();
        run(args(path, &["devices"])).await.unwrap();
        let profile = LocalProfile::open(path).await.unwrap();
        assert_eq!(profile.search("smoke").await.unwrap().len(), 1);
        assert_eq!(profile.secret_names().await.unwrap(), ["test"]);
        let scope = profile.scope(thread.scope_id).unwrap();
        let snapshot = scope.reader().snapshot().await.unwrap();
        let queue = scope
            .reader()
            .range(
                &snapshot,
                siphon_db::KeyRange::prefix(octoii_core::schema::INBOX),
            )
            .await
            .unwrap();
        assert_eq!(queue.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_reads_and_writes_through_a_running_daemon() {
        use std::sync::Arc;

        use octoii_ai::{
            drivers,
            models::{Host, Models, Provider},
        };
        use octoii_core::llm::{
            Credential, CredentialStore, Credentials, MockTransport, catalogue,
        };
        let model = "openrouter/deepseek/deepseek-v4.1-flash-1017";

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let profile = LocalProfile::init(path).await.unwrap();
        let device = profile.device_id();
        let credentials = Arc::new(CredentialStore::default());
        credentials
            .keep(
                "openrouter",
                &Credential::ApiKey {
                    api_key: "cli-test".into(),
                },
            )
            .unwrap();
        let transport = Arc::new(MockTransport::default());
        transport.responses.lock().unwrap().push_back(vec![
            concat!(
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"daemon answer\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"m\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"daemon answer\"}]}],\"usage\":{\"input_tokens\":2,\"output_tokens\":2}}}\n\n",
            )
            .into(),
        ]);
        let models = Arc::new(Models::new(
            Host {
                credentials,
                transport: transport.clone(),
                new_id: Arc::new(|| "cli-test".into()),
                clock: Arc::new(|| 0),
            },
            vec![Provider::of(Arc::new(drivers::OPENROUTER))],
            catalogue::bundled(),
        ));
        let daemon = Daemon::new(profile, None).with_models(models);
        let reader = ReadProfile::open(path).await.unwrap();
        let (stop, stopping) = tokio::sync::oneshot::channel();
        let exercise = async {
            let runtime = loop {
                if let Some(runtime) = connect_daemon(path).await.unwrap() {
                    break runtime;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let status = runtime.daemon_status().await.unwrap();
            assert_eq!(status.device, device);
            runtime.shutdown().await.unwrap();
            assert!(LocalProfile::open(path).await.is_err());

            run(args(
                path,
                &["config", "model", model, "--reasoning", "low"],
            ))
            .await
            .unwrap();
            let preferences = reader.preferences().await.unwrap();
            assert_eq!(preferences.model(), model);
            assert_eq!(preferences.reasoning_for(model), Some(ReasoningEffort::Low));
            assert_eq!(preferences.reasoning_for("openai/gpt-6.1-sol"), None);
            run(args(path, &["new", "--title", "Created in the daemon"]))
                .await
                .unwrap();
            let thread = reader.threads().await.unwrap().pop().unwrap();
            run(args(path, &["chat", &thread.id, "Say hello"]))
                .await
                .unwrap();
            assert!(reader.history(&thread.id).await.unwrap().iter().any(
                |(_, event)| matches!(event, ThreadEvent::AssistantTurn(answer) if answer.text == "daemon answer")
            ));
            let body: serde_json::Value =
                serde_json::from_slice(transport.requests.lock().unwrap()[0].body()).unwrap();
            assert_eq!(body["model"], "deepseek/deepseek-v4.1-flash-1017");
            assert_eq!(body["reasoning"]["effort"], "low");

            run_with_secret_reader(args(path, &["secrets", "set", "mcp-test"]), || {
                Ok("test credential".into())
            })
            .await
            .unwrap();
            run(args(path, &["secrets", "list"])).await.unwrap();
            assert_eq!(reader.secret_names().await.unwrap(), ["mcp-test"]);

            run(args(
                path,
                &[
                    "mcp",
                    "add",
                    "http",
                    "test-server",
                    "https://mcp.example.invalid",
                    "--bearer-secret",
                    "mcp-test",
                ],
            ))
            .await
            .unwrap();
            run(args(path, &["mcp", "list"])).await.unwrap();
            assert!(
                reader
                    .mcp_servers()
                    .await
                    .unwrap()
                    .contains_key("test-server")
            );
            run(args(path, &["mcp", "remove", "test-server"]))
                .await
                .unwrap();
            assert!(reader.mcp_servers().await.unwrap().is_empty());

            let view = commit_test_view(daemon.profile(), &thread).await;
            run(args(path, &["threads"])).await.unwrap();
            run(args(path, &["views", &thread.id])).await.unwrap();
            assert_eq!(reader.views(&thread.id).await.unwrap(), [view]);
            stop.send(()).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                daemon.run_until(test_tunnel(), None, async {
                    let _ = stopping.await;
                }),
                Box::pin(exercise)
            )
            .0
            .unwrap();
        })
        .await
        .unwrap();
        assert!(!path.join(octoii_runtime::ipc::SOCKET_NAME).exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_does_not_fall_back_after_daemon_protocol_failure() {
        use octoii_runtime::ipc::SOCKET_NAME;
        use tokio::{io::AsyncWriteExt, net::UnixListener};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        drop(LocalProfile::init(path).await.unwrap());
        let listener = UnixListener::bind(path.join(SOCKET_NAME)).unwrap();
        let fake_daemon = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_u32(0).await.unwrap();
        };
        let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(fake_daemon, run(args(path, &["new"])))
        })
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(
            ReadProfile::open(path)
                .await
                .unwrap()
                .threads()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn read_commands_observe_new_commits_while_a_live_daemon_holds_the_writer_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let profile = LocalProfile::init(path).await.unwrap();
        let _first = profile
            .create_thread(NewThread {
                title: "first".into(),
                model: "unconfigured/model".into(),
                workspace: None,
                mode: octoii_core::permissions::Mode::Default,
            })
            .await
            .unwrap();
        let reader = ReadProfile::open(path).await.unwrap();
        let daemon = Daemon::new(profile, None);
        let exercise = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(LocalProfile::open(path).await.is_err());
            let thread = daemon
                .profile()
                .create_thread(NewThread {
                    title: "new concurrent result".into(),
                    model: "unconfigured/model".into(),
                    workspace: None,
                    mode: octoii_core::permissions::Mode::Default,
                })
                .await
                .unwrap();
            let scope = daemon.profile().scope(thread.scope_id).unwrap();
            assert!(std::sync::Arc::ptr_eq(
                scope.reader().cache(),
                daemon.profile().cache()
            ));
            let view = commit_test_view(daemon.profile(), &thread).await;
            assert_eq!(reader.threads().await.unwrap().len(), 2);
            assert_eq!(reader.search("concurrent").await.unwrap()[0].id, thread.id);
            assert_eq!(reader.views(&thread.id).await.unwrap()[0], view);
            let scope = reader.scope(thread.scope_id).unwrap();
            assert!(std::sync::Arc::ptr_eq(scope.cache(), reader.cache()));
            run(args(path, &["threads"])).await.unwrap();
            run(args(path, &["views", &thread.id])).await.unwrap();
            run(args(path, &["search", "concurrent"])).await.unwrap();
            run(args(path, &["devices"])).await.unwrap();
        };
        tokio::select! {result=daemon.run(test_tunnel(), None)=>panic!("daemon stopped: {result:?}"),_=exercise=>{}}
    }
}
