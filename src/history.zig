//! BM25 over an authorized append-only message prefix (RFC-0005). IDs are one-based.
const std = @import("std");
const ev = @import("events.zig");
const Message = ev.Message;
const Allocator = std.mem.Allocator;
const mem = std.mem;
const testing = std.testing;

// A 53-bit cursor has the same representation on wasm32 and native:
// 17 query bits, 18 bits for the prefix length and 18 for the next hit.
const bits = 18;
const mask = (1 << bits) - 1;
const max_terms = 16;

pub const Ids = ev.HistoryIds;

fn content(arena: Allocator, m: Message) ![]const u8 {
    return switch (m) {
        .user => m.user.text,
        .assistant => m.assistant,
        .reply => m.reply.text,
        .result => m.result.value.text,
        .call => try std.json.Stringify.valueAlloc(arena, m.call.action, .{}),
    };
}

pub fn internal(path: []const u8) bool {
    return ev.isInternalUri(path);
}

fn reference(ids: Ids, messages: []const Message, uri: []const u8, prefix: []const u8) !usize {
    const seq = try parseReference(uri, prefix);
    try ids.validate(messages.len);
    return ids.position(seq, messages.len);
}

pub fn parseReference(uri: []const u8, prefix: []const u8) !usize {
    if (!mem.startsWith(u8, uri, prefix) or uri.len > prefix.len + 20) return error.InvalidReference;
    const digits = uri[prefix.len..];
    if (digits.len == 0 or digits[0] == '0') return error.InvalidReference;
    for (digits) |c| if (!std.ascii.isDigit(c)) return error.InvalidReference;
    return std.fmt.parseInt(usize, digits, 10) catch error.InvalidReference;
}

/// Resolve through the active history. A digest or storage key alone grants
/// no access, even when the backing store deduplicates identical attachments.
pub fn attachment(messages: []const Message, uri: []const u8) !@import("model.zig").Image {
    return attachmentWithIds(.{}, messages, uri);
}

pub fn attachmentWithIds(ids: Ids, messages: []const Message, uri: []const u8) !@import("model.zig").Image {
    const seq = try reference(ids, messages, uri, "blob://");
    const message = messages[seq - 1];
    if (message != .result) return error.NotFound;
    return message.result.value.image orelse error.NotFound;
}

pub fn read(arena: Allocator, messages: []const Message, uri: []const u8) ![]const u8 {
    return readWithIds(.{}, arena, messages, uri);
}

pub fn readWithIds(ids: Ids, arena: Allocator, messages: []const Message, uri: []const u8) ![]const u8 {
    const seq = try reference(ids, messages, uri, "history://");
    const message = messages[seq - 1];
    return render(arena, message, ids.id(seq));
}

pub fn render(arena: Allocator, message: Message, id: usize) ![]const u8 {
    const bytes = try content(arena, message);
    if (bytes.len > 1024 * 1024) return error.RecordTooLarge;
    if (message == .result and (message.result.value.output_expired orelse false))
        return std.fmt.allocPrint(arena, "[Full output expired. Retained preview follows.]\n{s}", .{bytes});
    if (message == .result and (message.result.value.image != null or message.result.value.image_ref != null))
        return std.fmt.allocPrint(arena, "{s}\n[blob://{d}]", .{ bytes, id });
    return bytes;
}

const Words = struct {
    rest: []const u8,

    fn next(self: *Words) ?[]const u8 {
        while (self.rest.len != 0) {
            const first = self.rest[0];
            if (first >= 128) {
                const len = std.unicode.utf8ByteSequenceLength(first) catch unreachable;
                const word = self.rest[0..len];
                self.rest = self.rest[len..];
                return word;
            }
            if (!std.ascii.isAlphanumeric(first)) {
                self.rest = self.rest[1..];
                continue;
            }
            var end: usize = 1;
            while (end < self.rest.len and std.ascii.isAlphanumeric(self.rest[end])) end += 1;
            const word = self.rest[0..end];
            self.rest = self.rest[end..];
            return word;
        }
        return null;
    }
};

const Doc = struct {
    seq: usize,
    snippet: []const u8 = "",
    freq: [max_terms]u32 = @splat(0),
    len: usize = 0,
    score: f64 = 0,

    fn better(_: void, a: Doc, b: Doc) bool {
        return if (a.score == b.score) a.seq < b.seq else a.score > b.score;
    }
};
const Hit = struct { seq: usize, uri: []const u8, snippet: []const u8, score: f64 };

