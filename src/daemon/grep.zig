//! RFC-0002 §3 & RFC-0005 §5.6: Linear-time Thompson NFA `proc.grep` engine.
//!
//! Immune to catastrophic backtracking ReDoS (`(a+)+b` executes in strict O(n * m) time).
//! Pure deterministic module (zero ambient I/O or clocks).

const std = @import("std");
const core = @import("../core/root.zig");

pub const MAX_PATTERN_BYTES: usize = 512;
pub const MAX_NFA_STATES: usize = 512;
pub const MAX_PARSE_DEPTH: usize = 16;

pub const CompileError = error{
    InvalidPattern,
    PatternTooLarge,
    PatternTooComplex,
};

pub const SearchError = CompileError || std.mem.Allocator.Error;

const CharClass = struct {
    negated: bool = false,
    bits: [256]bool = @splat(false),

    fn setRange(self: *CharClass, lo: u8, hi: u8) void {
        var c: usize = lo;
        while (c <= hi) : (c += 1) {
            self.bits[c] = true;
        }
    }

    fn setDigit(self: *CharClass) void {
        self.setRange('0', '9');
    }

    fn setWord(self: *CharClass) void {
        self.setRange('0', '9');
        self.setRange('A', 'Z');
        self.bits['_'] = true;
        self.setRange('a', 'z');
    }

    fn setSpace(self: *CharClass) void {
        self.bits[' '] = true;
        self.bits['\t'] = true;
        self.bits['\r'] = true;
        self.bits['\n'] = true;
        self.bits[0x0b] = true;
        self.bits[0x0c] = true;
    }

    fn matches(self: *const CharClass, ch: u8, case_insensitive: bool) bool {
        var hit = self.bits[ch];
        if (case_insensitive and std.ascii.isAlphabetic(ch)) {
            hit = self.bits[std.ascii.toLower(ch)] or self.bits[std.ascii.toUpper(ch)];
        }
        return if (self.negated) !hit else hit;
    }
};

const StateOp = union(enum) {
    match,
    literal: u8,
    any_non_nl,
    class: usize, // index into CompiledRegex.classes
    split: struct { a: ?usize, b: ?usize },
    epsilon: ?usize,
    anchor_start,
    anchor_end,
};

const Frag = struct {
    start: usize,
    outs: []PatchOut,
};

const PatchOut = struct {
    state: usize,
    slot: enum { a, b, next },
};

