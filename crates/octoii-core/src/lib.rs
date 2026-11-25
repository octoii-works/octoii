//! Octoii product state, agent execution, and provider contracts.

pub mod agent;
pub mod catalog;
pub mod declarations;
pub mod index;
pub mod llm;
pub mod memory;
pub mod routing;
pub mod schema;
pub mod stream;
pub mod view;

#[cfg(test)]
mod sim;
