//! Bounded Thompson matcher shared by grep and path globs. Each instruction
//! is visited at most once per input position, even for nested repetitions.
const std = @import("std");
const Allocator = std.mem.Allocator;
const max_nodes = 1024;
const Error = error{ InvalidPattern, PatternTooLong, OutOfMemory };
const Op = union(enum) {
    jump,
    split: usize,
    start,
    end,
    char: u21,
    any,
    class: struct { bits: u128, inverse: bool },
    accept,
};
const Node = struct { op: Op, next: usize };
const Span = struct { first: usize, out: usize };

fn fold(ch: u21, insensitive: bool) u21 {
    return if (insensitive and ch >= 'A' and ch <= 'Z') ch + 32 else ch;
}

fn bit(c: u21) u128 {
    return if (c >= 128) 0 else @as(u128, 1) << @intCast(c);
}

fn range(lo: u8, hi: u8) u128 {
    var bits: u128 = 0;
    for (lo..@as(usize, hi) + 1) |c| bits |= bit(@intCast(c));
    return bits;
}

const Parser = struct {
    source: []const u8,
    pos: usize = 0,
    insensitive: bool,
    nodes: std.ArrayList(Node) = .empty,
    alloc: Allocator,

    fn take(p: *Parser, c: u8) bool {
        if (p.pos == p.source.len or p.source[p.pos] != c) return false;
        p.pos += 1;
        return true;
    }

    fn emit(p: *Parser, op: Op) Error!usize {
        const i = p.nodes.items.len;
        if (i == max_nodes) return error.PatternTooLong;
        try p.nodes.append(p.alloc, .{ .op = op, .next = i + 1 });
        return i;
    }

    fn expression(p: *Parser, depth: usize) Error!Span {
        if (depth > 32) return error.InvalidPattern;
        var left = try p.sequence(depth);
        while (p.take('|')) {
            const right = try p.sequence(depth);
            const split = try p.emit(.{ .split = right.first });
            p.nodes.items[split].next = left.first;
            const out = try p.emit(.jump);
            p.nodes.items[left.out].next = out;
            p.nodes.items[right.out].next = out;
            left = .{ .first = split, .out = out };
        }
        return left;
    }

    fn sequence(p: *Parser, depth: usize) Error!Span {
        var seq: ?Span = null;
        while (p.pos < p.source.len and p.source[p.pos] != ')' and p.source[p.pos] != '|') {
            var token: Span = undefined;
            if (p.take('(')) {
                token = try p.expression(depth + 1);
                if (!p.take(')')) return error.InvalidPattern;
            } else {
                const i = try p.emit(try p.atom());
                token = .{ .first = i, .out = i };
            }
            if (p.take('*') or p.take('+') or p.take('?')) {
                const quantifier = p.source[p.pos - 1];
                const split = try p.emit(.{ .split = token.first });
                if (quantifier == '?') {
                    const out = try p.emit(.jump);
                    p.nodes.items[token.out].next = out;
                    token = .{ .first = split, .out = out };
                } else {
                    p.nodes.items[token.out].next = split;
                    if (quantifier == '*') token.first = split;
                    token.out = split;
                }
            }
            if (seq) |prefix| {
                p.nodes.items[prefix.out].next = token.first;
                token.first = prefix.first;
            }
            seq = token;
        }
        return seq orelse error.InvalidPattern;
    }

    fn atom(p: *Parser) Error!Op {
        if (p.take('.')) return .any;
        if (p.take('^')) return .start;
        if (p.take('$')) return .end;
        if (p.take('[')) {
            const inverse = p.take('^');
            var bits: u128 = 0;
            while (!p.take(']')) {
                if (p.pos == p.source.len) return error.InvalidPattern;
                const lo = p.source[p.pos];
                p.pos += 1;
                var hi = lo;
                if (p.pos + 1 < p.source.len and p.source[p.pos + 1] != ']' and p.take('-')) {
                    hi = p.source[p.pos];
                    p.pos += 1;
                }
                if (lo > hi or hi >= 128 or lo == '\\' or hi == '\\') return error.InvalidPattern;
                for (lo..@as(usize, hi) + 1) |ch| bits |= bit(fold(@intCast(ch), p.insensitive));
            }
            if (bits == 0) return error.InvalidPattern;
            return .{ .class = .{ .bits = bits, .inverse = inverse } };
        }
        if (p.take('\\')) {
            if (p.pos == p.source.len) return error.InvalidPattern;
            const c = p.source[p.pos];
            p.pos += 1;
            const bits = switch (c) {
                'd' => range('0', '9'),
                'w' => range('a', 'z') | range('A', 'Z') | range('0', '9') | bit('_'),
                's' => range(9, 13) | bit(' '),
                else => {
                    if (c >= 128 or std.ascii.isAlphanumeric(c)) return error.InvalidPattern;
                    return .{ .char = c };
                },
            };
            return .{ .class = .{ .bits = bits, .inverse = false } };
        }
        if (std.mem.indexOfScalar(u8, "*+?{}", p.source[p.pos]) != null) return error.InvalidPattern;
        const n = std.unicode.utf8ByteSequenceLength(p.source[p.pos]) catch return error.InvalidPattern;
        defer p.pos += n;
        return .{ .char = fold(std.unicode.utf8Decode(p.source[p.pos..][0..n]) catch return error.InvalidPattern, p.insensitive) };
    }
};

