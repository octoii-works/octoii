//! RFC-0002 & RFC-0005: Adaptive LZ4 stream codec over official Cyan4973 C `lz4 v1.10.0`.
//!
//! - Small payloads (`< 512` bytes) are NEVER compressed (zero extra latency).
//! - Payloads `>= 512` bytes use `LZ4_compress_default` ONLY if `[4B LE orig_len | compressed]`
//!   is strictly smaller than the raw input.
//! - Decompression validates the 4-byte LE original length `<= MAX_DECOMPRESSED_BYTES` (2 MiB)
//!   BEFORE allocating to prevent zip-bomb OOM DoS.

const std = @import("std");
const lz4 = @import("lz4_c");

pub const RAW_THRESHOLD_BYTES: usize = 256;
pub const COMPRESS_THRESHOLD_BYTES: usize = 512;
pub const MAX_DECOMPRESSED_BYTES: usize = 2 * 1024 * 1024;
pub const LZ4_HEADER_BYTES: usize = 4;

pub const CodecError = error{
    PayloadTooLarge,
    DecompressedTooLarge,
    InvalidCompressedFrame,
    DecompressionFailed,
    OutOfMemory,
};

pub const WireEncoding = enum(u8) {
    raw = 0,
    lz4 = 1,

    pub fn fromByte(b: u8) ?WireEncoding {
        return switch (b) {
            0 => .raw,
            1 => .lz4,
            else => null,
        };
    }
};

pub const EncodedFrame = struct {
    encoding: WireEncoding,
    payload: []u8,

    pub fn deinit(self: *EncodedFrame, gpa: std.mem.Allocator) void {
        gpa.free(self.payload);
        self.* = undefined;
    }
};

/// Encodes `raw` adaptively: `< 512` bytes stay `.raw`; larger payloads emit `.lz4`
/// (`[4-byte LE original length][lz4 block]`) only when strictly smaller than `raw`.
pub fn encodePayload(gpa: std.mem.Allocator, raw: []const u8) CodecError!EncodedFrame {
    if (raw.len > MAX_DECOMPRESSED_BYTES) return error.PayloadTooLarge;
    if (raw.len < COMPRESS_THRESHOLD_BYTES) {
        return .{
            .encoding = .raw,
            .payload = try gpa.dupe(u8, raw),
        };
    }

    const src_len: c_int = std.math.cast(c_int, raw.len) orelse return error.PayloadTooLarge;
    const bound_c: c_int = lz4.LZ4_compressBound(src_len);
    if (bound_c <= 0) {
        return .{
            .encoding = .raw,
            .payload = try gpa.dupe(u8, raw),
        };
    }
    const bound: usize = @intCast(bound_c);
    const scratch = try gpa.alloc(u8, LZ4_HEADER_BYTES + bound);
    defer gpa.free(scratch);

    std.mem.writeInt(u32, scratch[0..LZ4_HEADER_BYTES], @intCast(raw.len), .little);
    const comp_c = lz4.LZ4_compress_default(
        raw.ptr,
        scratch[LZ4_HEADER_BYTES..].ptr,
        src_len,
        bound_c,
    );

    if (comp_c > 0) {
        const comp_len: usize = @intCast(comp_c);
        const total_len = LZ4_HEADER_BYTES + comp_len;
        if (total_len < raw.len) {
            return .{
                .encoding = .lz4,
                .payload = try gpa.dupe(u8, scratch[0..total_len]),
            };
        }
    }

    return .{
        .encoding = .raw,
        .payload = try gpa.dupe(u8, raw),
    };
}

/// Decodes a `.raw` or `.lz4` frame while strictly enforcing the 2 MiB `MAX_DECOMPRESSED_BYTES`
/// cap BEFORE allocating the output buffer.
pub fn decodePayload(
    gpa: std.mem.Allocator,
    encoding: WireEncoding,
    payload: []const u8,
) CodecError![]u8 {
    switch (encoding) {
        .raw => {
            if (payload.len > MAX_DECOMPRESSED_BYTES) return error.DecompressedTooLarge;
            return try gpa.dupe(u8, payload);
        },
        .lz4 => {
            if (payload.len < LZ4_HEADER_BYTES) return error.InvalidCompressedFrame;
            const orig_len_u32 = std.mem.readInt(u32, payload[0..LZ4_HEADER_BYTES], .little);
            const orig_len: usize = @intCast(orig_len_u32);
            if (orig_len > MAX_DECOMPRESSED_BYTES) return error.DecompressedTooLarge;

            if (orig_len == 0) {
                if (payload.len != LZ4_HEADER_BYTES) return error.InvalidCompressedFrame;
                return try gpa.alloc(u8, 0);
            }

            const comp_bytes = payload[LZ4_HEADER_BYTES..];
            if (comp_bytes.len == 0) return error.InvalidCompressedFrame;
            const comp_len_c: c_int = std.math.cast(c_int, comp_bytes.len) orelse return error.InvalidCompressedFrame;
            const orig_len_c: c_int = std.math.cast(c_int, orig_len) orelse return error.DecompressedTooLarge;

            const out = try gpa.alloc(u8, orig_len);
            errdefer gpa.free(out);

            const decoded_c = lz4.LZ4_decompress_safe(
                comp_bytes.ptr,
                out.ptr,
                comp_len_c,
                orig_len_c,
            );
            if (decoded_c < 0 or @as(usize, @intCast(decoded_c)) != orig_len) {
                return error.DecompressionFailed;
            }
            return out;
        },
    }
}

