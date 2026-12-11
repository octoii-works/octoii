//! Octoii Zig 0.17.1 root library module.

const std = @import("std");
pub const vt = @import("ghostty-vt");
pub const tunnel = @import("tunnel/tunnel.zig");
pub const cbor = @import("cbor/cbor.zig");
pub const core = @import("core/root.zig");
pub const osc = @import("osc/root.zig");
pub const stream = @import("stream/root.zig");
pub const layout = @import("layout/root.zig");
pub const protocol = @import("protocol/root.zig");
pub const storage = @import("storage/root.zig");
pub const sandbox = @import("sandbox/root.zig");
pub const vault_proxy = @import("vault_proxy/root.zig");
pub const daemon = @import("daemon/root.zig");
pub const client = @import("client/root.zig");
pub const cli = @import("cli/root.zig");
pub const services = @import("services/root.zig");
pub const ffi = @import("ffi/root.zig");

comptime {
    ffi.exportAll();
}

pub const version = "0.1.0";

/// Example Zig 0.17.1 custom formatter (`{f}`) for smoke verification of AGENTS.md.
pub const Tag = enum(u8) {
    core = 1,
    daemon = 2,

    pub fn format(self: Tag, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.print("tag:{s}({d})", .{ @tagName(self), @backingInt(self) });
    }
};

test "zig 0.17.1 AGENTS.md idioms compile and leak-check cleanly" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    // 1. @splat, @backingInt / @fromBackingInt, custom {f} formatter
    var zeroed: [32]u8 = @splat(0);
    std.crypto.secureZero(u8, &zeroed);
    const tag: Tag = @fromBackingInt(2);
    try std.testing.expectEqual(@as(u8, 2), @backingInt(tag));

    var fmt_buf: [64]u8 = undefined;
    const formatted = try std.fmt.bufPrint(&fmt_buf, "{f}", .{tag});
    try std.testing.expectEqualStrings("tag:daemon(2)", formatted);

    // 2. Unmanaged std.ArrayList & std.array_hash_map.Auto
    var list: std.ArrayList(u8) = .empty;
    defer list.deinit(gpa);
    try list.appendSlice(gpa, "octoii");
    try std.testing.expectEqualStrings("octoii", list.items);

    var map: std.array_hash_map.Auto(u64, u32) = .empty;
    defer map.deinit(gpa);
    try map.put(gpa, 7, 42);
    try std.testing.expectEqual(@as(?u32, 42), map.get(7));

    // 3. std.Io.Writer.Allocating & std.Io.Reader.fixed
    var aw: std.Io.Writer.Allocating = .init(gpa);
    defer aw.deinit();
    try aw.writer.writeAll("hello-io");
    var r: std.Io.Reader = .fixed(aw.written());
    var out: [8]u8 = undefined;
    try r.readSliceAll(&out);
    try std.testing.expectEqualStrings("hello-io", &out);

    // 4. std.crypto built-ins: Ed25519 + Blake3 + HmacSha256 + timing_safe
    const kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const sig = try kp.sign("octoii-v1", null);
    try sig.verify("octoii-v1", kp.public_key);

    var digest: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash("octoii-v1", &digest, .{});
    try std.testing.expect(std.crypto.timing_safe.eql([32]u8, digest, digest));

    var mac: [32]u8 = undefined;
    std.crypto.auth.hmac.sha2.HmacSha256.create(&mac, "msg", "secret");
    try std.testing.expect(std.crypto.timing_safe.eql([32]u8, mac, mac));

    // 5. std.Io.Clock
    const now = std.Io.Clock.real.now(io);
    try std.testing.expect(now.nanoseconds > 0);
}

test "zig 0.17.1 built-in fuzzing smoke check with std.testing.Smith" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            var buf: [128]u8 = undefined;
            const n = smith.slice(&buf);
            var digest: [32]u8 = undefined;
            std.crypto.hash.Blake3.hash(buf[0..n], &digest, .{});
            try std.testing.expectEqual(@as(usize, 32), digest.len);
        }
    }.testOne, .{});
}

test "ghostty-vt 1.0.2 native Zig module renders VT stream with zero leaks" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var term: vt.Terminal = try .init(io, gpa, .{
        .cols = 80,
        .rows = 24,
    });
    defer term.deinit(gpa);

    var vt_stream = term.vtStream();
    defer vt_stream.deinit();

    vt_stream.nextSlice("hello \x1b[32moctoii-zig\x1b[0m!");

    const plain = try term.plainString(gpa);
    defer gpa.free(plain);

    try std.testing.expect(std.mem.indexOf(u8, plain, "hello octoii-zig!") != null);
}

test "official C lz4 v1.10.0 compiles and round-trips via TranslateC" {
    const lz4 = @import("lz4_c");
    const input = "octoii-lz4-smoke-octoii-lz4-smoke-octoii-lz4-smoke-octoii-lz4-smoke";
    var compressed: [256]u8 = undefined;
    const c_len = lz4.LZ4_compress_default(
        input.ptr,
        &compressed,
        @intCast(input.len),
        @intCast(compressed.len),
    );
    try std.testing.expect(c_len > 0 and c_len < @as(c_int, @intCast(input.len)));

    var restored: [input.len]u8 = undefined;
    const d_len = lz4.LZ4_decompress_safe(
        &compressed,
        &restored,
        c_len,
        @intCast(restored.len),
    );
    try std.testing.expectEqual(@as(c_int, @intCast(input.len)), d_len);
    try std.testing.expectEqualStrings(input, &restored);
}

test "official C quickjs-ng v0.18.0 compiles, evaluates JS with memory/interrupt limits, and frees cleanly" {
    const qjs = @import("quickjs_c");
    const rt = qjs.JS_NewRuntime() orelse return error.OutOfMemory;
    defer qjs.JS_FreeRuntime(rt);
    qjs.JS_SetMemoryLimit(rt, 8 * 1024 * 1024);
    qjs.JS_SetMaxStackSize(rt, 256 * 1024);

    const ctx = qjs.JS_NewContext(rt) orelse return error.OutOfMemory;
    defer qjs.JS_FreeContext(ctx);

    const script = "const arr = [1, 2, 3, 4]; arr.reduce((a, b) => a + b, 32);";
    const val = qjs.JS_Eval(ctx, script.ptr, script.len, "<smoke>", qjs.JS_EVAL_TYPE_GLOBAL);
    defer qjs.JS_FreeValue(ctx, val);

    try std.testing.expect(!qjs.JS_IsException(val));
    var out: i32 = 0;
    try std.testing.expectEqual(@as(c_int, 0), qjs.JS_ToInt32(ctx, &out, val));
    try std.testing.expectEqual(@as(i32, 42), out);
}

test "libsiphon C ABI and include/octoii.h translate cleanly via b.addTranslateC" {
    const siphon = @import("siphon_c");
    const octoii_c = @import("octoii_c");
    try std.testing.expect(siphon.siphon_abi_version() >= 1);
    try std.testing.expect(siphon.siphon_capabilities() != 0);
    try std.testing.expectEqual(@as(u32, 1), octoii_c.OCTOII_ABI_VERSION);
}

test {
    std.testing.refAllDecls(@This());
}
