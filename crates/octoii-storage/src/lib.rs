//! Agent-OS volume contracts backed by the native Siphon SDK.

pub mod codec;
pub mod grant;
pub mod keys;
mod home_file;
#[cfg(any(test, feature = "test-support"))]
mod mem;
mod octoii_store;

pub use home_file::{HomeFileRecord, MAX_HOME_FILE_BYTES};

#[cfg(any(test, feature = "test-support"))]
pub use mem::MemVolumeStore;
pub use octoii_store::*;
use siphon_sdk::error;
pub use siphon_sdk::error::{
    FenceState, IntegrityKind, PreconditionKind, StoreError, UnsupportedOperation,
};
pub use siphon_sdk::volume;
pub use volume::*;

#[cfg(all(any(unix, windows), feature = "native"))]
pub mod native {
    use std::path::Path;

    pub use siphon_sdk::{
        AuthenticatedHubTransport, Engine, NativeReadSnapshot, NativeSiphon, NativeVolumeStore,
        VolumeReadAccess,
    };

    pub fn load_pack_library(executable: &Path) -> Result<NativeSiphon, siphon_sdk::Error> {
        NativeSiphon::load_packaged(executable)
    }
}
