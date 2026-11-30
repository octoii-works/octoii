mod chat;
mod config;
mod daemon;
mod devices;
#[cfg(unix)]
mod exec;
mod init;
mod mcp;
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
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(io::stderr)
        .init();
    let result = async {
        #[cfg(target_os = "macos")]
        profile_keychain::install()?;
        run(Cli::parse()).await
    }
    .await;
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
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
