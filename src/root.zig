//! Public API of the portable Octoii kernel.
const ids = @import("ids.zig");

pub const ThreadId = ids.ThreadId;
pub const EntryId = ids.EntryId;
pub const CallId = ids.CallId;
pub const Ticket = ids.Ticket;
pub const IdSequence = ids.IdSequence;
pub const RequestId = ids.RequestId;

const message = @import("message.zig");
pub const Message = message.Message;
pub const Content = message.Content;
pub const AssistantContent = message.AssistantContent;
pub const ToolCall = message.ToolCall;
pub const ToolStatus = @import("tools.zig").ToolStatus;
pub const ToolDefinition = @import("tools.zig").ToolDefinition;
pub const ModelRef = @import("model.zig").ModelRef;
pub const Usage = @import("model.zig").Usage;

test {
    _ = ids;
    _ = message;
}
