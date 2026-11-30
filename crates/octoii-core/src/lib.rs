//! Octoii product state, agent execution, and provider contracts.

pub mod agent;
pub mod catalog;
pub mod compaction;
pub mod declarations;
pub mod extension;
pub mod index;
pub mod llm;
pub mod memory;
pub mod permissions;
pub mod routing;
pub mod schema;
pub mod secrets;
pub mod stream;
pub mod view;

#[cfg(test)]
mod sim;
