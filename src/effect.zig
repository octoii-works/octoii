//! Host actions. The kernel never calls the host while stepping.
pub const Effect = union(enum) {
    model: @import("model/stream.zig").Request,
    cancel: @import("ids.zig").Ticket,
};
