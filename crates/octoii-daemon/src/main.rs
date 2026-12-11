use std::ffi::OsString;
use std::path::PathBuf;

use octoii_runtime::LocalNode;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<OsString> = std::env::args_os().collect();
    if args
        .get(1)
        .is_some_and(|arg| arg == octoii_daemon::pty::HOLDER_ENTRY)
    {
        octoii_daemon::run_term_holder_entry(args.into_iter().skip(2))?;
        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run_daemon(args))
}

async fn run_daemon(args: Vec<OsString>) -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let root = match args.get(1) {
        Some(dir) => PathBuf::from(dir),
        None => LocalNode::default_root()?,
    };
    let node = LocalNode::open(&root)?;
    let daemon = octoii_daemon::Daemon::start(node).await?;
    tracing::info!(
        node = %daemon.node_id(),
        socket = %daemon.socket_path().display(),
        "octoii-daemon microkernel listening"
    );

    tokio::signal::ctrl_c().await?;
    daemon.shutdown().await;
    Ok(())
}
