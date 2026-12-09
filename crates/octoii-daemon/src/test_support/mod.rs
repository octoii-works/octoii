//! Native fixture support and cross-service daemon regressions.

#[cfg(feature = "harnesses")]
mod approval;
#[cfg(feature = "harnesses")]
mod exec;
pub(crate) mod hub;
mod peer_exec;
mod remote_terminal;
pub(crate) mod runtime_regressions;
