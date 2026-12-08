use std::{
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use octoii_core::secrets::Redacted;

use super::{AUTHORITY_FILE, IDENTITY_FILE};

/// A credential slot in a local profile. Names are single file components.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CredentialKey<'a> {
    directory: &'a Path,
    name: &'a str,
}

impl<'a> CredentialKey<'a> {
    pub fn named(directory: &'a Path, name: &'a str) -> io::Result<Self> {
        if name.is_empty()
            || matches!(name, "." | "..")
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid credential name",
            ));
        }
        Ok(Self { directory, name })
    }

    pub fn identity(directory: &'a Path) -> Self {
        Self {
            directory,
            name: IDENTITY_FILE,
        }
    }

    pub fn authority(directory: &'a Path) -> Self {
        Self {
            directory,
            name: AUTHORITY_FILE,
        }
    }

    pub fn host(directory: &'a Path) -> Self {
        Self {
            directory,
            name: "proc-host.v1",
        }
    }

    pub fn path(self) -> PathBuf {
        self.directory.join(self.name)
    }

    pub fn directory(self) -> &'a Path {
        self.directory
    }

    #[cfg(all(target_os = "macos", feature = "os-keychain"))]
    pub(crate) fn is_identity(self) -> bool {
        self.name == IDENTITY_FILE
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn is_host(self) -> bool {
        self == Self::host(self.directory)
    }

    pub fn load_32(self, credentials: &dyn CredentialStore) -> io::Result<[u8; 32]> {
        credentials
            .load(self)?
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "credential is missing"))?
            .with(|secret| {
                secret.as_slice().try_into().map_err(|_| {
                    io::Error::new(ErrorKind::InvalidData, "invalid Agent-OS credential length")
                })
            })
    }
}

/// Custody for one or more local profiles. Stores publish a slot once, even
/// when two callers initialize it concurrently. Load returns the winner.
pub trait CredentialStore: Send + Sync {
    fn load(&self, key: CredentialKey<'_>) -> io::Result<Option<Redacted<Vec<u8>>>>;
    fn store(&self, key: CredentialKey<'_>, secret: &Redacted<Vec<u8>>) -> io::Result<()>;
    fn delete(&self, key: CredentialKey<'_>) -> io::Result<()>;
}

#[cfg(any(test, feature = "test-support"))]
mod memory;
#[cfg(any(test, feature = "test-support"))]
pub use memory::MemoryCredentialStore;
