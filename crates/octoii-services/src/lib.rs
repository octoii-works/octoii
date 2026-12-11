//! Octoii Userland System Services (RFC-0004).
//!
//! Pure services built strictly above core primitives with zero dependency
//! on `octoii-daemon` internals:
//! - [`mcp`]: Managed MCP Tool Registry, BLAKE3 Rug-Pull fingerprinting, 3-state policy & circuit breaker
//! - [`codemode`]: Deterministic QuickJS-ng (`octoii-script`) `CodeMode` durable replay sandbox & 2-tool facade
//! - [`home`]: `~/.octoii/home/` pure-text loader, `local.jsonc` overlay & plaintext secret scanner
//! - [`schedule`]: Durable interval/event trigger guardrails (pressure deferral, overlap, circuit breaker, quiet hours)

#![forbid(unsafe_code)]

pub mod codemode;
pub mod home;
pub mod mcp;
pub mod schedule;
