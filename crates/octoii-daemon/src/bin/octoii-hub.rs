//! Native transports for the keyless Siphon Hub.

mod hub;

use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use ed25519_dalek::VerifyingKey;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(version, about = "Serve a keyless Octoii sync hub")]
struct Options {
    /// Directory for isolated encrypted packs and trusted roster checkpoints.
    #[arg(long)]
    pack: PathBuf,
    /// Ed25519 roster authority public key as 64 hexadecimal characters.
    #[arg(long, value_parser = parse_authority)]
    authority: VerifyingKey,
    /// Bootstrap one scope from a trusted binary signed roster. Repeat per scope.
    #[arg(long = "roster")]
    rosters: Vec<PathBuf>,
    /// Enable storage collection with this grace in milliseconds (greater than 60000).
    #[arg(long)]
    gc_grace_ms: Option<NonZeroU64>,
    /// Address and port to bind.
    #[arg(long)]
    listen: SocketAddr,
    /// HTTP with WebSocket upgrade, or length-prefixed TCP.
    #[arg(long, value_enum, default_value_t = Transport::Http)]
    transport: Transport,
}

#[derive(Clone, Copy, ValueEnum)]
enum Transport {
    Http,
    Tcp,
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run(Options::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(options: Options) -> Result<()> {
    let hub = hub::NativeHub::open(
        &options.pack,
        options.authority,
        &options.rosters,
        options.gc_grace_ms,
    )
    .await?;
    let listener = TcpListener::bind(options.listen).await?;
    eprintln!("Octoii sync hub listening on {}", listener.local_addr()?);
    match options.transport {
        Transport::Http => hub::serve_http(listener, hub).await?,
        Transport::Tcp => hub::serve_tcp(listener, hub).await?,
    }
    Ok(())
}

fn parse_authority(input: &str) -> Result<VerifyingKey> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(input, &mut bytes)?;
    Ok(VerifyingKey::from_bytes(&bytes)?)
}
