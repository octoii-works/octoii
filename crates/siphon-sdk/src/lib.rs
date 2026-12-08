//! Portable volume contracts and safe bindings for the native Siphon engine.

pub mod error;
pub mod volume;

#[cfg(unix)]
pub mod native;

pub use error::{FenceState, IntegrityKind, PreconditionKind, StoreError, UnsupportedOperation};
#[cfg(unix)]
pub use native::{
    AuthenticatedHubTransport, Engine, Error, NativeReadSnapshot, NativeSiphon, NativeVolumeStore,
    VolumeReadAccess,
};
