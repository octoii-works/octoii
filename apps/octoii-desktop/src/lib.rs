//! The macOS desktop and its Octara development runner entry.

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
pub use macos::{gpu_passes::register as register_native_gpu_passes, run, startup};

#[cfg(all(test, target_os = "macos"))]
mod ui_tests;
