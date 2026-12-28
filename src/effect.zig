//! Host actions. The kernel never calls the host while stepping.
pub const Effect = union(enum) {
    load: @import("storage.zig").Load,
    commit: @import("storage.zig").Commit,
    tool: @import("tools.zig").Invocation,
    hook: @import("tools.zig").Hook,
    model: @import("model/stream.zig").Request,
    timer: struct { ticket: @import("ids.zig").Ticket, due_ms: u64 },
    cancel: @import("ids.zig").Ticket,
};
