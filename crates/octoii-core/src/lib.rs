//! Octoii product state, agent execution, and provider contracts.

mod canonical;
pub mod declarations;
pub mod driver;
pub mod entry;
pub mod gate;
mod host_contact;
mod ids;
pub mod kernel;
pub mod mailbox;
pub mod preferences;
pub mod proc;
mod remote;
pub mod ring0;
pub mod schedule;
pub mod secrets;
pub mod session;
pub mod terminal;
pub mod verify;

pub use driver::*;
pub use entry::*;
pub use gate::*;
pub use host_contact::{EndpointCandidate, HostContact, HostContactError, HostProfile};
pub use ids::{HostId, ProcId, SessionId, WorkspaceId};
pub use kernel::*;
pub use mailbox::*;
pub use proc::*;
pub use session::*;
pub use terminal::*;

pub use preferences::{Preferences, SecurityPreferences};
