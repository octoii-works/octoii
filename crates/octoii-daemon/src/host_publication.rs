//! Host name and workspace grant limit installed during first provisioning.

use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use octoii_core::{AccessMode, HostProfile};
use serde::{Deserialize, Serialize};

const FILE: &str = "host-publication.json";
const MAX_BYTES: u64 = 512;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostPublication {
    pub(crate) name: Option<String>,
    pub(crate) ceiling: Option<AccessMode>,
}

impl HostPublication {
    pub(crate) fn validate(&self) -> io::Result<()> {
        if self
            .name
            .as_deref()
            .is_some_and(|name| !HostProfile::valid_name(name))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Host name must be 1–63 ASCII letters, digits, hyphens or underscores and start with a letter or digit",
            ));
        }
        Ok(())
    }

    pub(crate) fn load(directory: &Path) -> io::Result<Self> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(directory.join(FILE))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != nix::unistd::geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Host publication must be a private file owned by the daemon user",
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Host publication exceeds its size limit",
            ));
        }
        let publication: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        publication.validate()?;
        Ok(publication)
    }

    /// Consume publication fields from the private bootstrap input before the unlock key.
    #[cfg(any(target_os = "linux", test))]
    pub fn read_bootstrap(input: impl io::BufRead) -> io::Result<Self> {
        use std::io::BufRead;

        let mut bytes = Vec::new();
        input.take(MAX_BYTES + 1).read_until(b'\n', &mut bytes)?;
        if bytes.pop() != Some(b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected one bounded Host publication line",
            ));
        }
        let publication: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        publication.validate()?;
        Ok(publication)
    }

    /// Publish approved settings for a fresh profile without replacing an existing record.
    #[cfg(any(target_os = "linux", test))]
    pub fn install(&self, directory: &Path) -> io::Result<()> {
        use octoii_runtime::profile::{AUTHORITY_FILE, IDENTITY_FILE};
        use std::{
            fs::{self, File},
            io::Write,
            os::unix::fs::DirBuilderExt,
        };

        if *self == Self::default() {
            return Ok(());
        }
        self.validate()?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir()
            || metadata.uid() != nix::unistd::geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Host publication requires a private profile directory",
            ));
        }
        for name in [IDENTITY_FILE, AUTHORITY_FILE] {
            match fs::symlink_metadata(directory.join(name)) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "Host publication requires a fresh profile",
                    ));
                }
            }
        }
        let mut stage = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut stage, self).map_err(io::Error::other)?;
        stage.flush()?;
        stage.as_file().sync_all()?;
        stage
            .persist_noclobber(directory.join(FILE))
            .map_err(|error| error.error)?;
        File::open(directory)?.sync_all()
    }

    pub(crate) fn apply(&self, profile: &mut HostProfile) {
        if let Some(name) = &self.name {
            profile.name.clone_from(name);
        }
        if let Some(ceiling) = self.ceiling {
            profile.ceiling = ceiling;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn publication_requires_a_bounded_private_file_and_valid_name() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE);
        assert_eq!(
            HostPublication::load(directory.path()).unwrap(),
            HostPublication::default()
        );
        fs::write(&path, br#"{"name":"vps-tokyo","ceiling":"Auto"}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            HostPublication::load(directory.path()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let publication = HostPublication::load(directory.path()).unwrap();
        assert_eq!(publication.name.as_deref(), Some("vps-tokyo"));
        assert_eq!(publication.ceiling, Some(AccessMode::Auto));

        fs::write(&path, br#"{"name":"hello\nworld"}"#).unwrap();
        assert!(HostPublication::load(directory.path()).is_err());
        fs::write(&path, [b' '; 513]).unwrap();
        assert!(HostPublication::load(directory.path()).is_err());
    }

    #[test]
    fn bootstrap_reads_only_the_publication_line_and_writes_it_once() {
        let mut payload =
            b"{\"name\":\"vps-tokyo\",\"ceiling\":\"Auto\"}\nkey fixture\n".as_slice();
        let publication = HostPublication::read_bootstrap(&mut payload).unwrap();
        assert_eq!(payload, b"key fixture\n");
        let scratch = tempfile::tempdir().unwrap();
        let profile = scratch.path().join("new-profile");
        publication.install(&profile).unwrap();
        assert_eq!(HostPublication::load(&profile).unwrap(), publication);
        assert_eq!(
            publication.install(&profile).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        fs::remove_file(profile.join(FILE)).unwrap();
        fs::write(
            profile.join(octoii_runtime::profile::IDENTITY_FILE),
            b"existing",
        )
        .unwrap();
        assert_eq!(
            publication.install(&profile).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(!profile.join(FILE).exists());
    }
}
