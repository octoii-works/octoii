use std::{io, path::Path};

use octoii_runtime::profile::CredentialKey;

#[cfg(target_os = "macos")]
pub(crate) use octoii_runtime::profile::keychain::OsCredentialStore;
#[cfg(target_os = "linux")]
pub(crate) use octoii_runtime::profile::linux::OsCredentialStore;

pub(crate) fn load_host(directory: &Path) -> io::Result<[u8; 32]> {
    #[cfg(target_os = "macos")]
    let credentials = OsCredentialStore::selected();
    #[cfg(target_os = "linux")]
    let credentials = OsCredentialStore::rpc_only();
    CredentialKey::host(directory).load_32(&credentials)
}