pub const CompiledRegex = struct {
    states: [MAX_NFA_STATES]StateOp = undefined,
    out1: [MAX_NFA_STATES]?usize = @splat(null),
    state_count: usize = 0,
    classes: [64]CharClass = undefined,
    class_count: usize = 0,
    start_state: usize = 0,
    case_insensitive: bool = false,

    pub fn compile(pattern: []const u8, case_insensitive: bool) CompileError!CompiledRegex {
        if (pattern.len > MAX_PATTERN_BYTES) return error.PatternTooLarge;
        var parser: Parser = .{
            .pat = pattern,
            .pos = 0,
            .case_insensitive = case_insensitive,
            .nfa = .{ .case_insensitive = case_insensitive },
        };
        var out_buf: [MAX_NFA_STATES * 2]PatchOut = undefined;
        parser.out_pool = &out_buf;

        if (pattern.len == 0) {
            const match_idx = try parser.nfa.addState(.match);
            parser.nfa.start_state = match_idx;
            return parser.nfa;
        }

        const frag = try parser.parseAlt(0);
        if (parser.pos != parser.pat.len) return error.InvalidPattern;

        const match_idx = try parser.nfa.addState(.match);
        parser.nfa.patch(frag.outs, match_idx);
        parser.nfa.start_state = frag.start;
        return parser.nfa;
    }

    fn addState(self: *CompiledRegex, op: StateOp) CompileError!usize {
        if (self.state_count >= MAX_NFA_STATES) return error.PatternTooComplex;
        const idx = self.state_count;
        self.states[idx] = op;
        self.out1[idx] = null;
        self.state_count += 1;
        return idx;
    }

    fn addClass(self: *CompiledRegex, cls: CharClass) CompileError!usize {
        if (self.class_count >= self.classes.len) return error.PatternTooComplex;
        const idx = self.class_count;
        self.classes[idx] = cls;
        self.class_count += 1;
        return idx;
    }

    fn patch(self: *CompiledRegex, outs: []const PatchOut, target: usize) void {
        for (outs) |o| {
            switch (o.slot) {
                .next => self.out1[o.state] = target,
                .a => self.states[o.state].split.a = target,
                .b => self.states[o.state].split.b = target,
            }
        }
    }

    /// Evaluates anchored match starting at `start_pos` in `line`, returning end index of
    /// longest valid match (`null` if no match starts at `start_pos`). Runs in strictly
    /// bounded O(line_len * state_count) time via active-state set simulation.
    pub fn matchLongestAt(self: *const CompiledRegex, line: []const u8, start_pos: usize) ?usize {
        var cur_stamp: [MAX_NFA_STATES]u32 = @splat(0);
        var next_stamp: [MAX_NFA_STATES]u32 = @splat(0);
        var cur_list: [MAX_NFA_STATES]usize = undefined;
        var next_list: [MAX_NFA_STATES]usize = undefined;
        var cur_len: usize = 0;
        var next_len: usize = 0;

        var step_id: u32 = 1;
        self.addEpsilonState(self.start_state, line, start_pos, &cur_stamp, &cur_list, &cur_len, step_id);

        var best_end: ?usize = null;
        for (cur_list[0..cur_len]) |st| {
            if (self.states[st] == .match) {
                best_end = start_pos;
                break;
            }
        }

        var pos = start_pos;
        while (pos < line.len and cur_len > 0) : (pos += 1) {
            const ch = line[pos];
            step_id +%= 1;
            if (step_id == 0) {
                @memset(&cur_stamp, 0);
                @memset(&next_stamp, 0);
                step_id = 1;
            }
            next_len = 0;

            for (cur_list[0..cur_len]) |st| {
                const matched_char = switch (self.states[st]) {
                    .literal => |lit| charsEqual(ch, lit, self.case_insensitive),
                    .any_non_nl => ch != '\n',
                    .class => |cid| self.classes[cid].matches(ch, self.case_insensitive),
                    else => false,
                };
                if (matched_char) {
                    if (self.out1[st]) |tgt| {
                        self.addEpsilonState(tgt, line, pos + 1, &next_stamp, &next_list, &next_len, step_id);
                    }
                }
            }

            cur_len = next_len;
            @memcpy(cur_list[0..next_len], next_list[0..next_len]);

            for (cur_list[0..cur_len]) |st| {
                if (self.states[st] == .match) {
                    best_end = pos + 1;
                    break;
                }
            }
        }

        return best_end;
    }

    fn addEpsilonState(
        self: *const CompiledRegex,
        start_state: usize,
        line: []const u8,
        pos: usize,
        stamp: *[MAX_NFA_STATES]u32,
        list: *[MAX_NFA_STATES]usize,
        len: *usize,
        step_id: u32,
    ) void {
        // Explicit stack avoids recursion overhead during epsilon closures.
        var stack: [MAX_NFA_STATES]usize = undefined;
        var sp: usize = 0;
        stack[sp] = start_state;
        sp += 1;

        while (sp > 0) {
            sp -= 1;
            const st = stack[sp];
            if (stamp[st] == step_id) continue;
            stamp[st] = step_id;

            switch (self.states[st]) {
                .split => |sp_targets| {
                    if (sp_targets.b) |b| {
                        stack[sp] = b;
                        sp += 1;
                    }
                    if (sp_targets.a) |a| {
                        stack[sp] = a;
                        sp += 1;
                    }
                },
                .epsilon => |next| {
                    if (next) |n| {
                        stack[sp] = n;
                        sp += 1;
                    }
                },
                .anchor_start => {
                    if (pos == 0) {
                        if (self.out1[st]) |n| {
                            stack[sp] = n;
                            sp += 1;
                        }
                    }
                },
                .anchor_end => {
                    if (pos == line.len) {
                        if (self.out1[st]) |n| {
                            stack[sp] = n;
                            sp += 1;
                        }
                    }
                },
                else => {
                    list[len.*] = st;
                    len.* += 1;
                },
            }
        }
    }
};