fn number(n: usize) f64 {
    return @floatFromInt(n);
}

/// Pass zero first, then next_offset verbatim. Keep the cursor representable
/// as a JavaScript integer. It fixes the query fingerprint and upper bound.
pub fn search(arena: Allocator, messages: []const Message, query: []const u8, offset: u64, limit: usize) ![]const u8 {
    return searchWithIds(.{}, arena, messages, query, offset, limit);
}

pub fn searchWithIds(ids: Ids, arena: Allocator, messages: []const Message, query: []const u8, offset: u64, limit: usize) ![]const u8 {
    var searcher = try Search.init(arena, ids, messages.len, query, offset, limit);
    for (messages[0..searcher.through], 1..) |m, seq| _ = try searcher.add(arena, ids.id(seq), m);
    return searcher.finish();
}

pub const Query = struct { query: []const u8, offset: u64 = 0, limit: usize = 10 };

/// Retain scoring statistics and owned snippets only. The input message and
/// serialization scratch can be released immediately after add returns.
pub const Search = struct {
    arena: Allocator,
    ids: Ids,
    through: usize,
    start: usize,
    limit: usize,
    tag: u64,
    terms: [max_terms][]const u8,
    count: usize,
    docs: std.ArrayList(Doc) = .empty,
    doc_allocator: Allocator,
    df: [max_terms]usize = @splat(0),
    total: usize = 0,
    remaining: usize = 32 * 1024 * 1024,

    pub fn init(arena: Allocator, ids: Ids, len: usize, query: []const u8, offset: u64, limit: usize) !Search {
        try ids.validate(len);
        if (limit == 0 or limit > 100 or query.len > 512 or !std.unicode.utf8ValidateSlice(query)) return error.InvalidQuery;
        const tag = std.hash.Wyhash.hash(0, query) & 0x1ffff;
        const through: usize = if (offset == 0) len else @intCast((offset >> bits) & mask);
        const start: usize = @intCast(offset & mask);
        if (through > mask) return error.HistoryTooLarge;
        if (through > len or (offset != 0 and (offset >> (2 * bits) != tag or start == 0))) return error.InvalidCursor;
        var terms: [max_terms][]const u8 = undefined;
        var count: usize = 0;
        var words = Words{ .rest = query };
        outer: while (words.next()) |word| {
            for (terms[0..count]) |term| if (std.ascii.eqlIgnoreCase(term, word)) continue :outer;
            if (count == max_terms) return error.InvalidQuery;
            terms[count] = word;
            count += 1;
        }
        if (count == 0) return error.InvalidQuery;

        return .{ .arena = arena, .doc_allocator = arena, .ids = ids, .through = through, .start = start, .limit = limit, .tag = tag, .terms = terms, .count = count };
    }

    pub fn add(self: *Search, scratch: Allocator, seq: usize, m: Message) !bool {
        const text = try content(scratch, m);
        if (text.len > self.remaining) return error.HistoryTooLarge;
        self.remaining -= text.len;
        if (!std.unicode.utf8ValidateSlice(text)) return false;
        var doc = Doc{ .seq = seq };
        var words = Words{ .rest = text };
        while (words.next()) |word| {
            doc.len += 1;
            for (self.terms[0..self.count], 0..) |term, i| {
                if (!std.ascii.eqlIgnoreCase(term, word)) continue;
                if (doc.freq[i] == 0) self.df[i] += 1;
                doc.freq[i] += 1;
                if (doc.snippet.len == 0) {
                    var lo = (text.len - words.rest.len - word.len) -| 64;
                    while (text[lo] & 0xc0 == 0x80) lo += 1;
                    var hi = @min(text.len, lo + 320);
                    while (hi < text.len and text[hi] & 0xc0 == 0x80) hi -= 1;
                    doc.snippet = text[lo..hi];
                }
                break;
            }
        }
        self.total += doc.len;
        if (doc.snippet.len == 0) return false;
        doc.snippet = try self.arena.dupe(u8, doc.snippet);
        try self.docs.append(self.doc_allocator, doc);
        return true;
    }

    pub fn finish(self: *Search) ![]const u8 {
        const arena = self.arena;
        const through = self.through;
        const start = self.start;
        const docs = self.docs.items;
        if (start != 0 and start >= docs.len) return error.InvalidCursor;
        for (docs) |*doc| {
            const norm = 1.2 * (0.25 + 0.75 * number(doc.len) * number(through) / number(self.total));
            for (doc.freq[0..self.count], self.df[0..self.count]) |freq, n| {
                if (freq == 0) continue;
                const idf = @log((number(through) + 1) / (number(n) + 0.5));
                doc.score += idf * number(freq) * 2.2 / (number(freq) + norm);
            }
        }
        mem.sort(Doc, docs, {}, Doc.better);
        const end = @min(start + self.limit, docs.len);
        const hits = try arena.alloc(Hit, end - start);
        for (hits, docs[start..end]) |*hit, doc| hit.* = .{
            .seq = doc.seq,
            .score = doc.score,
            .snippet = doc.snippet,
            .uri = try std.fmt.allocPrint(arena, "history://{d}", .{doc.seq}),
        };
        const next: ?u64 = if (end == docs.len) null else (self.tag << (2 * bits)) | (@as(u64, through) << bits) | end;
        return std.json.Stringify.valueAlloc(arena, .{ .items = hits, .next_offset = next, .through = self.ids.upper(through) }, .{});
    }
};