pub const Pattern = struct {
    nodes: []const Node,
    start: usize,
    insensitive: bool,

    /// All allocations belong to the query arena.
    pub fn compile(arena: Allocator, source: []const u8, insensitive: bool) Error!Pattern {
        if (source.len > 4096) return error.PatternTooLong;
        if (!std.unicode.utf8ValidateSlice(source)) return error.InvalidPattern;
        var p: Parser = .{ .source = source, .alloc = arena, .insensitive = insensitive };
        const span = try p.expression(0);
        if (p.pos != source.len) return error.InvalidPattern;
        const end = try p.emit(.accept);
        p.nodes.items[span.out].next = end;
        return .{ .nodes = p.nodes.items, .start = span.first, .insensitive = insensitive };
    }

    const Set = struct {
        seen: std.bit_set.Static(max_nodes) = .empty,
        ids: [max_nodes]u16 = undefined,
        count: usize = 0,

        fn add(self: *Set, i: usize) void {
            if (self.seen.isSet(i)) return;
            self.seen.set(i);
            self.ids[self.count] = @intCast(i);
            self.count += 1;
        }
    };

    /// Return the earliest matching end offset. The input must be valid UTF-8.
    pub fn find(p: Pattern, text: []const u8, budget: *usize) !?usize {
        var sets: [2]Set = .{ .{}, .{} };
        var curr: *Set = &sets[0];
        var next: *Set = &sets[1];
        var pos: usize = 0;
        while (true) {
            curr.add(p.start);
            const eof = pos == text.len;
            const n = if (eof) 0 else try std.unicode.utf8ByteSequenceLength(text[pos]);
            const c = if (eof) 0 else fold(try std.unicode.utf8Decode(text[pos..][0..n]), p.insensitive);
            var i: usize = 0;
            while (i < curr.count) : (i += 1) {
                if (budget.* == 0) return error.SearchBudgetExceeded;
                budget.* -= 1;
                const node = p.nodes[curr.ids[i]];
                switch (node.op) {
                    .jump => curr.add(node.next),
                    .split => |other| {
                        curr.add(node.next);
                        curr.add(other);
                    },
                    .start => if (pos == 0) curr.add(node.next),
                    .end => if (eof) curr.add(node.next),
                    .accept => return pos,
                    .any => next.add(node.next),
                    .char => |a| if (c == a) next.add(node.next),
                    .class => |cl| if ((cl.bits & bit(c) != 0) != cl.inverse) next.add(node.next),
                }
            }
            if (eof) return null;
            pos += n;
            for (curr.ids[0..curr.count]) |id| curr.seen.unset(id);
            curr.count = 0;
            std.mem.swap(*Set, &curr, &next);
        }
    }
};

test "the matcher enforces its scan budget independently of the tool host" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const p = try Pattern.compile(arena.allocator(), "^hello$", true);
    var budget: usize = 128;
    try std.testing.expectEqual(5, (try p.find("Hello", &budget)).?);
    try std.testing.expect(try p.find("hello!", &budget) == null);
    budget = 0;
    try std.testing.expectError(error.SearchBudgetExceeded, p.find("Hello", &budget));
}