const Parser = struct {
    pat: []const u8,
    pos: usize,
    case_insensitive: bool,
    nfa: CompiledRegex,
    out_pool: []PatchOut = &.{},
    out_used: usize = 0,

    fn allocOuts(self: *Parser, count: usize) CompileError![]PatchOut {
        if (self.out_used + count > self.out_pool.len) return error.PatternTooComplex;
        const slice = self.out_pool[self.out_used .. self.out_used + count];
        self.out_used += count;
        return slice;
    }

    fn joinOuts(self: *Parser, a: []const PatchOut, b: []const PatchOut) CompileError![]PatchOut {
        const res = try self.allocOuts(a.len + b.len);
        @memcpy(res[0..a.len], a);
        @memcpy(res[a.len..], b);
        return res;
    }

    fn parseAlt(self: *Parser, depth: usize) CompileError!Frag {
        if (depth >= MAX_PARSE_DEPTH) return error.PatternTooComplex;
        var left = try self.parseConcat(depth + 1);
        while (self.pos < self.pat.len and self.pat[self.pos] == '|') {
            self.pos += 1;
            const right = try self.parseConcat(depth + 1);
            const sp = try self.nfa.addState(.{ .split = .{ .a = left.start, .b = right.start } });
            left = .{
                .start = sp,
                .outs = try self.joinOuts(left.outs, right.outs),
            };
        }
        return left;
    }

    fn parseConcat(self: *Parser, depth: usize) CompileError!Frag {
        if (depth >= MAX_PARSE_DEPTH) return error.PatternTooComplex;
        var has_any = false;
        var head: Frag = undefined;

        while (self.pos < self.pat.len) {
            const c = self.pat[self.pos];
            if (c == '|' or c == ')') break;
            const item = try self.parseRepeat(depth + 1);
            if (!has_any) {
                head = item;
                has_any = true;
            } else {
                self.nfa.patch(head.outs, item.start);
                head.outs = item.outs;
            }
        }

        if (!has_any) {
            // Empty branch/group produces an epsilon node cleanly patchable by callers.
            const eps = try self.nfa.addState(.{ .epsilon = null });
            const outs = try self.allocOuts(1);
            outs[0] = .{ .state = eps, .slot = .next };
            return .{ .start = eps, .outs = outs };
        }
        return head;
    }

    fn parseRepeat(self: *Parser, depth: usize) CompileError!Frag {
        var atom = try self.parseAtom(depth);
        while (self.pos < self.pat.len) {
            const q = self.pat[self.pos];
            switch (q) {
                '*' => {
                    self.pos += 1;
                    const sp = try self.nfa.addState(.{ .split = .{ .a = atom.start, .b = null } });
                    self.nfa.patch(atom.outs, sp);
                    const outs = try self.allocOuts(1);
                    outs[0] = .{ .state = sp, .slot = .b };
                    atom = .{ .start = sp, .outs = outs };
                },
                '+' => {
                    self.pos += 1;
                    const sp = try self.nfa.addState(.{ .split = .{ .a = atom.start, .b = null } });
                    self.nfa.patch(atom.outs, sp);
                    const outs = try self.allocOuts(1);
                    outs[0] = .{ .state = sp, .slot = .b };
                    atom = .{ .start = atom.start, .outs = outs };
                },
                '?' => {
                    self.pos += 1;
                    const sp = try self.nfa.addState(.{ .split = .{ .a = atom.start, .b = null } });
                    const b_out = try self.allocOuts(1);
                    b_out[0] = .{ .state = sp, .slot = .b };
                    atom = .{
                        .start = sp,
                        .outs = try self.joinOuts(atom.outs, b_out),
                    };
                },
                else => break,
            }
        }
        return atom;
    }

    fn parseAtom(self: *Parser, depth: usize) CompileError!Frag {
        if (self.pos >= self.pat.len) return error.InvalidPattern;
        const c = self.pat[self.pos];
        switch (c) {
            '*', '+', '?' => return error.InvalidPattern,
            '(' => {
                self.pos += 1;
                const inner = try self.parseAlt(depth + 1);
                if (self.pos >= self.pat.len or self.pat[self.pos] != ')') return error.InvalidPattern;
                self.pos += 1;
                return inner;
            },
            '[' => return try self.parseCharClass(),
            '.' => {
                self.pos += 1;
                const st = try self.nfa.addState(.any_non_nl);
                const outs = try self.allocOuts(1);
                outs[0] = .{ .state = st, .slot = .next };
                return .{ .start = st, .outs = outs };
            },
            '^' => {
                self.pos += 1;
                const st = try self.nfa.addState(.anchor_start);
                const outs = try self.allocOuts(1);
                outs[0] = .{ .state = st, .slot = .next };
                return .{ .start = st, .outs = outs };
            },
            '$' => {
                self.pos += 1;
                const st = try self.nfa.addState(.anchor_end);
                const outs = try self.allocOuts(1);
                outs[0] = .{ .state = st, .slot = .next };
                return .{ .start = st, .outs = outs };
            },
            '\\' => {
                self.pos += 1;
                if (self.pos >= self.pat.len) return error.InvalidPattern;
                const esc = self.pat[self.pos];
                self.pos += 1;
                return switch (esc) {
                    'd', 'D', 'w', 'W', 's', 'S' => try self.makeBuiltinClassFrag(esc),
                    'n' => try self.makeLiteralFrag('\n'),
                    'r' => try self.makeLiteralFrag('\r'),
                    't' => try self.makeLiteralFrag('\t'),
                    else => try self.makeLiteralFrag(esc),
                };
            },
            else => {
                self.pos += 1;
                return try self.makeLiteralFrag(c);
            },
        }
    }

    fn makeLiteralFrag(self: *Parser, lit: u8) CompileError!Frag {
        const st = try self.nfa.addState(.{ .literal = lit });
        const outs = try self.allocOuts(1);
        outs[0] = .{ .state = st, .slot = .next };
        return .{ .start = st, .outs = outs };
    }

    fn makeBuiltinClassFrag(self: *Parser, code: u8) CompileError!Frag {
        var cls: CharClass = .{};
        switch (code) {
            'd' => cls.setDigit(),
            'D' => {
                cls.setDigit();
                cls.negated = true;
            },
            'w' => cls.setWord(),
            'W' => {
                cls.setWord();
                cls.negated = true;
            },
            's' => cls.setSpace(),
            'S' => {
                cls.setSpace();
                cls.negated = true;
            },
            else => unreachable,
        }
        const cid = try self.nfa.addClass(cls);
        const st = try self.nfa.addState(.{ .class = cid });
        const outs = try self.allocOuts(1);
        outs[0] = .{ .state = st, .slot = .next };
        return .{ .start = st, .outs = outs };
    }

    fn parseCharClass(self: *Parser) CompileError!Frag {
        std.debug.assert(self.pat[self.pos] == '[');
        self.pos += 1;
        var cls: CharClass = .{};
        if (self.pos < self.pat.len and self.pat[self.pos] == '^') {
            cls.negated = true;
            self.pos += 1;
        }
        var first = true;
        var closed = false;
        while (self.pos < self.pat.len) {
            const c = self.pat[self.pos];
            if (c == ']' and !first) {
                self.pos += 1;
                closed = true;
                break;
            }
            first = false;
            const ch = try self.readClassChar(&cls) orelse {
                // Shorthand class (\d/\w/\s) already applied to `cls`
                continue;
            };
            if (self.pos + 1 < self.pat.len and self.pat[self.pos] == '-' and self.pat[self.pos + 1] != ']') {
                self.pos += 1;
                const hi = try self.readClassChar(&cls) orelse return error.InvalidPattern;
                if (ch > hi) return error.InvalidPattern;
                cls.setRange(ch, hi);
            } else {
                cls.bits[ch] = true;
            }
        }
        if (!closed) return error.InvalidPattern;

        const cid = try self.nfa.addClass(cls);
        const st = try self.nfa.addState(.{ .class = cid });
        const outs = try self.allocOuts(1);
        outs[0] = .{ .state = st, .slot = .next };
        return .{ .start = st, .outs = outs };
    }

    fn readClassChar(self: *Parser, cls: *CharClass) CompileError!?u8 {
        if (self.pos >= self.pat.len) return error.InvalidPattern;
        const c = self.pat[self.pos];
        self.pos += 1;
        if (c != '\\') return c;
        if (self.pos >= self.pat.len) return error.InvalidPattern;
        const esc = self.pat[self.pos];
        self.pos += 1;
        switch (esc) {
            'd' => {
                cls.setDigit();
                return null;
            },
            'w' => {
                cls.setWord();
                return null;
            },
            's' => {
                cls.setSpace();
                return null;
            },
            'n' => return '\n',
            'r' => return '\r',
            't' => return '\t',
            else => return esc,
        }
    }
};

