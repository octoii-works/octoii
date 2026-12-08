//! Host-private execution state.

use std::path::PathBuf;

use octoii_core::ProcInstance;
use serde::{Deserialize, Serialize};

/// The local process identity in the execution host's private index.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct LocalProcState {
    pub instance: ProcInstance,
    pub pid: u32,
    pub start_time: u64,
    pub holder_gen: u64,
    pub holder_socket_path: PathBuf,
    pub terminal_id: u64,
}
