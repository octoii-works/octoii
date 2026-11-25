#[cfg(target_arch = "wasm32")]
compile_error!("octoii-hub requires a native target. Build the edge library for WebAssembly.");

#[cfg(not(target_arch = "wasm32"))]
fn main() -> std::process::ExitCode {
    match native::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::collections::BTreeSet;
    use std::fs;
    use std::net::SocketAddr;
    use std::path::PathBuf;

    use clap::{Parser, ValueEnum};
    use ed25519_dalek::VerifyingKey;
    use octoii_edge::{SyncHubHandler, serve_sync_http, serve_sync_tcp};
    use siphon_store::{DeviceRoster, PackStore, PersonalVerifier};
    use tokio::net::TcpListener;

    #[derive(Parser)]
    #[command(version, about = "Serve a keyless Octoii sync hub")]
    struct Options {
        /// Directory for the hub's encrypted chunks and signed refs.
        #[arg(long)]
        pack: PathBuf,
        /// Ed25519 roster authority public key as 64 hexadecimal characters.
        #[arg(long, value_parser = parse_authority)]
        authority: VerifyingKey,
        /// Current binary signed roster for one scope. Repeat for each scope.
        #[arg(long = "roster", required = true)]
        rosters: Vec<PathBuf>,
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
    pub async fn run() -> Result<()> {
        let options = Options::parse();
        let auth = load_rosters(options.authority, &options.rosters)?;
        let store = PackStore::open(&options.pack).map_err(|error| {
            format!("opening hub PackStore {}: {error}", options.pack.display())
        })?;
        let hub = SyncHubHandler::new(store, auth);
        let listener = TcpListener::bind(options.listen)
            .await
            .map_err(|error| format!("binding hub listener {}: {error}", options.listen))?;
        eprintln!("Octoii sync hub listening on {}", listener.local_addr()?);
        match options.transport {
            Transport::Http => serve_sync_http(listener, &hub).await?,
            Transport::Tcp => serve_sync_tcp(listener, &hub).await?,
        }
        Ok(())
    }

    fn parse_authority(input: &str) -> Result<VerifyingKey> {
        let mut bytes = [0; 32];
        hex::decode_to_slice(input, &mut bytes)?;
        Ok(VerifyingKey::from_bytes(&bytes)?)
    }

    fn load_rosters(authority: VerifyingKey, paths: &[PathBuf]) -> Result<PersonalVerifier> {
        let mut verifier = PersonalVerifier::new(authority);
        let mut scopes = BTreeSet::new();
        for path in paths {
            let bytes = fs::read(path)
                .map_err(|error| format!("reading roster {}: {error}", path.display()))?;
            let roster = DeviceRoster::decode(&bytes)
                .map_err(|error| format!("decoding roster {}: {error}", path.display()))?;
            if !scopes.insert(roster.scope_id) {
                return Err(format!("multiple rosters for the scope in {}", path.display()).into());
            }
            verifier
                .install_roster(roster)
                .map_err(|error| format!("verifying roster {}: {error}", path.display()))?;
        }
        Ok(verifier)
    }

    #[cfg(test)]
    mod tests {
        use ed25519_dalek::SigningKey;
        use siphon_store::{ScopeId, ScopeKeyMode};

        use super::*;

        #[test]
        fn loads_signed_rosters_and_rejects_the_wrong_authority() {
            let authority = SigningKey::from_bytes(&[21; 32]);
            let other = SigningKey::from_bytes(&[22; 32]);
            let mut roster = DeviceRoster::new(ScopeId([11; 16]), 1, 0, ScopeKeyMode::Derived);
            roster.sign(&authority).unwrap();
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join("roster.bin");
            fs::write(&file, roster.encode().unwrap()).unwrap();

            assert!(load_rosters(authority.verifying_key(), std::slice::from_ref(&file)).is_ok());
            assert!(load_rosters(other.verifying_key(), std::slice::from_ref(&file)).is_err());
            assert!(load_rosters(authority.verifying_key(), &[file.clone(), file]).is_err());
        }
    }
}
