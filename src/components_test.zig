//! Portable components tested independently of the kernel's public surface.
test {
    _ = @import("env/image.zig");
    _ = @import("env/exif.zig");
    _ = @import("tools/pattern.zig");
}
