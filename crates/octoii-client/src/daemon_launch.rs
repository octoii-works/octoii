use std::{io, path::Path, time::Duration};

use octoii_protocol::rpc::{RpcCredential, SOCKET_NAME};
use tokio::{net::UnixStream, time::timeout};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Start the local listener if needed and return the credential supplied by the host.
pub async fn ensure_daemon(
    directory: &Path,
    executable: &Path,
    unlock_socket: Option<&Path>,
    read_host: impl Fn(&Path) -> io::Result<RpcCredential>,
) -> io::Result<RpcCredential> {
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
        check_unlock(unlock_socket).await?;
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
                Ok(_) => match read_host(directory) {
                    Ok(credential) => return Ok(credential),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                },
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    check_unlock(unlock_socket).await?;
                }
                Err(error) => return Err(error),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "daemon did not start"))?
}

async fn check_unlock(socket: Option<&Path>) -> io::Result<()> {
    if let Some(socket) = socket
        && UnixStream::connect(socket).await.is_ok()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "daemon is awaiting the local profile key; run octoii daemon unlock",
        ));
    }
    Ok(())
}
