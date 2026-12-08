//! Ownership and restart cleanup for Chromium's private profile directories.

use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use nix::{
    fcntl::{Flock, FlockArg},
    libc,
    unistd::geteuid,
};

use crate::state::files;

const PREFIX: &str = "profile-";
const SUFFIX_LEN: usize = 12;
const LEASE: &str = ".octoii-lease";
const CRASH_GRACE: Duration = Duration::from_secs(30);

pub(super) struct ProfileLease {
    profile: tempfile::TempDir,
    lease: Flock<File>,
}

impl ProfileLease {
    pub(super) fn create() -> io::Result<Self> {
        let root = root();
        files::private_directory(&root)?;
        Self::create_in(&root)
    }

    fn create_in(root: &Path) -> io::Result<Self> {
        let profile = tempfile::Builder::new()
            .prefix(PREFIX)
            .rand_bytes(SUFFIX_LEN)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(profile.path().join(LEASE))?;
        let lease = Flock::lock(lease, FlockArg::LockExclusiveNonblock)
            .map_err(|(_, errno)| io::Error::from_raw_os_error(errno as i32))?;
        Ok(Self { profile, lease })
    }

    pub(super) fn path(&self) -> &Path {
        self.profile.path()
    }

    pub(super) fn note_child(&mut self, pid: u32) -> io::Result<()> {
        if pid <= 1 || pid > i32::MAX as u32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Chromium child ID",
            ));
        }
        writeln!(&mut self.lease, "{pid}")?;
        self.lease.sync_data()
    }
}

fn root() -> PathBuf {
    std::env::temp_dir().join(format!("octoii-chromium-{}", geteuid().as_raw()))
}

pub(super) fn prune_stale(now_ms: u64) -> io::Result<()> {
    prune(&root(), CRASH_GRACE, Duration::from_millis(now_ms))
}

fn owned_private(metadata: &Metadata) -> bool {
    metadata.uid() == geteuid().as_raw() && metadata.mode() & 0o077 == 0
}

fn profile_name(name: &str) -> bool {
    name.strip_prefix(PREFIX).is_some_and(|suffix| {
        suffix.len() == SUFFIX_LEN && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn prune(root: &Path, grace: Duration, now: Duration) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() || !owned_private(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted Chromium profile directory",
        ));
    }
    for item in fs::read_dir(root)? {
        let item = item?;
        if !item.file_name().to_str().is_some_and(profile_name) {
            continue;
        }
        let path = item.path();
        let Ok(profile) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !profile.is_dir() || !owned_private(&profile) {
            continue;
        }
        let Ok(lease) = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path.join(LEASE))
        else {
            continue;
        };
        let meta = lease.metadata()?;
        if !meta.is_file()
            || !owned_private(&meta)
            || meta.nlink() != 1
            || !meta
                .modified()
                .ok()
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .and_then(|modified| now.checked_sub(modified))
                .is_some_and(|age| age >= grace)
        {
            continue;
        }
        let Ok(mut lock) = Flock::lock(lease, FlockArg::LockExclusiveNonblock) else {
            continue;
        };
        let mut owner = String::new();
        (&mut *lock).take(16).read_to_string(&mut owner)?;
        if !owner.is_empty() {
            let Ok(pid) = owner.trim().parse::<i32>() else {
                continue;
            };
            if pid <= 1 || process_may_exist(pid) {
                continue;
            }
        }
        if fs::symlink_metadata(&path)
            .is_ok_and(|current| current.dev() == profile.dev() && current.ino() == profile.ino())
        {
            fs::remove_dir_all(&path)?;
        }
    }
    Ok(())
}

fn process_may_exist(pid: i32) -> bool {
    // SAFETY: Signal zero only asks the kernel whether this PID exists.
    let probe = unsafe { libc::kill(pid, 0) };
    probe == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stale_unlocked_owned_browser_profiles_are_cleaned() {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let active = ProfileLease::create_in(root.path()).unwrap();
        assert!(owned_private(&fs::symlink_metadata(active.path()).unwrap()));
        let mut running = ProfileLease::create_in(root.path()).unwrap();
        running.note_child(std::process::id()).unwrap();
        let ProfileLease { profile, lease } = running;
        let running = profile.keep();
        drop(lease);
        let stale = ProfileLease::create_in(root.path()).unwrap();
        let ProfileLease { profile, lease } = stale;
        let stale = profile.keep();
        drop(lease);
        let unrelated = root.path().join("Default");
        fs::create_dir(&unrelated).unwrap();
        let now = Duration::from_millis(octoii_runtime::HostClock::new().now_ms())
            + Duration::from_secs(1);
        prune(root.path(), Duration::ZERO, now).unwrap();
        assert!(active.path().is_dir());
        assert!(running.is_dir());
        assert!(unrelated.is_dir());
        assert!(!stale.exists());
    }
}
