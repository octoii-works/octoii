//! Portable volume contracts and safe bindings for the native Siphon engine.

pub mod error;
pub mod volume;

#[cfg(unix)]
mod native;

pub use error::*;
#[cfg(unix)]
pub use native::*;
