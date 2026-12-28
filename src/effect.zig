//! Host actions. The kernel never calls the host while stepping.
pub const Effect = union(enum) {
    load: @import("storage.zig").Load,
    commit: @import("storage.zig").Commit,
    model: @import("model/stream.zig").Request,
    cancel: @import("ids.zig").Ticket,
};
