//! Resident Agent-OS process and display server.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod bootstrap;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod error;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod exec;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod exec_peer;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod exec_protocol;
#[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
mod harness;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod host_publication;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod hub;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod ipc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod manager;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod peer_pairing;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod platform;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod release;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod rpc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod service;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod state;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use manager::drivers::run_term_holder_entry;
pub use octoii_runtime::{Error, LocalProfile, Result};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use service::Daemon;

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod test_profile {
    use std::{io, path::Path, sync::Arc};

    use octoii_runtime::profile::{CredentialKey, MemoryCredentialStore};

    use crate::LocalProfile;

    pub(crate) async fn init(directory: &Path) -> io::Result<LocalProfile> {
        LocalProfile::init(directory, Arc::new(MemoryCredentialStore::default())).await
    }

    pub(crate) fn load_host(profile: &LocalProfile) -> io::Result<[u8; 32]> {
        CredentialKey::host(profile.directory()).load_32(profile.credential_store().as_ref())
    }
}
