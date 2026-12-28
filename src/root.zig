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
    _ = @import("storage.zig");
}

const thread = @import("thread.zig");
pub const Thread = thread.Thread;
pub const ThreadOptions = thread.Options;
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

pub const State = @import("storage.zig").State;
pub const Commit = @import("storage.zig").Commit;
pub const Load = @import("storage.zig").Load;
pub const Loaded = @import("storage.zig").Loaded;
pub const DiskStore = @import("native/store.zig").DiskStore;
pub const Store = @import("storage.zig").Store;
pub const CommitReceipt = @import("storage.zig").Receipt;
pub const CommitFailure = @import("storage.zig").Failure;
pub const Snapshot = @import("storage.zig").Snapshot;
