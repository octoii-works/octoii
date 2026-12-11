//! Clean Octoii Ring 0 CLI speaking unified `octoii/v1`.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use octoii_client::OctoiiClient;
use octoii_core::{
    AccessMode, FsScope, MountMode, ParentExitPolicy, ProcId, ProcInstance, PtySize, SessionId,
    VerifiedMount,
};
use octoii_protocol::SpawnProcRequest;
use octoii_runtime::NodeProfile;

#[derive(Parser)]
#[command(name = "octoii", about = "Octoii Agent OS CLI (octoii/v1)")]
struct Cli {
    /// Override profile directory (defaults to $OCTOII_HOME or ~/.octoii).
    #[arg(long, global = true)]
    home: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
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
}

#[derive(Subcommand)]
enum NodeCommand {
    Info,
    Metrics,
}

#[derive(Subcommand)]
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
    FsRead {
        session_id: SessionId,
        path: PathBuf,
        #[arg(long, default_value_t = 1)]
        start_line: u32,
        #[arg(long, default_value_t = 10)]
        max_lines: u16,
    },
}

#[derive(Subcommand)]
enum ProcCommand {
    Spawn {
        #[arg(long)]
        session: SessionId,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        sandboxed: bool,
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },
    List {
        #[arg(long)]
        session: Option<SessionId>,
    },
    Stop {
        proc_id: ProcId,
        #[arg(long = "gen", default_value_t = 1)]
        instance_gen: u64,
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
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let root = match cli.home {
        Some(dir) => dir,
        None => NodeProfile::default_root()?,
    };

    let profile = NodeProfile::open(&root)?;
    let client = OctoiiClient::connect(profile.socket_path()).await?;

    match cli.command {
        Command::Node { action } => match action {
            NodeCommand::Info => {
                println!("{}", serde_json::to_string_pretty(&client.node_info().await?)?);
            }
            NodeCommand::Metrics => {
                println!("{}", serde_json::to_string_pretty(&client.node_metrics().await?)?);
            }
        },
        Command::Session { action } => match action {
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
                println!("{}", serde_json::to_string_pretty(&session)?);
            }
            SessionCommand::List => {
                println!("{}", serde_json::to_string_pretty(&client.session_list().await?)?);
            }
            SessionCommand::Get { session_id } => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&client.session_get(session_id).await?)?
                );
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
                println!("{}", serde_json::to_string_pretty(&slice)?);
            }
        },
        Command::Proc { action } => match action {
            ProcCommand::Spawn {
                session,
                cwd,
                sandboxed,
                mut command,
            } => {
                let program = command.remove(0);
                let proc_view = client
                    .proc_spawn(SpawnProcRequest {
                        session_id: session,
                        program,
                        args: command,
                        cwd,
                        env: BTreeMap::new(),
                        size: PtySize::default(),
                        access_mode: AccessMode::Auto,
                        parent: None,
                        parent_exit_policy: ParentExitPolicy::Detached,
                        sandboxed,
                    })
                    .await?;
                println!("{}", serde_json::to_string_pretty(&proc_view)?);
            }
            ProcCommand::List { session } => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&client.proc_list(session).await?)?
                );
            }
            ProcCommand::Stop {
                proc_id,
                instance_gen,
                cascade,
            } => {
                let stopped = client
                    .proc_stop(
                        ProcInstance {
                            proc_id,
                            instance_gen,
                        },
                        cascade,
                    )
                    .await?;
                println!("{}", serde_json::to_string_pretty(&stopped)?);
            }
            ProcCommand::Pause {
                proc_id,
                instance_gen,
            } => {
                client
                    .proc_pause(ProcInstance {
                        proc_id,
                        instance_gen,
                    })
                    .await?;
                println!("paused");
            }
            ProcCommand::Resume {
                proc_id,
                instance_gen,
            } => {
                client
                    .proc_resume(ProcInstance {
                        proc_id,
                        instance_gen,
                    })
                    .await?;
                println!("resumed");
            }
        },
    }

    Ok(())
}