fn charsEqual(a: u8, b: u8, case_insensitive: bool) bool {
    if (a == b) return true;
    if (!case_insensitive) return false;
    return std.ascii.toLower(a) == std.ascii.toLower(b);
}

fn isWordByte(ch: u8) bool {
    return std.ascii.isAlphanumeric(ch) or ch == '_';
}

fn hasWordBoundaries(line: []const u8, start: usize, end: usize) bool {
    if (start >= end) return false;
    const left_ok = start == 0 or !isWordByte(line[start - 1]);
    const right_ok = end == line.len or !isWordByte(line[end]);
    return left_ok and right_ok and (isWordByte(line[start]) or isWordByte(line[end - 1]));
}

fn effectiveCaseInsensitive(query: core.GrepQuery) bool {
    if (query.case_insensitive) return true;
    if (!query.smart_case) return false;
    for (query.pattern) |ch| {
        if (ch >= 'A' and ch <= 'Z') return false;
    }
    return true;
}

pub const SearchResult = struct {
    arena: std.heap.ArenaAllocator,
    total_matches: u64,
    matches: []core.GrepMatch,

    pub fn deinit(self: *SearchResult) void {
        self.arena.deinit();
        self.* = undefined;
    }
};

/// Executes `query` over `lines` and builds context-expanded, deduplicated `GrepMatch` results
/// with accurate UTF-8 byte `[start, end)` `GrepSpan`s.
pub fn searchLines(
    gpa: std.mem.Allocator,
    lines: []const []const u8,
    query: core.GrepQuery,
) SearchError!SearchResult {
    const ci = effectiveCaseInsensitive(query);
    if (!query.regex and query.pattern.len > MAX_PATTERN_BYTES) return error.PatternTooLarge;
    const compiled: ?CompiledRegex = if (query.regex)
        try CompiledRegex.compile(query.pattern, ci)
    else
        null;

    var arena_state = std.heap.ArenaAllocator.init(gpa);
    errdefer arena_state.deinit();
    const arena = arena_state.allocator();

    if (query.pattern.len == 0 or query.max_matches == 0 or lines.len == 0) {
        return .{
            .arena = arena_state,
            .total_matches = 0,
            .matches = &.{},
        };
    }

    const LineHit = struct {
        matched: bool,
        emit: bool,
        spans: []core.GrepSpan = &.{},
    };
    const hits = try gpa.alloc(LineHit, lines.len);
    defer {
        for (hits) |h| {
            if (h.spans.len > 0) gpa.free(h.spans);
        }
        gpa.free(hits);
    }
    @memset(hits, .{ .matched = false, .emit = false, .spans = &.{} });

    var match_count: u64 = 0;
    for (lines, 0..) |line, idx| {
        var spans = try findLineSpans(gpa, line, query.pattern, compiled, ci, query.word);
        const raw_hit = spans.len > 0;
        const is_hit = if (query.invert_match) !raw_hit else raw_hit;
        if (query.invert_match and spans.len > 0) {
            gpa.free(spans);
            spans = &.{};
        }

        if (!is_hit) {
            if (spans.len > 0) gpa.free(spans);
            continue;
        }

        match_count += 1;
        if (match_count > query.max_matches) {
            if (spans.len > 0) gpa.free(spans);
            continue;
        }

        hits[idx].matched = true;
        hits[idx].emit = true;
        hits[idx].spans = spans;

        const before_start = idx -| @as(usize, query.context_before);
        for (before_start..idx) |ctx_i| hits[ctx_i].emit = true;

        const after_end = @min(lines.len, idx + 1 + @as(usize, query.context_after));
        for (idx + 1..after_end) |ctx_i| hits[ctx_i].emit = true;
    }

    var out: std.ArrayList(core.GrepMatch) = .empty;
    for (hits, 0..) |h, idx| {
        if (!h.emit) continue;
        const arena_spans = try arena.alloc(core.GrepSpan, h.spans.len);
        @memcpy(arena_spans, h.spans);
        try out.append(arena, .{
            .line = idx + 1,
            .text = try arena.dupe(u8, lines[idx]),
            .is_match = h.matched,
            .spans = arena_spans,
        });
    }

    return .{
        .arena = arena_state,
        .total_matches = match_count,
        .matches = try out.toOwnedSlice(arena),
    };
}

