//! Octoii product state, agent execution, and provider contracts.

pub mod block;
pub mod browser;
mod canonical;
pub mod declarations;
pub mod driver;
pub mod entry;
pub mod gate;
mod host_contact;
mod ids;
pub mod kernel;
pub mod memory;
pub mod preferences;
pub mod proc;
mod remote;
pub mod schedule;
pub mod secrets;
pub mod session;
pub mod terminal;
pub mod verify;

pub use block::*;
pub use driver::*;
pub use entry::*;
pub use gate::*;
pub use host_contact::{EndpointCandidate, HostContact, HostContactError, HostProfile};
pub use ids::{HostId, ProcId, SessionId, WorkspaceId};
pub use kernel::*;
pub use proc::*;
pub use session::*;
pub use terminal::*;

pub use preferences::{Preferences, SecurityPreferences};
