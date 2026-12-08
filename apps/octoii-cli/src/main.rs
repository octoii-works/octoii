#[cfg(any(target_os = "macos", target_os = "linux"))]
mod commands;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod credentials;
#[cfg(unix)]
mod exec;
#[cfg(any(target_os = "linux", test))]
mod host_publication;
mod init;
#[cfg(target_os = "macos")]
mod launchd;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod proc_watch;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod tty;

use std::{io, path::PathBuf};

use clap::{Parser, Subcommand};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(about = "Local-first personal assistant")]
#[command(version = octoii_protocol::release::BUILD_VERSION)]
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
    /// Open, observe, and control browser sessions.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Browser(commands::browser::BrowserArgs),
    /// Check the script configuration or submit an edit for review.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Config(commands::config::ConfigArgs),
    /// Initialize your local identity and encrypted store.
    Init {
        /// Read the 64-hex-digit Linux profile key from standard input.
        #[cfg(target_os = "linux")]
        #[arg(long)]
        unlock_key_stdin: bool,
        /// Stage the systemd-wrapped key before provisioning a new Linux profile.
        #[cfg(target_os = "linux")]
        #[arg(long, hide = true, requires = "unlock_key_stdin")]
        seal_service_key: bool,
        /// Read the reviewed Host publication line from standard input before the unlock key.
        #[cfg(target_os = "linux")]
        #[arg(long, hide = true, requires = "unlock_key_stdin")]
        host_publication_stdin: bool,
    },
    /// Execute a bounded script as the current Proc.
    Exec(exec::Exec),
    /// Run the local daemon or manage its resident service.
    Daemon(commands::daemon_ctl::DaemonArgs),
    /// Configure authenticated cross-machine execution peers.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Peer(commands::peer::PeerArgs),
    /// Create and manage durable Session schedules.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Schedule(commands::schedule::ScheduleArgs),
    /// Read and edit long-term, scoped Memory.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Memory(commands::memory::MemoryArgs),
    /// Read or replace encrypted profile preferences.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Preferences(commands::preferences::PreferencesArgs),
    /// Run and inspect Agent-OS processes.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Proc(commands::proc::ProcArgs),
    /// Create and inspect Agent-OS sessions.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Session(commands::session::SessionArgs),
    /// Control the running Display Server.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Ui(commands::window::UiArgs),
}

fn main() {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().is_some_and(|argument| argument == "--skill") && args.next().is_none() {
            commands::print_skill();
            return;
        }
    }
    if let Err(error) = run_cli() {
        if let Some(exit) = error.downcast_ref::<CommandExit>() {
            std::process::exit(exit.0);
        }
        exit_with_error(error);
    }
}

#[derive(Debug, thiserror::Error)]
#[error("process outcome {0}")]
struct CommandExit(i32);

fn exit_with_error(error: impl std::fmt::Display) -> ! {
    eprintln!("{error}");
    std::process::exit(1);
}

#[tokio::main(flavor = "current_thread")]
async fn run_cli() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(io::stderr)
        .with_ansi(false)
        .init();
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
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Config(args) => args.run(&directory).await,
        Command::Init {
            #[cfg(target_os = "linux")]
            unlock_key_stdin,
            #[cfg(target_os = "linux")]
            seal_service_key,
            #[cfg(target_os = "linux")]
            host_publication_stdin,
        } => {
            #[cfg(target_os = "macos")]
            return init::run(&directory).await;
            #[cfg(target_os = "linux")]
            let credentials = {
                let publication = host_publication_stdin
                    .then(|| host_publication::read_bootstrap(std::io::stdin().lock()))
                    .transpose()?;
                let key = commands::daemon_ctl::input_key(unlock_key_stdin)?;
                if let Some(publication) = publication {
                    host_publication::install(&publication, &directory)?;
                }
                if seal_service_key {
                    commands::daemon_ctl::stage_linux_service_key(&directory, &key)?;
                }
                credentials::OsCredentialStore::unlocked(key)
            };
            #[cfg(target_os = "linux")]
            init::run(&directory, std::sync::Arc::new(credentials)).await
        }
        Command::Exec(args) => args.run().await,
        Command::Daemon(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Browser(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Peer(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Schedule(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Memory(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Proc(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Preferences(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Session(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Ui(_) => unreachable!("display commands are handled before profile startup"),
    }
}

fn data_dir(explicit: Option<PathBuf>) -> Result<PathBuf> {
    explicit
        .or_else(|| std::env::var_os("OCTOII_HOME").map(Into::into))
        .or_else(|| std::env::home_dir().map(|home| home.join(".octoii")))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "specify --data-dir or OCTOII_HOME").into()
        })
}
