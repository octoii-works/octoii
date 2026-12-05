//! Local credential custody for the Agent-OS host and its authenticated clients.
pub const IDENTITY_FILE: &str = "identity";
pub const AUTHORITY_FILE: &str = "authority";

mod keys;
pub use keys::{
    ProfileRootStore, install_profile_root_store, persist_profile_key, read_profile_key,
};
#[cfg(unix)]
pub(crate) use keys::{load_host_secret, persist_host_secret};
