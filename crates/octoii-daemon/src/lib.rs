//! Octoii microkernel daemon speaking unified `octoii/v1`.

pub mod fs_read;
pub mod grep;
pub mod kernel;
pub mod pipe;
pub mod pty;
pub mod runtime;
pub mod server;
pub mod store;
pub mod transport;
pub mod tunnel;

pub use pty::run_term_holder_entry;
pub use server::Daemon;
