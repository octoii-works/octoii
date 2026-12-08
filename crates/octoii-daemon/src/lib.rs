//! Resident Agent-OS execution and control server.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod automation;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod bootstrap;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod config;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod error;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod exec;
#[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
mod harness;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod host_publication;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod hub;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod ipc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod kernel_auth;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod mcp;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod peer_mesh;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod platform;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod release;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod rpc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod service;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod store;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod synced_home;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod worktree;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use exec::drivers::run_term_holder_entry;
pub use octoii_runtime::{Error, LocalProfile, Result};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use service::Daemon;

#[cfg(target_os = "macos")]
pub fn host_client_digest(
    kind: octoii_runtime::profile::keychain::ClientKind,
    token: &[u8; 32],
) -> [u8; 32] {
    use octoii_runtime::profile::keychain::ClientKind;
    match kind {
        ClientKind::Cli => blake3::derive_key("octoii/v1/host-client-bearer", token),
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod test_support;

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod test_profile {
    use std::{io, path::Path, sync::Arc};

    use octoii_runtime::profile::{CredentialKey, MemoryCredentialStore};

    use crate::LocalProfile;

    pub(crate) async fn init(directory: &Path) -> io::Result<LocalProfile> {
        let profile =
            LocalProfile::init(directory, Arc::new(MemoryCredentialStore::default())).await?;
        #[cfg(target_os = "macos")]
        {
            use octoii_core::secrets::Redacted;
            use octoii_runtime::profile::keychain::ClientKind;

            let store = profile.credential_store();
            let raw = rand::random::<[u8; 32]>();
            let digest = crate::host_client_digest(ClientKind::Cli, &raw);
            store.store(
                ClientKind::Cli.slot(profile.directory()),
                &Redacted::new(raw.to_vec()),
            )?;
            store.store(
                CredentialKey::host(profile.directory()),
                &Redacted::new(digest.to_vec()),
            )?;
        }
        Ok(profile)
    }

    pub(crate) fn load_host(profile: &LocalProfile) -> io::Result<[u8; 32]> {
        #[cfg(target_os = "macos")]
        let key = octoii_runtime::profile::keychain::ClientKind::Cli.slot(profile.directory());
        #[cfg(target_os = "linux")]
        let key = CredentialKey::host(profile.directory());
        key.load_32(profile.credential_store().as_ref())
    }
}
