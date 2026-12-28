//! Serializable tool declarations, independent of their host bindings.
const Json = @import("std").json.Value;

pub const ExecutionMode = enum { sequential, parallel };
pub const Replay = enum { safe, unsafe };
pub const ToolStatus = enum { completed, failed, cancelled, interrupted };

pub const ToolDefinition = struct {
    name: []const u8,
    description: []const u8,
    guidelines: []const []const u8 = &.{},
    input_schema: Json,
    output_schema: ?Json = null,
    execution_mode: ExecutionMode = .sequential,
    replay: Replay = .unsafe,
};