test "BM25 ranks repeated matches and pins pages across appends" {
    var scratch = std.heap.ArenaAllocator.init(testing.allocator);
    defer scratch.deinit();
    const a = scratch.allocator();
    const messages = [_]Message{ .{ .assistant = "abc" }, .{ .assistant = "ABC" }, .{ .assistant = "abc abc" }, .{ .assistant = "abc abc abc" } };
    const Page = struct { items: []Hit, next_offset: ?u64, through: usize };
    const first = try std.json.parseFromSliceLeaky(Page, a, try search(a, messages[0..3], "abc", 0, 1), .{});
    try testing.expectEqual(3, first.items[0].seq);
    const cursor = first.next_offset.?;
    const second = try std.json.parseFromSliceLeaky(Page, a, try search(a, &messages, "abc", cursor, 2), .{});
    try testing.expectEqual(3, second.through);
    try testing.expectEqual(1, second.items[0].seq);
    try testing.expectEqualStrings("ABC", try read(a, &messages, second.items[1].uri));
    try testing.expect(second.next_offset == null);
    try testing.expectError(error.InvalidCursor, search(a, &messages, "other", cursor, 2));
    try testing.expectError(error.NotFound, read(a, &messages, "history://5"));
    try testing.expectError(error.InvalidReference, read(a, &messages, "history://-1"));
}

test "long history pagination fits JavaScript and preserves the prefix on wasm32" {
    var scratch = std.heap.ArenaAllocator.init(testing.allocator);
    defer scratch.deinit();
    const a = scratch.allocator();
    const messages = try a.alloc(Message, 16386);
    @memset(messages, .{ .assistant = "" });
    messages[0] = .{ .assistant = "needle" };
    messages[16384] = .{ .assistant = "needle" };
    messages[16385] = .{ .assistant = "needle needle" };
    const Page = struct { items: []Hit, next_offset: ?u64, through: usize };
    const first = try std.json.parseFromSliceLeaky(Page, a, try search(a, messages[0..16385], "needle", 0, 1), .{});
    const cursor = first.next_offset.?;
    try testing.expect(cursor > std.math.maxInt(u32) and cursor < 1 << 53);
    const second = try std.json.parseFromSliceLeaky(Page, a, try search(a, messages, "needle", cursor, 1), .{});
    try testing.expectEqual(16385, second.through);
    try testing.expectEqual(16385, second.items[0].seq);
    try testing.expectEqual(null, second.next_offset);
    try testing.expectError(error.InvalidCursor, search(a, messages, "needle", cursor | (1 << 53), 1));
}

test "fuzz history references and query tokenization" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var scratch = std.heap.ArenaAllocator.init(testing.allocator);
            defer scratch.deinit();
            var buf: [128]u8 = undefined;
            const input = buf[0..smith.slice(&buf)];
            const messages = [_]Message{.{ .assistant = input }};
            _ = read(scratch.allocator(), &messages, input) catch {};
            _ = search(scratch.allocator(), &messages, input, 0, 2) catch {};
        }
    }.check, .{});
}
