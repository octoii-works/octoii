//! Window session state and the authenticated resident command channel.

mod state;
pub use state::{MountedPane, SessionState};

#[cfg(unix)]
mod connection;
#[cfg(unix)]
pub use connection::{
    CaptureFuture, CaptureSource, CapturedFrame, DisplayEffects, SessionHost, WindowAccess,
};
