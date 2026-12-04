mod chat;
mod config;
mod daemon;
mod devices;
#[cfg(unix)]
mod exec;
mod init;
mod mcp;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod proc_os;
#[cfg(target_os = "macos")]
mod profile_keychain;
mod secrets;
mod sync;
mod threads;
mod views;
mod workspaces;

use std::{
    io,
    path::{Path, PathBuf},
};

use clap::{Parser, Subcommand};
use octoii_client::RuntimeHandle;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(version, about = "Local-first personal assistant")]
#[cfg_attr(
    any(target_os = "macos", target_os = "linux"),
    command(after_help = "Run octoii --skill for the Agent-OS command guide.")
)]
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
    New(threads::New),
    /// Open a thread or send a message.
    Chat(chat::Chat),
    /// Execute CodeMode in the conversation bound to this process.
    #[cfg(unix)]
    Exec(exec::Exec),
    /// List threads.
    Threads,
    /// List retained turn IDs for a thread.
    Checkpoints { thread: String },
    /// Restore a thread's content and model context from before a turn.
    RevertThread { thread: String, turn_id: u64 },
    /// List workspaces or configure RemoteExec for a workspace on another device.
    Workspaces(workspaces::Workspaces),
    /// Inspect a thread's durable views.
    Views(views::Views),
    /// Search thread titles.
    Search { query: String },
    /// Manage encrypted provider credentials.
    Secrets(secrets::Secrets),
    /// Show or update the profile's model defaults.
    Config(config::Config),
    /// Manage MCP servers in this profile.
    Mcp(mcp::Mcp),
    /// List devices registered with the local profile.
    Devices(devices::Devices),
    /// Synchronize encrypted scopes with a hub or a registered peer.
    Sync(sync::Sync),
    /// Run the local daemon or manage its resident service.
    Daemon(daemon::DaemonArgs),
    /// Run and inspect Agent-OS processes.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Proc(proc_os::ProcArgs),
    /// Create and inspect Agent-OS sessions.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Session(proc_os::SessionArgs),
    /// Control the running Octara Display Server.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Ui(proc_os::UiArgs),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[command(name = "__ui-display-ticket", hide = true)]
    UiDisplayTicket,
}

fn main() {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let mut args = std::env::args_os().skip(1);
        if let Some(first) = args.next() {
            if first == "__term-holder" {
                if let Err(error) = octoii_daemon::run_term_holder_entry(args) {
                    exit_with_error(error);
                }
                return;
            }
            if first == "--skill" && args.next().is_none() {
                proc_os::print_skill();
                return;
            }
        }
    }
    if let Err(error) = run_cli() {
        exit_with_error(error);
    }
}

fn exit_with_error(error: impl std::fmt::Display) -> ! {
    eprintln!("{error}");
    std::process::exit(1);
}

#[tokio::main(flavor = "current_thread")]
async fn run_cli() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(io::stderr)
        .init();
    #[cfg(target_os = "macos")]
    profile_keychain::install()?;
    run(Cli::parse()).await
}

async fn run(cli: Cli) -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Command::Ui(args) = cli.command {
        let directory = if args.wants_skill() {
            PathBuf::new()
        } else {
            data_dir(cli.data_dir)?
        };
        return args.run(&directory).await;
    }
    let directory = data_dir(cli.data_dir)?;
    match cli.command {
        Command::Init => init::run(&directory).await,
        Command::New(args) => args.run(&directory).await,
        Command::Chat(args) => args.run(&directory).await,
        #[cfg(unix)]
        Command::Exec(args) => args.run(&directory).await,
        Command::Threads => threads::list(&directory).await,
        Command::Checkpoints { thread } => threads::checkpoints(&directory, &thread).await,
        Command::RevertThread { thread, turn_id } => {
            connect(&directory)
                .await?
                .revert_thread_checkpoint(&thread, turn_id)
                .await?;
            Ok(())
        }
        Command::Workspaces(args) => args.run(&directory).await,
        Command::Views(args) => args.run(&directory).await,
        Command::Search { query } => threads::search(&directory, &query).await,
        Command::Secrets(args) => args.run(&directory).await,
        Command::Config(args) => args.run(&directory).await,
        Command::Mcp(args) => args.run(&directory).await,
        Command::Devices(args) => args.run(&directory).await,
        Command::Sync(args) => args.run(&directory).await,
        Command::Daemon(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Proc(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Session(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Ui(_) => unreachable!("display commands are handled before profile startup"),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::UiDisplayTicket => proc_os::issue_display_ticket(&directory).await,
    }
}

#[cfg(unix)]
async fn connect(directory: &Path) -> Result<RuntimeHandle> {
    Ok(RuntimeHandle::connect_or_spawn_daemon(directory, daemon::launcher()?).await?)
}

#[cfg(not(unix))]
async fn connect(_: &Path) -> Result<RuntimeHandle> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the local daemon requires Unix sockets",
    )
    .into())
}

#[cfg(unix)]
async fn connect_with_options(
    directory: &Path,
    options: octoii_client::ipc::TurnOptions,
) -> Result<RuntimeHandle> {
    Ok(
        RuntimeHandle::connect_or_spawn_daemon_with_options(
            directory,
            daemon::launcher()?,
            options,
        )
        .await?,
    )
}

#[cfg(not(unix))]
async fn connect_with_options(
    directory: &Path,
    _: octoii_client::ipc::TurnOptions,
) -> Result<RuntimeHandle> {
    connect(directory).await
}

fn data_dir(explicit: Option<PathBuf>) -> Result<PathBuf> {
    explicit
        .or_else(|| std::env::var_os("OCTOII_HOME").map(Into::into))
        .or_else(|| std::env::home_dir().map(|home| home.join(".octoii")))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "specify --data-dir or OCTOII_HOME").into()
        })
}

#[cfg(all(test, unix))]
mod test_support;
