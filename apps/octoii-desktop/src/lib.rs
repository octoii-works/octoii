//! The macOS desktop and its Octara development runner entry.

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
pub use macos::{run, startup};

#[cfg(all(test, target_os = "macos"))]
mod ui_tests;
