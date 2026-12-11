//! Octoii Userland System Services (RFC-0004).
//!
//! Pure services built strictly above core primitives and `octoii-client` (`octoii/v1`),
//! with zero dependency on `octoii-daemon` internals:
//! - [`mcp`]: Managed MCP Tool Registry, BLAKE3 Rug-Pull fingerprinting, 3-state policy & circuit breaker
//! - [`mcp_transport`]: Real Stdio (`ProcIo::Pipe`) and Streamable HTTP (`vault.proxy`) MCP JSON-RPC 2.0 invokers
//! - [`codemode`]: Deterministic QuickJS-ng (`octoii-script`) `CodeMode` durable replay sandbox & 2-tool facade
//! - [`home`]: `~/.octoii/home/` pure-text loader, `local.jsonc` overlay & plaintext secret scanner
//! - [`schedule`]: Durable interval/event trigger guardrails (pressure deferral, overlap, circuit breaker, quiet hours)
//! - [`runner`]: Live userland service coordinator driving `ScheduleEngine` and `home` hot-reload over `octoii/v1`

#![forbid(unsafe_code)]

#[cfg(feature = "codemode")]
pub mod codemode;
pub mod home;
#[cfg(feature = "codemode")]
pub mod mcp;
#[cfg(feature = "codemode")]
pub mod mcp_transport;
#[cfg(feature = "codemode")]
pub mod runner;
pub mod schedule;
