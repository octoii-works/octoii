use std::{io, path::Path, time::Duration};

use octoii_client::rpc::SOCKET_NAME;
use tokio::{net::UnixStream, time::timeout};

use crate::profile::{CredentialKey, load_credential};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Ensure the profile's RPC listener is accepting connections.
pub async fn ensure_daemon(directory: &Path, executable: &Path) -> io::Result<()> {
    let socket = directory.join(SOCKET_NAME);
    let listening = match UnixStream::connect(&socket).await {
        Ok(_) => true,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            false
        }
        Err(error) => return Err(error),
    };
    if !listening {
        let mut child = std::process::Command::new(executable)
            .arg("--data-dir")
            .arg(directory)
            .arg("daemon")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()?;
        // A native window or short-lived CLI does not own the daemon's lifetime.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    timeout(CONNECT_TIMEOUT, async {
        loop {
            match UnixStream::connect(&socket).await {
                Ok(_) => match load_credential(directory, CredentialKey::Host) {
                    Ok(_) => return Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                },
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) => {}
                Err(error) => return Err(error),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "daemon did not start"))?
}