fn findLineSpans(
    gpa: std.mem.Allocator,
    line: []const u8,
    pattern: []const u8,
    compiled: ?CompiledRegex,
    case_insensitive: bool,
    word: bool,
) std.mem.Allocator.Error![]core.GrepSpan {
    var spans: std.ArrayList(core.GrepSpan) = .empty;
    errdefer spans.deinit(gpa);

    if (compiled) |*re| {
        var pos: usize = 0;
        while (pos <= line.len) {
            if (re.matchLongestAt(line, pos)) |end| {
                if (!word or hasWordBoundaries(line, pos, end)) {
                    try spans.append(gpa, .{
                        .start = @intCast(pos),
                        .end = @intCast(end),
                    });
                    pos = if (end > pos) end else pos + 1;
                    continue;
                }
            }
            pos += 1;
        }
    } else {
        var pos: usize = 0;
        while (pos + pattern.len <= line.len) {
            if (literalMatchAt(line[pos..], pattern, case_insensitive)) {
                const end = pos + pattern.len;
                if (!word or hasWordBoundaries(line, pos, end)) {
                    try spans.append(gpa, .{
                        .start = @intCast(pos),
                        .end = @intCast(end),
                    });
                    pos = end;
                    continue;
                }
            }
            pos += 1;
        }
    }

    return try spans.toOwnedSlice(gpa);
}

