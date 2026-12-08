//! Private same-user startup rendezvous for manually unlocked Linux profiles.

use nix::{
    sys::termios::{LocalFlags, SetArg, Termios, tcgetattr, tcsetattr},
    unistd::geteuid,
};
use octoii_runtime::profile::linux::{self, SYSTEMD_PROFILE_KEY};

use crate::credentials::OsCredentialStore;

pub(crate) const UNLOCK_SOCKET: &str = "daemon-unlock.sock";
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};
use zeroize::Zeroizing;

const LOCK: &str = "daemon-unlock.lock";
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);

fn read_key(input: impl Read) -> io::Result<Zeroizing<[u8; 32]>> {
    let mut input = BufReader::new(input).take(67);
    let mut line = Zeroizing::new(Vec::new());
    input.read_until(b'\n', &mut line)?;
    let line = line.strip_suffix(b"\n").unwrap_or(&line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut key = Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(line, key.as_mut()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the profile key must contain 64 hexadecimal characters",
        )
    })?;
    if key.iter().all(|byte| *byte == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the profile key must be randomly generated",
        ));
    }
    Ok(key)
}

pub(crate) fn input_key(from_stdin: bool) -> io::Result<Zeroizing<[u8; 32]>> {
    if from_stdin {
        let input = io::stdin();
        if input.is_terminal() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "use the protected prompt for terminal input",
            ));
        }
        return read_key(input.lock());
    }
    let mut tty = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    let terminal = Terminal {
        settings: tcgetattr(&tty)?,
        tty: tty.try_clone()?,
    };
    let mut hidden = terminal.settings.clone();
    hidden
        .local_flags
        .remove(LocalFlags::ECHO | LocalFlags::ECHONL | LocalFlags::ISIG);
    tcsetattr(&tty, SetArg::TCSANOW, &hidden)?;
    tty.write_all(b"Profile unlock key (64 hexadecimal characters): ")?;
    tty.flush()?;
    let key = read_key(&tty);
    drop(terminal);
    tty.write_all(b"\n")?;
    key
}

struct Terminal {
    tty: File,
    settings: Termios,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = tcsetattr(&self.tty, SetArg::TCSANOW, &self.settings);
    }
}

fn profile_directory(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_dir() || metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "profile directory must be private to the daemon user",
        ));
    }
    Ok(path)
}

fn check_socket(path: &Path) -> io::Result<()> {
    let entry = fs::symlink_metadata(path)?;
    if !entry.file_type().is_socket()
        || entry.uid() != geteuid().as_raw()
        || entry.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unlock socket is not private to the daemon user",
        ));
    }
    Ok(())
}

fn check_owner(stream: &UnixStream) -> io::Result<()> {
    if stream.peer_cred()?.uid() != geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unlock requires the daemon user",
        ));
    }
    Ok(())
}

/// The lock is retained until the resident service exits, including while it waits for a key.
pub(super) async fn prepare(
    directory: &Path,
    systemd: bool,
) -> io::Result<(File, OsCredentialStore)> {
    let directory = profile_directory(directory)?;
    linux::check_encrypted_profile(&directory)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(directory.join(LOCK))?;
    lock.try_lock().map_err(|error| {
        io::Error::other(format!("could not lock Linux profile bootstrap: {error}"))
    })?;
    if systemd {
        let credentials = env::var_os("CREDENTIALS_DIRECTORY").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "systemd did not supply the credentials directory",
            )
        })?;
        let path = PathBuf::from(credentials).join(SYSTEMD_PROFILE_KEY);
        let key = read_service_key(&path)?;
        let credentials = OsCredentialStore::unlocked(key);
        credentials.verify_profile(&directory)?;
        return Ok((lock, credentials));
    }
    let path = directory.join(UNLOCK_SOCKET);
    match check_socket(&path) {
        Ok(()) => fs::remove_file(&path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&path)?;
    let _socket = UnlockSocket(path.clone());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    tracing::info!("Linux profile is awaiting manual unlock");
    loop {
        let (mut stream, _) = listener.accept().await?;
        if check_owner(&stream).is_err() {
            continue;
        }
        let mut key = Zeroizing::new([0; 32]);
        if !matches!(
            timeout(EXCHANGE_TIMEOUT, stream.read_exact(key.as_mut())).await,
            Ok(Ok(_))
        ) {
            continue;
        }
        let credentials = OsCredentialStore::unlocked(key);
        if credentials.verify_profile(&directory).is_err() {
            let _ = timeout(EXCHANGE_TIMEOUT, stream.write_all(&[0])).await;
            continue;
        }
        let _ = timeout(EXCHANGE_TIMEOUT, stream.write_all(&[1])).await;
        return Ok((lock, credentials));
    }
}

fn read_service_key(path: &Path) -> io::Result<Zeroizing<[u8; 32]>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() || file.metadata()?.len() != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "systemd profile credential has the wrong size",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        use std::{mem::MaybeUninit, os::fd::AsRawFd};

        let mut filesystem = MaybeUninit::<nix::libc::statfs>::uninit();
        // SAFETY: the open file descriptor remains valid and fstatfs writes the out structure.
        if unsafe { nix::libc::fstatfs(file.as_raw_fd(), filesystem.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fstatfs returned success and initialized the structure.
        let kind = unsafe { filesystem.assume_init() }.f_type as u64;
        if !matches!(kind, 0x0102_1994 | 0x8584_58f6) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "systemd profile credential is not on a volatile filesystem",
            ));
        }
    }
    let mut file = file;
    let mut key = Zeroizing::new([0; 32]);
    file.read_exact(key.as_mut())?;
    Ok(key)
}

struct UnlockSocket(PathBuf);

impl Drop for UnlockSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) async fn submit(directory: &Path, from_stdin: bool) -> io::Result<()> {
    let path = profile_directory(directory)?.join(UNLOCK_SOCKET);
    check_socket(&path)?;
    let mut stream = UnixStream::connect(path).await?;
    check_owner(&stream)?;
    let key = input_key(from_stdin)?;
    timeout(EXCHANGE_TIMEOUT, async {
        stream.write_all(key.as_ref()).await?;
        let mut response = [0];
        stream.read_exact(&mut response).await?;
        if response == [1] {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "profile unlock key was rejected",
            ))
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "daemon unlock timed out"))?
}

pub(super) async fn waiting(directory: &Path) -> bool {
    let Ok(directory) = profile_directory(directory) else {
        return false;
    };
    let socket = directory.join(UNLOCK_SOCKET);
    check_socket(&socket).is_ok()
        && UnixStream::connect(socket)
            .await
            .is_ok_and(|stream| check_owner(&stream).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlock_input_requires_an_exact_nonzero_binary_key() {
        let encoded = hex::encode([0x67; 32]);
        assert_eq!(*read_key(encoded.as_bytes()).unwrap(), [0x67; 32]);
        assert_eq!(
            *read_key(format!("{encoded}\r\n").as_bytes()).unwrap(),
            [0x67; 32]
        );
        assert!(read_key("short".as_bytes()).is_err());
        assert!(read_key("0".repeat(64).as_bytes()).is_err());
        assert!(read_key(format!("{encoded}0").as_bytes()).is_err());
    }
}
