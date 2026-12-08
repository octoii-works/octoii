//! Native fixture support and cross-service daemon regressions.

#[cfg(feature = "harnesses")]
mod approval;
#[cfg(feature = "harnesses")]
mod exec;
pub(crate) mod hub;
mod peer_exec;
mod remote_terminal;
mod runtime_regressions;