test "codec skips compression below 512B, falls back on incompressible data, and roundtrips compressible LZ4" {
    const gpa = std.testing.allocator;

    // 1. Repetitive 511B must remain .raw
    const small: [COMPRESS_THRESHOLD_BYTES - 1]u8 = @splat('A');
    var enc_small = try encodePayload(gpa, &small);
    defer enc_small.deinit(gpa);
    try std.testing.expectEqual(WireEncoding.raw, enc_small.encoding);
    const dec_small = try decodePayload(gpa, enc_small.encoding, enc_small.payload);
    defer gpa.free(dec_small);
    try std.testing.expectEqualSlices(u8, &small, dec_small);

    // 2. Repetitive 2048B compresses to .lz4 and roundtrips
    const big: [2048]u8 = @splat('Z');
    var enc_big = try encodePayload(gpa, &big);
    defer enc_big.deinit(gpa);
    try std.testing.expectEqual(WireEncoding.lz4, enc_big.encoding);
    try std.testing.expect(enc_big.payload.len < big.len);
    const dec_big = try decodePayload(gpa, enc_big.encoding, enc_big.payload);
    defer gpa.free(dec_big);
    try std.testing.expectEqualSlices(u8, &big, dec_big);

    // 3. Incompressible >= 512B falls back to .raw
    var prng = std.Random.DefaultPrng.init(0x12345678);
    var rnd_buf: [1024]u8 = undefined;
    prng.fill(&rnd_buf);
    var enc_rnd = try encodePayload(gpa, &rnd_buf);
    defer enc_rnd.deinit(gpa);
    try std.testing.expectEqual(WireEncoding.raw, enc_rnd.encoding);
    const dec_rnd = try decodePayload(gpa, enc_rnd.encoding, enc_rnd.payload);
    defer gpa.free(dec_rnd);
    try std.testing.expectEqualSlices(u8, &rnd_buf, dec_rnd);
}

test "codec rejects zip bombs (> 2 MiB) before allocating and rejects corrupted LZ4 frames" {
    const gpa = std.testing.allocator;

    var bomb_hdr: [8]u8 = undefined;
    std.mem.writeInt(u32, bomb_hdr[0..4], @intCast(MAX_DECOMPRESSED_BYTES + 1), .little);
    @memset(bomb_hdr[4..], 0);
    try std.testing.expectError(error.DecompressedTooLarge, decodePayload(gpa, .lz4, &bomb_hdr));

    std.mem.writeInt(u32, bomb_hdr[0..4], std.math.maxInt(u32), .little);
    try std.testing.expectError(error.DecompressedTooLarge, decodePayload(gpa, .lz4, &bomb_hdr));

    try std.testing.expectError(error.InvalidCompressedFrame, decodePayload(gpa, .lz4, &.{ 1, 2, 3 }));

    // Length mismatch (claims 100 bytes, decompresses less/corrupt)
    var bad_frame: [8]u8 = undefined;
    std.mem.writeInt(u32, bad_frame[0..4], 100, .little);
    @memset(bad_frame[4..], 0xff);
    try std.testing.expectError(error.DecompressionFailed, decodePayload(gpa, .lz4, &bad_frame));
}

test "fuzz LZ4 codec against malformed frames and zip bombs with std.testing.Smith" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            const slice = buf[0..n];

            if (decodePayload(gpa, .lz4, slice)) |decoded| {
                gpa.free(decoded);
            } else |_| {}

            if (encodePayload(gpa, slice)) |frame_const| {
                var frame = frame_const;
                defer frame.deinit(gpa);
                const roundtrip = try decodePayload(gpa, frame.encoding, frame.payload);
                defer gpa.free(roundtrip);
                try std.testing.expectEqualSlices(u8, slice, roundtrip);
            } else |_| {}
        }
    }.testOne, .{});
}
