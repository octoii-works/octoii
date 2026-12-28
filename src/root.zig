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
    _ = thread;
}

const thread = @import("thread.zig");
pub const Thread = thread.Thread;
pub const ThreadStatus = thread.ThreadStatus;
pub const Prompt = thread.Prompt;
pub const Input = thread.Input;
pub const Output = thread.Output;
pub const Event = @import("event.zig").Event;
pub const Effect = @import("effect.zig").Effect;
pub const Receipt = @import("event.zig").Receipt;
pub const InputError = @import("event.zig").InputError;
pub const ModelEvent = @import("model/stream.zig").ModelEvent;
pub const ModelRequest = @import("model/stream.zig").Request;
pub const Entry = @import("storage.zig").Entry;
pub const Position = @import("storage.zig").Position;
pub const TurnStatus = @import("storage.zig").TurnStatus;
