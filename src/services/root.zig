//! Octoii Phase 4B system services & zero-SDK extensibility layer (RFC-0004):
//! - `home`: JSONC stripping, `local.jsonc` overlay, plaintext secret scanner,
//!   frozen symlink-safe `MEMORY.md` index, and `skills/` / `memory/` discovery
//! - `schedule`: Deterministic interval & event `ScheduleEngine` state machine
//! - `mcp`: Managed MCP registry with BLAKE3 Rug-Pull schema fingerprinting,
//!   `StdioMcpClient` (`daemon.PipeProc`), `HttpMcpClient` (`vault_proxy.VaultProxy`),
//!   and `searchTools`
//! - `codemode`: QuickJS-ng (`quickjs_c`) deterministic bounded sandbox & Durable journal

const std = @import("std");

pub const home = @import("home.zig");
pub const schedule = @import("schedule.zig");
pub const mcp = @import("mcp.zig");
pub const codemode = @import("codemode.zig");
pub const runner = @import("runner.zig");

// Top-level convenience re-exports
pub const SecretLeakKind = home.SecretLeakKind;
pub const SecretLeakFinding = home.SecretLeakFinding;
pub const LoadedConfig = home.LoadedConfig;
pub const MemoryIndex = home.MemoryIndex;

pub const OverlapPolicy = schedule.OverlapPolicy;
pub const NotifyPolicy = schedule.NotifyPolicy;
pub const TriggerKind = schedule.TriggerKind;
pub const QuietHours = schedule.QuietHours;
pub const TriggerAction = schedule.TriggerAction;
pub const TriggerSpec = schedule.TriggerSpec;
pub const TriggerRunRecord = schedule.TriggerRunRecord;
pub const TriggerDecision = schedule.TriggerDecision;
pub const NotificationAction = schedule.NotificationAction;
pub const ScheduleEngine = schedule.ScheduleEngine;

pub const ToolPolicy = mcp.ToolPolicy;
pub const McpToolSchema = mcp.McpToolSchema;
pub const McpServerSpec = mcp.McpServerSpec;
pub const McpToolCallResult = mcp.McpToolCallResult;
pub const ToolSearchMatch = mcp.ToolSearchMatch;
pub const McpRegistry = mcp.McpRegistry;
pub const StdioMcpClient = mcp.StdioMcpClient;
pub const HttpMcpClient = mcp.HttpMcpClient;

pub const CodeModeConfig = codemode.CodeModeConfig;
pub const ToolExecutor = codemode.ToolExecutor;
pub const ArtifactOffloader = codemode.ArtifactOffloader;
pub const CodeModeJournal = codemode.CodeModeJournal;
pub const ExecutionOutcome = codemode.ExecutionOutcome;

pub const RunnerAction = runner.RunnerAction;
pub const InitialTrigger = runner.InitialTrigger;
pub const RunnerConfig = runner.RunnerConfig;
pub const ServiceRunner = runner.ServiceRunner;

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(home);
    std.testing.refAllDecls(schedule);
    std.testing.refAllDecls(mcp);
    std.testing.refAllDecls(codemode);
    std.testing.refAllDecls(runner);
}