fn literalMatchAt(haystack: []const u8, needle: []const u8, case_insensitive: bool) bool {
    if (haystack.len < needle.len) return false;
    if (!case_insensitive) return std.mem.eql(u8, haystack[0..needle.len], needle);
    for (needle, haystack[0..needle.len]) |n_ch, h_ch| {
        if (!charsEqual(h_ch, n_ch, true)) return false;
    }
    return true;
}

test "grep handles literal, regex, smart_case, word, invert_match, context, and UTF-8 spans" {
    const gpa = std.testing.allocator;
    const lines = [_][]const u8{
        "alpha beta",
        "prefix error: E123 failed",
        "middle ok",
        "testing ERROR_CODE only",
        "中文 err_ok tail",
    };

    // Smart-case lowercase matches case-insensitively with word boundaries & context
    var q1 = core.GrepQuery.literal("error");
    q1.smart_case = true;
    q1.word = true;
    q1.context_before = 1;
    q1.context_after = 1;

    var r1 = try searchLines(gpa, &lines, q1);
    defer r1.deinit();
    // Matches ONLY line 2 ("prefix error: ..."), NOT line 4 ("ERROR_CODE" because of `_`)
    try std.testing.expectEqual(@as(u64, 1), r1.total_matches);
    try std.testing.expectEqual(@as(usize, 3), r1.matches.len);
    try std.testing.expect(!r1.matches[0].is_match);
    try std.testing.expect(r1.matches[1].is_match);
    try std.testing.expectEqual(@as(u64, 2), r1.matches[1].line);
    try std.testing.expectEqualStrings("error", lines[1][r1.matches[1].spans[0].start..r1.matches[1].spans[0].end]);
    try std.testing.expect(!r1.matches[2].is_match);

    // Regex with alternation, digits, groups, and UTF-8 offset check
    const q2 = core.GrepQuery.initRegex("(E\\d+|err_[a-z]+)");
    var r2 = try searchLines(gpa, &lines, q2);
    defer r2.deinit();
    try std.testing.expectEqual(@as(u64, 2), r2.total_matches);
    try std.testing.expectEqualStrings("E123", lines[1][r2.matches[0].spans[0].start..r2.matches[0].spans[0].end]);
    try std.testing.expectEqualStrings("err_ok", lines[4][r2.matches[1].spans[0].start..r2.matches[1].spans[0].end]);

    // Invert match
    var q3 = core.GrepQuery.initRegex("^prefix");
    q3.invert_match = true;
    q3.max_matches = 2;
    var r3 = try searchLines(gpa, &lines, q3);
    defer r3.deinit();
    try std.testing.expectEqual(@as(u64, 4), r3.total_matches);
    try std.testing.expectEqual(@as(usize, 2), r3.matches.len);
}

test "Thompson NFA regex is linear-time and immune to (a+)+b ReDoS" {
    const gpa = std.testing.allocator;
    const evil_buf: [5000]u8 = @splat('a');
    var line_buf: [5001]u8 = undefined;
    @memcpy(line_buf[0..5000], &evil_buf);
    line_buf[5000] = '!';

    const query = core.GrepQuery.initRegex("(a+)+b");
    const lines = [_][]const u8{&line_buf};
    var res = try searchLines(gpa, &lines, query);
    defer res.deinit();
    try std.testing.expectEqual(@as(u64, 0), res.total_matches);
}

test "fuzz Thompson NFA regex compiler and searchLines with std.testing.Smith" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [256]u8 = undefined;
            const n = smith.slice(&buf);
            if (n < 2) return;

            const split = @min(n / 2, 64);
            const pat = buf[0..split];
            const hay = buf[split..n];
            const q: core.GrepQuery = .{
                .pattern = pat,
                .regex = true,
                .case_insensitive = (buf[0] & 1) != 0,
                .word = (buf[0] & 2) != 0,
            };
            var res = searchLines(gpa, &.{hay}, q) catch return;
            defer res.deinit();
        }
    }.testOne, .{});
}
