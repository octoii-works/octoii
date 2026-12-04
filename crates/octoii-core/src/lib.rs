//! Octoii product state, agent execution, and provider contracts.

pub mod advisory;
pub mod agent;
pub mod catalog;
pub mod compaction;
pub mod declarations;
pub mod driver;
pub mod extension;
pub mod handoff;
pub mod harness;
pub mod index;
pub mod llm;
pub mod memory;
pub mod permissions;
pub mod proc_kernel;
pub mod routing;
pub mod schema;
pub mod secrets;
pub mod stream;
pub mod verify;
pub mod view;

#[cfg(test)]
mod sim;
