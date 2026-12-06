//! Octoii product state, agent execution, and provider contracts.

pub mod approval;
pub mod block;
pub mod declarations;
pub mod driver;
pub mod entry;
pub mod gate;
mod host_contact;
pub mod kernel;
pub mod llm;
pub mod peer;
mod remote;
pub mod secrets;
pub mod syscall;
pub mod verify;

pub use approval::*;
pub use block::*;
pub use driver::*;
pub use entry::*;
pub use gate::*;
pub use host_contact::{EndpointCandidate, HostContact, HostContactError, HostProfile};
pub use kernel::*;
pub use syscall::*;
