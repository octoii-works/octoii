//! Agent-OS volume contracts and single-machine storage.
//!
//! The local and memory implementations share transactional behavior. The
//! production Proc backend uses the native Siphon SDK.

mod local;
mod mem;
mod octoii_store;

pub use local::LocalVolumeStore;
pub use mem::MemVolumeStore;
pub use octoii_store::*;
use siphon_sdk::error;
pub use siphon_sdk::error::{
    FenceState, IntegrityKind, PreconditionKind, StoreError, UnsupportedOperation,
};
pub use siphon_sdk::volume;
pub use volume::*;

#[cfg(unix)]
pub mod native {
    use std::path::Path;
    #[cfg(not(target_os = "ios"))]
    use std::path::PathBuf;

    pub use siphon_sdk::{
        AuthenticatedHubTransport, Engine, NativeReadSnapshot, NativeSiphon, NativeVolumeStore,
        VolumeReadAccess,
    };

    #[cfg(target_os = "ios")]
    pub fn load_pack_library(_executable: &Path) -> Result<NativeSiphon, siphon_sdk::Error> {
        NativeSiphon::load_linked()
    }

    #[cfg(not(target_os = "ios"))]
    pub fn load_pack_library(executable: &Path) -> Result<NativeSiphon, siphon_sdk::Error> {
        let lock = std::env::var_os("OCTOII_SIPHON_LOCK").map_or_else(
            || executable.with_file_name("siphon-sdk.lock"),
            PathBuf::from,
        );
        NativeSiphon::load_locked(&lock)
    }
}
