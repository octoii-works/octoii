//! Per-user Unix socket ownership and peer admission.
use nix::unistd::geteuid;
use tokio::time::timeout;

const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tokio::net::{UnixListener, UnixStream};

pub(crate) struct LocalListener {
    listener: UnixListener,
    socket: SocketFile,
}

impl LocalListener {
    pub(crate) async fn bind(path: PathBuf) -> io::Result<Self> {
        let uid = geteuid().as_raw();
        remove_stale_socket(&path, uid).await?;
        let listener = UnixListener::bind(&path)?;
        let socket = SocketFile {
            identity: SocketIdentity::read(&path, uid)?,
            path,
        };
        fs::set_permissions(&socket.path, fs::Permissions::from_mode(0o600))?;
        Ok(Self { listener, socket })
    }

    pub(crate) async fn accept(&self) -> io::Result<UnixStream> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            match verify_peer(&stream, self.socket.identity.uid) {
                Ok(()) => return Ok(stream),
                Err(error) => tracing::debug!(%error, "rejected IPC peer"),
            }
        }
    }
}

fn verify_peer(stream: &UnixStream, uid: u32) -> io::Result<()> {
    if stream.peer_cred()?.uid() != uid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "daemon IPC requires the same user ID",
        ));
    }
    Ok(())
}

struct SocketFile {
    path: PathBuf,
    identity: SocketIdentity,
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Err(error) = self.identity.remove(&self.path) {
            tracing::warn!(path = %self.path.display(), %error, "cannot remove daemon socket");
        }
    }
}

struct SocketIdentity {
    uid: u32,
    device: u64,
    inode: u64,
}

impl SocketIdentity {
    fn read(path: &Path, uid: u32) -> io::Result<Self> {
        let info = fs::symlink_metadata(path)?;
        if !info.file_type().is_socket() || info.uid() != uid {
            return Err(io::Error::new(
                ErrorKind::AddrInUse,
                format!(
                    "{} is not a socket owned by the daemon user",
                    path.display()
                ),
            ));
        }
        Ok(Self {
            uid,
            device: info.dev(),
            inode: info.ino(),
        })
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        match fs::symlink_metadata(path) {
            Ok(info)
                if info.file_type().is_socket()
                    && info.uid() == self.uid
                    && info.dev() == self.device
                    && info.ino() == self.inode =>
            {
                match fs::remove_file(path) {
                    Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                    result => result,
                }
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

async fn remove_stale_socket(path: &Path, uid: u32) -> io::Result<()> {
    let identity = match SocketIdentity::read(path, uid) {
        Ok(identity) => identity,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    match timeout(IO_TIMEOUT, UnixStream::connect(path)).await? {
        Ok(_) => Err(io::Error::new(
            ErrorKind::AddrInUse,
            format!("an active daemon is listening on {}", path.display()),
        )),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => identity.remove(path),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
