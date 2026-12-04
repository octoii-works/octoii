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
    pub use siphon_sdk::{
        Engine, NativeReadSnapshot, NativeSiphon, NativeVolumeStore, VolumeReadAccess,
    };
}
