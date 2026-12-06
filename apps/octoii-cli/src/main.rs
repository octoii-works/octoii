#[cfg(any(target_os = "macos", target_os = "linux"))]
mod commands;
mod daemon;
#[cfg(unix)]
mod exec;
mod init;
#[cfg(target_os = "macos")]
mod launchd;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod peer;
#[cfg(target_os = "macos")]
mod profile_keychain;

use std::{io, path::PathBuf};

use clap::{Parser, Subcommand};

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
    /// Execute a bounded script as the current Proc.
    Exec(exec::Exec),
    /// Run the local daemon or manage its resident service.
    Daemon(daemon::DaemonArgs),
    /// Configure authenticated cross-machine execution peers.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Peer(peer::PeerArgs),
    /// Run and inspect Agent-OS processes.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Proc(commands::ProcArgs),
    /// Open the Inline companion for an existing structured process.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Agent(commands::WatchArgs),
    /// Create and inspect Agent-OS sessions.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Session(commands::SessionArgs),
    /// Control the running Octara Display Server.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Ui(commands::UiArgs),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[command(name = "__window-ticket", hide = true)]
    WindowTicket,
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
                commands::print_skill();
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
        .with_ansi(false)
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
        Command::Exec(args) => args.run().await,
        Command::Daemon(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Peer(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Proc(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Agent(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Session(args) => args.run(&directory).await,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::Ui(_) => unreachable!("display commands are handled before profile startup"),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Command::WindowTicket => commands::issue_window_ticket(&directory).await,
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
