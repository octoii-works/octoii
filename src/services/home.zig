//! RFC-0004 §4: `Home` plain-text sync directory, JSONC stripping, deterministic
//! `local.jsonc` overlay merging, plaintext secret leak scanner (zero-echo),
//! frozen `MEMORY.md` index (150 lines / 8 KiB, symlink-escape safe), and
//! progressive `skills/<name>/SKILL.md` & `memory/<topic>.md` discovery.

const std = @import("std");
const core = @import("../core/root.zig");
const storage = @import("../storage/root.zig");

pub const MAX_CONFIG_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_MEMORY_FILE_BYTES: usize = 512 * 1024;
pub const MAX_MEMORY_INDEX_LINES: usize = 150;
pub const MAX_MEMORY_INDEX_BYTES: usize = 8192;
pub const MAX_JSON_MERGE_DEPTH: usize = 64;

pub const JsoncError = error{
    UnterminatedComment,
    OutOfMemory,
};

pub const HomeError = error{
    PlaintextSecretDetected,
    InvalidConfig,
    InvalidKey,
    UnterminatedComment,
    FileTooBig,
    IoError,
    Eperm,
    OutOfMemory,
} || std.json.ParseError(std.json.Scanner);

pub const SecretLeakKind = enum(u8) {
    openai_key,
    github_token,
    aws_access_key,
    slack_token,
    private_key_pem,

    pub fn asStr(self: SecretLeakKind) []const u8 {
        return switch (self) {
            .openai_key => "openai_key",
            .github_token => "github_token",
            .aws_access_key => "aws_access_key",
            .slack_token => "slack_token",
            .private_key_pem => "private_key_pem",
        };
    }

    pub fn redactedHint(self: SecretLeakKind) []const u8 {
        return switch (self) {
            .openai_key => "sk-***",
            .github_token => "gh_/github_pat_***",
            .aws_access_key => "AKIA***",
            .slack_token => "xoxb/xoxp-***",
            .private_key_pem => "-----BEGIN ... PRIVATE KEY-----",
        };
    }
};

/// Finding metadata returned by `scanPlaintextSecrets`.
/// Never captures or echoes raw secret bytes from user files.
pub const SecretLeakFinding = struct {
    kind: SecretLeakKind,
    line: usize,
    column: usize,
    redacted_hint: []const u8,
};

/// Strips `//` line comments, `/* ... */` block comments, and trailing commas
/// before `}` or `]` outside JSON string literals (`"..."`).
/// Preserves URLs inside strings (`https://...`), escaped quotes (`\"`), and newlines.
pub fn stripJsonc(gpa: std.mem.Allocator, input: []const u8) JsoncError![]u8 {
    var out: std.ArrayList(u8) = .empty;
    errdefer out.deinit(gpa);
    try out.ensureTotalCapacity(gpa, input.len);

    var i: usize = 0;
    while (i < input.len) {
        const ch = input[i];

        if (ch == '"') {
            try out.append(gpa, ch);
            i += 1;
            var escaped = false;
            while (i < input.len) {
                const sc = input[i];
                try out.append(gpa, sc);
                i += 1;
                if (escaped) {
                    escaped = false;
                } else if (sc == '\\') {
                    escaped = true;
                } else if (sc == '"') {
                    break;
                }
            }
            continue;
        }

        if (ch == '/' and i + 1 < input.len) {
            const next = input[i + 1];
            if (next == '/') {
                i += 2;
                while (i < input.len and input[i] != '\n') : (i += 1) {}
                continue;
            }
            if (next == '*') {
                i += 2;
                var closed = false;
                while (i + 1 < input.len) : (i += 1) {
                    if (input[i] == '\n') {
                        try out.append(gpa, '\n');
                    } else if (input[i] == '*' and input[i + 1] == '/') {
                        i += 2;
                        closed = true;
                        break;
                    }
                }
                if (!closed) return error.UnterminatedComment;
                continue;
            }
        }

        if (ch == ',') {
            // Skip trailing comma if only ASCII whitespace and valid comments appear before `}` or `]`.
            if (try lookaheadNextMeaningfulByte(input, i + 1)) |next_tok| {
                if (next_tok == '}' or next_tok == ']') {
                    i += 1;
                    continue;
                }
            }
        }

        try out.append(gpa, ch);
        i += 1;
    }

    return try out.toOwnedSlice(gpa);
}

fn lookaheadNextMeaningfulByte(input: []const u8, start: usize) JsoncError!?u8 {
    var j = start;
    while (j < input.len) {
        const c = input[j];
        if (c == ' ' or c == '\t' or c == '\r' or c == '\n') {
            j += 1;
            continue;
        }
        if (c == '/' and j + 1 < input.len) {
            if (input[j + 1] == '/') {
                j += 2;
                while (j < input.len and input[j] != '\n') : (j += 1) {}
                continue;
            }
            if (input[j + 1] == '*') {
                j += 2;
                var closed = false;
                while (j + 1 < input.len) : (j += 1) {
                    if (input[j] == '*' and input[j + 1] == '/') {
                        j += 2;
                        closed = true;
                        break;
                    }
                }
                if (!closed) return error.UnterminatedComment;
                continue;
            }
        }
        return c;
    }
    return null;
}

pub fn cloneJsonValue(arena: std.mem.Allocator, val: std.json.Value) (error{DepthLimitExceeded} || std.mem.Allocator.Error)!std.json.Value {
    return cloneJsonValueDepth(arena, val, 0);
}

fn cloneJsonValueDepth(arena: std.mem.Allocator, val: std.json.Value, depth: usize) (error{DepthLimitExceeded} || std.mem.Allocator.Error)!std.json.Value {
    if (depth >= MAX_JSON_MERGE_DEPTH) return error.DepthLimitExceeded;
    return switch (val) {
        .null => .null,
        .bool => |b| .{ .bool = b },
        .integer => |n| .{ .integer = n },
        .float => |f| .{ .float = f },
        .number_string => |s| .{ .number_string = try arena.dupe(u8, s) },
        .string => |s| .{ .string = try arena.dupe(u8, s) },
        .array => |arr| blk: {
            var new_arr = std.json.Array.init(arena);
            try new_arr.ensureTotalCapacity(arr.items.len);
            for (arr.items) |item| {
                try new_arr.append(try cloneJsonValueDepth(arena, item, depth + 1));
            }
            break :blk .{ .array = new_arr };
        },
        .object => |obj| blk: {
            var new_obj: std.json.ObjectMap = .empty;
            var it = obj.iterator();
            while (it.next()) |kv| {
                const k_dup = try arena.dupe(u8, kv.key_ptr.*);
                const v_dup = try cloneJsonValueDepth(arena, kv.value_ptr.*, depth + 1);
                try new_obj.put(arena, k_dup, v_dup);
            }
            break :blk .{ .object = new_obj };
        },
    };
}

/// Deterministically merges `overlay` (`local.jsonc`) onto `base` (`home/octoii.jsonc`).
/// JSON objects merge recursively key-by-key; arrays and scalars in `overlay` replace `base`.
pub fn mergeJsonOverlay(
    arena: std.mem.Allocator,
    base: std.json.Value,
    overlay: std.json.Value,
) (error{DepthLimitExceeded} || std.mem.Allocator.Error)!std.json.Value {
    return try mergeJsonOverlayDepth(arena, base, overlay, 0);
}

fn mergeJsonOverlayDepth(
    arena: std.mem.Allocator,
    base: std.json.Value,
    overlay: std.json.Value,
    depth: usize,
) (error{DepthLimitExceeded} || std.mem.Allocator.Error)!std.json.Value {
    if (depth >= MAX_JSON_MERGE_DEPTH) return error.DepthLimitExceeded;

    if (base == .object and overlay == .object) {
        var merged: std.json.ObjectMap = .empty;
        var bit = base.object.iterator();
        while (bit.next()) |kv| {
            const k_dup = try arena.dupe(u8, kv.key_ptr.*);
            const v_dup = try cloneJsonValue(arena, kv.value_ptr.*);
            try merged.put(arena, k_dup, v_dup);
        }

        var oit = overlay.object.iterator();
        while (oit.next()) |kv| {
            if (merged.getPtr(kv.key_ptr.*)) |existing_ptr| {
                if (existing_ptr.* == .object and kv.value_ptr.* == .object) {
                    existing_ptr.* = try mergeJsonOverlayDepth(arena, existing_ptr.*, kv.value_ptr.*, depth + 1);
                } else {
                    existing_ptr.* = try cloneJsonValue(arena, kv.value_ptr.*);
                }
            } else {
                const k_dup = try arena.dupe(u8, kv.key_ptr.*);
                const v_dup = try cloneJsonValue(arena, kv.value_ptr.*);
                try merged.put(arena, k_dup, v_dup);
            }
        }
        return .{ .object = merged };
    }

    return try cloneJsonValue(arena, overlay);
}

fn isTokenIdentByte(ch: u8) bool {
    return std.ascii.isAlphanumeric(ch) or ch == '_' or ch == '-';
}

fn isBoundaryBefore(text: []const u8, idx: usize) bool {
    if (idx == 0) return true;
    return !isTokenIdentByte(text[idx - 1]);
}

fn scanTokenRun(text: []const u8, start: usize, allow_hyphen: bool) []const u8 {
    var end = start;
    while (end < text.len) : (end += 1) {
        const ch = text[end];
        if (std.ascii.isAlphanumeric(ch) or ch == '_' or (allow_hyphen and ch == '-')) continue;
        break;
    }
    return text[start..end];
}

fn containsVarInterpolation(text: []const u8, start: usize) bool {
    var i = start;
    while (i < text.len) : (i += 1) {
        const ch = text[i];
        if (ch == '"' or ch == '\'' or ch == '\n' or ch == '\r' or ch == ' ' or ch == '\t') break;
        if (ch == '$' and i + 1 < text.len and text[i + 1] == '{') return true;
    }
    return false;
}

/// Scans plaintext config or memory text for 5 classes of accidental plaintext secrets:
/// 1. `sk-...` (excluding `sk-placeholder` and `${...}` variable interpolation)
/// 2. `ghp_` / `gho_` / `github_pat_`
/// 3. `AKIA` + 16 uppercase alphanumeric characters
/// 4. `xoxb-` / `xoxp-`
/// 5. PEM private key headers (`-----BEGIN ... PRIVATE KEY-----`)
///
/// Findings never include matched secret text.
pub fn scanPlaintextSecrets(gpa: std.mem.Allocator, text: []const u8) std.mem.Allocator.Error![]SecretLeakFinding {
    var findings: std.ArrayList(SecretLeakFinding) = .empty;
    errdefer findings.deinit(gpa);

    var line: usize = 1;
    var col: usize = 1;
    var i: usize = 0;

    while (i < text.len) {
        const line_start_col = col;
        var matched_len: usize = 0;
        var found_kind: ?SecretLeakKind = null;

        // 5. PEM private key header (`-----BEGIN ... PRIVATE KEY-----` on same line)
        if (std.mem.startsWith(u8, text[i..], "-----BEGIN ")) {
            const line_end = std.mem.indexOfAnyPos(u8, text, i, "\r\n") orelse text.len;
            const line_slice = text[i..line_end];
            if (std.mem.indexOf(u8, line_slice, "PRIVATE KEY-----")) |end_rel| {
                found_kind = .private_key_pem;
                matched_len = end_rel + "PRIVATE KEY-----".len;
            }
        }

        // 1. OpenAI-style `sk-` keys (word-boundary guarded so e.g. `task-12345678` is ignored)
        if (found_kind == null and std.mem.startsWith(u8, text[i..], "sk-") and isBoundaryBefore(text, i)) {
            if (!containsVarInterpolation(text, i + "sk-".len)) {
                const tok = scanTokenRun(text, i + "sk-".len, true);
                if (tok.len >= 8) {
                    const lower_placeholder = std.ascii.startsWithIgnoreCase(tok, "placeholder");
                    if (!lower_placeholder) {
                        found_kind = .openai_key;
                        matched_len = "sk-".len + tok.len;
                    }
                }
            }
        }

        // 2. GitHub PAT / OAuth tokens (`ghp_`, `gho_`, `github_pat_`)
        if (found_kind == null and isBoundaryBefore(text, i)) {
            const gh_prefixes = [_][]const u8{ "github_pat_", "ghp_", "gho_" };
            for (gh_prefixes) |pfx| {
                if (std.mem.startsWith(u8, text[i..], pfx)) {
                    if (!containsVarInterpolation(text, i + pfx.len)) {
                        const tok = scanTokenRun(text, i + pfx.len, false);
                        if (tok.len >= 10) {
                            found_kind = .github_token;
                            matched_len = pfx.len + tok.len;
                        }
                    }
                    break;
                }
            }
        }

        // 3. AWS Access Key ID (`AKIA` + >=16 uppercase alphanumeric chars)
        if (found_kind == null and std.mem.startsWith(u8, text[i..], "AKIA") and isBoundaryBefore(text, i)) {
            var k = i + 4;
            while (k < text.len and (std.ascii.isUpper(text[k]) or std.ascii.isDigit(text[k]))) : (k += 1) {}
            if (k - (i + 4) >= 16 and (k == text.len or !isTokenIdentByte(text[k]))) {
                found_kind = .aws_access_key;
                matched_len = k - i;
            }
        }

        // 4. Slack Bot / User tokens (`xoxb-`, `xoxp-`)
        if (found_kind == null and isBoundaryBefore(text, i)) {
            const slack_prefixes = [_][]const u8{ "xoxb-", "xoxp-" };
            for (slack_prefixes) |pfx| {
                if (std.mem.startsWith(u8, text[i..], pfx)) {
                    if (!containsVarInterpolation(text, i + pfx.len)) {
                        const tok = scanTokenRun(text, i + pfx.len, true);
                        if (tok.len >= 8) {
                            found_kind = .slack_token;
                            matched_len = pfx.len + tok.len;
                        }
                    }
                    break;
                }
            }
        }

        if (found_kind) |kind| {
            try findings.append(gpa, .{
                .kind = kind,
                .line = line,
                .column = line_start_col,
                .redacted_hint = kind.redactedHint(),
            });
            i += matched_len;
            col += matched_len;
            continue;
        }

        if (text[i] == '\n') {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
        i += 1;
    }

    return try findings.toOwnedSlice(gpa);
}

pub const LoadedConfig = struct {
    arena: std.heap.ArenaAllocator,
    value: std.json.Value,
    had_home_config: bool,
    had_local_override: bool,

    pub fn deinit(self: *LoadedConfig) void {
        self.arena.deinit();
        self.* = undefined;
    }

    pub fn toJsonAlloc(self: *const LoadedConfig, gpa: std.mem.Allocator) std.mem.Allocator.Error![]u8 {
        var aw: std.Io.Writer.Allocating = .init(gpa);
        errdefer aw.deinit();
        std.json.Stringify.value(self.value, .{}, &aw.writer) catch return error.OutOfMemory;
        return try aw.toOwnedSlice();
    }
};

fn readOptionalContainedFile(
    io: std.Io,
    gpa: std.mem.Allocator,
    base_dir: std.Io.Dir,
    base_real: []const u8,
    rel_path: []const u8,
    max_bytes: usize,
) HomeError!?[]u8 {
    storage.keys.validateVolumeKey(rel_path) catch return error.InvalidKey;

    var file = base_dir.openFile(io, rel_path, .{ .mode = .read_only }) catch |err| switch (err) {
        error.FileNotFound => return null,
        error.AccessDenied, error.PermissionDenied, error.IsDir, error.SymLinkLoop => return error.Eperm,
        else => return error.IoError,
    };
    defer file.close(io);

    try verifyFileWithinRealDir(io, file, base_real);

    const st = file.stat(io) catch return error.IoError;
    if (st.kind != .file) return error.Eperm;
    if (st.size > max_bytes) return error.FileTooBig;

    const len: usize = @intCast(st.size);
    const buf = try gpa.alloc(u8, len);
    errdefer gpa.free(buf);

    var off: usize = 0;
    while (off < len) {
        const got = file.readPositionalAll(io, buf[off..], off) catch return error.IoError;
        if (got == 0) break;
        off += got;
    }
    if (off == len) return buf;
    return try gpa.realloc(buf, off);
}

fn dirRealPathNormalized(io: std.Io, gpa: std.mem.Allocator, dir: std.Io.Dir) HomeError![]u8 {
    var real_buf: [std.Io.Dir.max_path_bytes]u8 = undefined;
    const real_len = dir.realPath(io, &real_buf) catch |err| switch (err) {
        error.AccessDenied, error.PermissionDenied, error.SymLinkLoop => return error.Eperm,
        else => return error.IoError,
    };
    return core.fs_scope.normalizeAbsolute(gpa, real_buf[0..real_len]) catch |err| switch (err) {
        error.OutOfMemory => return error.OutOfMemory,
        else => return error.Eperm,
    };
}

fn isWithinNormalizedDir(base_real: []const u8, target_real: []const u8) bool {
    if (std.mem.eql(u8, base_real, "/")) {
        return target_real.len > 1 and target_real[0] == '/';
    }
    if (!std.mem.startsWith(u8, target_real, base_real)) return false;
    return target_real.len > base_real.len and target_real[base_real.len] == '/';
}

fn verifyFileWithinRealDir(io: std.Io, file: std.Io.File, base_real: []const u8) HomeError!void {
    var real_buf: [std.Io.Dir.max_path_bytes]u8 = undefined;
    const real_len = file.realPath(io, &real_buf) catch return error.Eperm;
    var tmp_stack: [std.Io.Dir.max_path_bytes]u8 = undefined;
    var fba = std.heap.FixedBufferAllocator.init(&tmp_stack);
    const target_norm = core.fs_scope.normalizeAbsolute(fba.allocator(), real_buf[0..real_len]) catch return error.Eperm;
    if (!isWithinNormalizedDir(base_real, target_norm)) {
        return error.Eperm;
    }
}

/// Loads `home/octoii.jsonc` and overlays `local.jsonc` from `octoii_dir`.
/// Missing config files default to `{}`.
/// Enforces plaintext secret scanning BEFORE parsing (`error.PlaintextSecretDetected`)
/// and rejects symlink escapes out of `octoii_dir`.
pub fn loadMergedConfig(
    io: std.Io,
    gpa: std.mem.Allocator,
    octoii_dir: std.Io.Dir,
) HomeError!LoadedConfig {
    const octoii_real = try dirRealPathNormalized(io, gpa, octoii_dir);
    defer gpa.free(octoii_real);

    const raw_home_opt = try readOptionalContainedFile(io, gpa, octoii_dir, octoii_real, "home/octoii.jsonc", MAX_CONFIG_FILE_BYTES);
    defer if (raw_home_opt) |b| gpa.free(b);

    const raw_local_opt = try readOptionalContainedFile(io, gpa, octoii_dir, octoii_real, "local.jsonc", MAX_CONFIG_FILE_BYTES);
    defer if (raw_local_opt) |b| gpa.free(b);

    if (raw_home_opt) |raw_home| {
        const leaks = try scanPlaintextSecrets(gpa, raw_home);
        defer gpa.free(leaks);
        if (leaks.len > 0) return error.PlaintextSecretDetected;
    }
    if (raw_local_opt) |raw_local| {
        const leaks = try scanPlaintextSecrets(gpa, raw_local);
        defer gpa.free(leaks);
        if (leaks.len > 0) return error.PlaintextSecretDetected;
    }

    var arena_state = std.heap.ArenaAllocator.init(gpa);
    errdefer arena_state.deinit();
    const aa = arena_state.allocator();

    const home_val = try parseJsoncObject(aa, raw_home_opt orelse "{}");
    const local_val = try parseJsoncObject(aa, raw_local_opt orelse "{}");

    const merged = mergeJsonOverlay(aa, home_val, local_val) catch |err| switch (err) {
        error.DepthLimitExceeded => return error.InvalidConfig,
        error.OutOfMemory => return error.OutOfMemory,
    };

    return .{
        .arena = arena_state,
        .value = merged,
        .had_home_config = raw_home_opt != null,
        .had_local_override = raw_local_opt != null,
    };
}

fn parseJsoncObject(arena: std.mem.Allocator, raw: []const u8) HomeError!std.json.Value {
    const trimmed = std.mem.trim(u8, raw, " \t\r\n");
    const src = if (trimmed.len == 0) "{}" else raw;
    const stripped = try stripJsonc(arena, src);
    const stripped_trimmed = std.mem.trim(u8, stripped, " \t\r\n");
    const json_src = if (stripped_trimmed.len == 0) "{}" else stripped;
    const parsed = try std.json.parseFromSliceLeaky(std.json.Value, arena, json_src, .{});
    if (parsed != .object) return error.InvalidConfig;
    return parsed;
}

pub const MemoryIndex = struct {
    content: []u8,
    lines_included: usize,
    total_bytes: u64,
    truncated: bool,

    pub fn deinit(self: *MemoryIndex, gpa: std.mem.Allocator) void {
        gpa.free(self.content);
        self.* = undefined;
    }
};

/// Reads `<home_dir>/MEMORY.md` frozen at startup:
/// - Returns `null` if `MEMORY.md` does not exist.
/// - Rejects any symlink escaping `home_dir` (`error.Eperm`).
/// - Truncates to at most `MAX_MEMORY_INDEX_LINES` (150) AND `MAX_MEMORY_INDEX_BYTES` (8192),
///   snapping cleanly to a valid UTF-8 character boundary.
pub fn readFrozenMemoryIndex(
    io: std.Io,
    gpa: std.mem.Allocator,
    home_dir: std.Io.Dir,
) HomeError!?MemoryIndex {
    const home_real = try dirRealPathNormalized(io, gpa, home_dir);
    defer gpa.free(home_real);

    // Pre-open realpath containment check + post-open FD realpath check block symlink escape and swaps.
    const target_real = home_dir.realPathFileAlloc(io, "MEMORY.md", gpa) catch |err| switch (err) {
        error.FileNotFound => return null,
        error.AccessDenied, error.PermissionDenied, error.SymLinkLoop => return error.Eperm,
        else => return error.IoError,
    };
    defer gpa.free(target_real);

    const target_norm = core.fs_scope.normalizeAbsolute(gpa, target_real) catch return error.Eperm;
    defer gpa.free(target_norm);
    if (!isWithinNormalizedDir(home_real, target_norm)) return error.Eperm;

    var file = home_dir.openFile(io, "MEMORY.md", .{ .mode = .read_only }) catch |err| switch (err) {
        error.FileNotFound => return null,
        error.AccessDenied, error.PermissionDenied, error.IsDir, error.SymLinkLoop => return error.Eperm,
        else => return error.IoError,
    };
    defer file.close(io);

    try verifyFileWithinRealDir(io, file, home_real);

    const st = file.stat(io) catch return error.IoError;
    if (st.kind != .file) return error.Eperm;
    if (st.size > MAX_MEMORY_FILE_BYTES) return error.FileTooBig;

    const to_read: usize = @min(@as(usize, @intCast(st.size)), MAX_MEMORY_INDEX_BYTES + 4);
    const raw = try gpa.alloc(u8, to_read);
    defer gpa.free(raw);

    var read_len: usize = 0;
    while (read_len < to_read) {
        const got = file.readPositionalAll(io, raw[read_len..], read_len) catch return error.IoError;
        if (got == 0) break;
        read_len += got;
    }

    const slice = raw[0..read_len];
    const cut = computeFrozenMemoryCut(slice, MAX_MEMORY_INDEX_LINES, MAX_MEMORY_INDEX_BYTES);
    const frozen = try gpa.dupe(u8, slice[0..cut.end_byte]);

    return .{
        .content = frozen,
        .lines_included = cut.lines_included,
        .total_bytes = st.size,
        .truncated = cut.end_byte < st.size,
    };
}

fn computeFrozenMemoryCut(slice: []const u8, max_lines: usize, max_bytes: usize) struct {
    end_byte: usize,
    lines_included: usize,
} {
    if (slice.len == 0) return .{ .end_byte = 0, .lines_included = 0 };

    const byte_cap = @min(slice.len, max_bytes);
    // Count line endings cleanly up to `max_lines` within `byte_cap`.
    var i: usize = 0;
    var lines: usize = 0;
    var line_cut = byte_cap;
    while (i < byte_cap) {
        const cp_len = utf8SeqLenAt(slice, i);
        if (i + cp_len > byte_cap) {
            line_cut = i;
            break;
        }
        if (slice[i] == '\n') {
            lines += 1;
            if (lines >= max_lines) {
                line_cut = i + 1;
                break;
            }
        }
        i += cp_len;
    }
    if (lines < max_lines and line_cut == byte_cap and byte_cap > 0 and slice[line_cut - 1] != '\n') {
        lines += 1;
    }

    // Ensure clean UTF-8 boundary even when invalid sequences are absent/present.
    const safe_end = floorUtf8Boundary(slice[0..line_cut]);
    return .{ .end_byte = safe_end, .lines_included = lines };
}

fn utf8SeqLenAt(slice: []const u8, idx: usize) usize {
    const seq = std.unicode.utf8ByteSequenceLength(slice[idx]) catch return 1;
    if (idx + seq > slice.len) return 1;
    return seq;
}

fn floorUtf8Boundary(slice: []const u8) usize {
    if (slice.len == 0) return 0;
    var end = slice.len;
    var back: usize = 0;
    while (end > 0 and back < 4) : (back += 1) {
        const b = slice[end - 1];
        if ((b & 0x80) == 0) return end; // ASCII byte ends a valid codepoint
        if ((b & 0xc0) == 0xc0) {
            // Leading UTF-8 byte at `end - 1`
            const expected = std.unicode.utf8ByteSequenceLength(b) catch return end - 1;
            if (expected == slice.len - (end - 1)) return slice.len;
            return end - 1;
        }
        end -= 1;
    }
    return slice.len;
}

/// Discovers `skills/<name>/SKILL.md` under `home_dir`, validates each relative path via
/// `storage.keys.validateVolumeKey`, rejects symlink escapes, and sorts lexicographically.
pub fn listSkillPaths(
    io: std.Io,
    gpa: std.mem.Allocator,
    home_dir: std.Io.Dir,
) HomeError![][]u8 {
    const home_real = try dirRealPathNormalized(io, gpa, home_dir);
    defer gpa.free(home_real);

    var skills_dir = home_dir.openDir(io, "skills", .{ .iterate = true, .follow_symlinks = false }) catch |err| switch (err) {
        error.FileNotFound => return try gpa.alloc([]u8, 0),
        error.AccessDenied, error.PermissionDenied, error.NotDir, error.SymLinkLoop => return error.Eperm,
        else => return error.IoError,
    };
    defer skills_dir.close(io);

    const skills_real = try dirRealPathNormalized(io, gpa, skills_dir);
    defer gpa.free(skills_real);
    if (!isWithinNormalizedDir(home_real, skills_real)) return error.Eperm;

    var list: std.ArrayList([]u8) = .empty;
    errdefer {
        for (list.items) |p| gpa.free(p);
        list.deinit(gpa);
    }

    var it = skills_dir.iterate();
    while (it.next(io) catch return error.IoError) |entry| {
        if (entry.kind != .directory) continue;
        if (entry.name.len == 0 or entry.name[0] == '.') continue;

        const rel = try std.fmt.allocPrint(gpa, "skills/{s}/SKILL.md", .{entry.name});
        errdefer gpa.free(rel);
        storage.keys.validateVolumeKey(rel) catch {
            gpa.free(rel);
            continue;
        };

        var f = home_dir.openFile(io, rel, .{ .mode = .read_only }) catch |err| switch (err) {
            error.FileNotFound, error.IsDir => {
                gpa.free(rel);
                continue;
            },
            error.AccessDenied, error.PermissionDenied, error.SymLinkLoop => return error.Eperm,
            else => return error.IoError,
        };
        defer f.close(io);
        try verifyFileWithinRealDir(io, f, home_real);
        const st = f.stat(io) catch return error.IoError;
        if (st.kind != .file) {
            gpa.free(rel);
            continue;
        }

        try list.append(gpa, rel);
    }

    sortLexicographical(list.items);
    return try list.toOwnedSlice(gpa);
}

/// Discovers `memory/<topic>.md` files under `home_dir`, validates keys via
/// `storage.keys.validateVolumeKey`, rejects symlink escapes, and sorts lexicographically.
pub fn listMemoryTopics(
    io: std.Io,
    gpa: std.mem.Allocator,
    home_dir: std.Io.Dir,
) HomeError![][]u8 {
    const home_real = try dirRealPathNormalized(io, gpa, home_dir);
    defer gpa.free(home_real);

    var mem_dir = home_dir.openDir(io, "memory", .{ .iterate = true, .follow_symlinks = false }) catch |err| switch (err) {
        error.FileNotFound => return try gpa.alloc([]u8, 0),
        error.AccessDenied, error.PermissionDenied, error.NotDir, error.SymLinkLoop => return error.Eperm,
        else => return error.IoError,
    };
    defer mem_dir.close(io);

    const mem_real = try dirRealPathNormalized(io, gpa, mem_dir);
    defer gpa.free(mem_real);
    if (!isWithinNormalizedDir(home_real, mem_real)) return error.Eperm;

    var list: std.ArrayList([]u8) = .empty;
    errdefer {
        for (list.items) |p| gpa.free(p);
        list.deinit(gpa);
    }

    var it = mem_dir.iterate();
    while (it.next(io) catch return error.IoError) |entry| {
        if (entry.name.len == 0 or entry.name[0] == '.') continue;
        if (!std.mem.endsWith(u8, entry.name, ".md")) continue;

        const rel = try std.fmt.allocPrint(gpa, "memory/{s}", .{entry.name});
        errdefer gpa.free(rel);
        storage.keys.validateVolumeKey(rel) catch {
            gpa.free(rel);
            continue;
        };

        var f = home_dir.openFile(io, rel, .{ .mode = .read_only }) catch |err| switch (err) {
            error.FileNotFound, error.IsDir => {
                gpa.free(rel);
                continue;
            },
            error.AccessDenied, error.PermissionDenied, error.SymLinkLoop => return error.Eperm,
            else => return error.IoError,
        };
        defer f.close(io);
        try verifyFileWithinRealDir(io, f, home_real);
        const st = f.stat(io) catch return error.IoError;
        if (st.kind != .file) {
            gpa.free(rel);
            continue;
        }

        try list.append(gpa, rel);
    }

    sortLexicographical(list.items);
    return try list.toOwnedSlice(gpa);
}

pub fn freeStringList(gpa: std.mem.Allocator, list: [][]u8) void {
    for (list) |s| gpa.free(s);
    gpa.free(list);
}

fn sortLexicographical(items: [][]u8) void {
    std.sort.block([]u8, items, {}, struct {
        fn lessThan(_: void, a: []u8, b: []u8) bool {
            return std.mem.order(u8, a, b) == .lt;
        }
    }.lessThan);
}

test "stripJsonc preserves URLs and escaped quotes while stripping comments and trailing commas" {
    const gpa = std.testing.allocator;
    const raw =
        \\{
        \\  // top-level comment
        \\  "endpoint": "https://api.openai.com/v1/*not-comment*/",
        \\  "quoted": "hello \"world\", // stay",
        \\  /* block comment */
        \\  "items": [1, 2, /* c */], // trailing comma after comment
        \\}
    ;

    const stripped = try stripJsonc(gpa, raw);
    defer gpa.free(stripped);

    const parsed = try std.json.parseFromSlice(std.json.Value, gpa, stripped, .{});
    defer parsed.deinit();

    const obj = parsed.value.object;
    try std.testing.expectEqualStrings("https://api.openai.com/v1/*not-comment*/", obj.get("endpoint").?.string);
    try std.testing.expectEqualStrings("hello \"world\", // stay", obj.get("quoted").?.string);
    try std.testing.expectEqual(@as(usize, 2), obj.get("items").?.array.items.len);
}

test "fuzz stripJsonc never panics or leaks on arbitrary input" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            if (stripJsonc(std.testing.allocator, buf[0..n])) |out| {
                std.testing.allocator.free(out);
            } else |_| {}
        }
    }.testOne, .{});
}

test "scanPlaintextSecrets catches all 5 secret classes without false positives on placeholders or echoing secrets" {
    const gpa = std.testing.allocator;

    const clean =
        \\{
        \\  "key": "sk-placeholder-not-real",
        \\  "env_key": "${MY_API_KEY}",
        \\  "interp": "sk-${OPENAI_KEY}",
        \\  "task": "task-1234567890"
        \\}
    ;
    const clean_findings = try scanPlaintextSecrets(gpa, clean);
    defer gpa.free(clean_findings);
    try std.testing.expectEqual(@as(usize, 0), clean_findings.len);

    const leaked =
        \\# line 1
        \\openai = "sk-live9876543210abcd"
        \\gh = "ghp_0123456789abcdef"
        \\gh2 = "github_pat_ABCDEFGHIJKLMNOP"
        \\aws = "AKIAIOSFODNN7EXAMPLE"
        \\slack = "xoxb-1234567890-abcdef"
        \\-----BEGIN RSA PRIVATE KEY-----
    ;
    const findings = try scanPlaintextSecrets(gpa, leaked);
    defer gpa.free(findings);

    try std.testing.expectEqual(@as(usize, 6), findings.len);
    try std.testing.expectEqual(SecretLeakKind.openai_key, findings[0].kind);
    try std.testing.expectEqual(@as(usize, 2), findings[0].line);
    try std.testing.expectEqual(SecretLeakKind.github_token, findings[1].kind);
    try std.testing.expectEqual(SecretLeakKind.github_token, findings[2].kind);
    try std.testing.expectEqual(SecretLeakKind.aws_access_key, findings[3].kind);
    try std.testing.expectEqual(SecretLeakKind.slack_token, findings[4].kind);
    try std.testing.expectEqual(SecretLeakKind.private_key_pem, findings[5].kind);

    // Ensure redacted_hint never echoes secret bytes
    for (findings) |f| {
        try std.testing.expect(std.mem.indexOf(u8, f.redacted_hint, "9876543210") == null);
        try std.testing.expect(std.mem.indexOf(u8, f.redacted_hint, "IOSFODNN7EXAMPLE") == null);
    }
}

test "loadMergedConfig merges JSONC overlay, rejects leaked secrets, readFrozenMemoryIndex enforces caps & symlink defense, and lists skills/memory" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    try tmp.dir.createDirPath(io, "home/skills/deploy");
    try tmp.dir.createDirPath(io, "home/skills/audit");
    try tmp.dir.createDirPath(io, "home/memory");
    try tmp.dir.createDirPath(io, "outside");

    try tmp.dir.writeFile(io, .{
        .sub_path = "home/octoii.jsonc",
        .data =
        \\{
        \\  // synced defaults
        \\  "proxy": { "url": "https://synced.example.com", "timeout_ms": 5000, },
        \\  "tags": ["a", "b"],
        \\}
        ,
    });
    try tmp.dir.writeFile(io, .{
        .sub_path = "local.jsonc",
        .data =
        \\{
        \\  "proxy": { "url": "http://127.0.0.1:8080" },
        \\  "tags": ["local-only"],
        \\}
        ,
    });

    var loaded = try loadMergedConfig(io, gpa, tmp.dir);
    defer loaded.deinit();
    try std.testing.expect(loaded.had_home_config);
    try std.testing.expect(loaded.had_local_override);

    const proxy_obj = loaded.value.object.get("proxy").?.object;
    try std.testing.expectEqualStrings("http://127.0.0.1:8080", proxy_obj.get("url").?.string);
    try std.testing.expectEqual(@as(i64, 5000), proxy_obj.get("timeout_ms").?.integer);
    try std.testing.expectEqual(@as(usize, 1), loaded.value.object.get("tags").?.array.items.len);
    try std.testing.expectEqualStrings("local-only", loaded.value.object.get("tags").?.array.items[0].string);

    // Leaked plaintext secret refuses config loading
    try tmp.dir.writeFile(io, .{
        .sub_path = "local.jsonc",
        .data = "{ \"api_key\": \"sk-secret1234567890\" }",
    });
    try std.testing.expectError(error.PlaintextSecretDetected, loadMergedConfig(io, gpa, tmp.dir));

    var home_dir = try tmp.dir.openDir(io, "home", .{ .iterate = true });
    defer home_dir.close(io);

    // Missing MEMORY.md -> null
    try std.testing.expectEqual(@as(?MemoryIndex, null), try readFrozenMemoryIndex(io, gpa, home_dir));

    // >150 lines & UTF-8 boundary test
    var long_mem: std.Io.Writer.Allocating = .init(gpa);
    defer long_mem.deinit();
    for (0..200) |idx| {
        try long_mem.writer.print("line-{d}: 你好世界\n", .{idx});
    }
    try home_dir.writeFile(io, .{ .sub_path = "MEMORY.md", .data = long_mem.written() });
    var mem_idx = (try readFrozenMemoryIndex(io, gpa, home_dir)).?;
    defer mem_idx.deinit(gpa);
    try std.testing.expect(mem_idx.truncated);
    try std.testing.expectEqual(@as(usize, MAX_MEMORY_INDEX_LINES), mem_idx.lines_included);
    try std.testing.expect(mem_idx.content.len <= MAX_MEMORY_INDEX_BYTES);
    try std.testing.expect(std.unicode.utf8ValidateSlice(mem_idx.content));

    // >8192 bytes UTF-8 multi-byte boundary cut
    var utf8_big: std.Io.Writer.Allocating = .init(gpa);
    defer utf8_big.deinit();
    // 3-byte UTF-8 char '中' repeated 3000 times = 9000 bytes on 1 line
    for (0..3000) |_| try utf8_big.writer.writeAll("中");
    try home_dir.writeFile(io, .{ .sub_path = "MEMORY.md", .data = utf8_big.written() });
    var utf8_idx = (try readFrozenMemoryIndex(io, gpa, home_dir)).?;
    defer utf8_idx.deinit(gpa);
    try std.testing.expect(utf8_idx.truncated);
    try std.testing.expect(utf8_idx.content.len <= MAX_MEMORY_INDEX_BYTES);
    try std.testing.expect(std.unicode.utf8ValidateSlice(utf8_idx.content));

    // Symlink escape out of home_dir blocked with error.Eperm
    const outside_secret = try tmp.dir.realPathFileAlloc(io, "outside", gpa);
    defer gpa.free(outside_secret);
    const out_file = try std.fmt.allocPrint(gpa, "{s}/escape.md", .{outside_secret});
    defer gpa.free(out_file);
    try tmp.dir.writeFile(io, .{ .sub_path = "outside/escape.md", .data = "OUTSIDE_SECRET" });
    try home_dir.deleteFile(io, "MEMORY.md");
    try home_dir.symLink(io, out_file, "MEMORY.md", .{});
    try std.testing.expectError(error.Eperm, readFrozenMemoryIndex(io, gpa, home_dir));

    // Skills and memory discovery sorted lexicographically
    try home_dir.writeFile(io, .{ .sub_path = "skills/deploy/SKILL.md", .data = "# deploy" });
    try home_dir.writeFile(io, .{ .sub_path = "skills/audit/SKILL.md", .data = "# audit" });
    try home_dir.writeFile(io, .{ .sub_path = "memory/zig.md", .data = "# zig" });
    try home_dir.writeFile(io, .{ .sub_path = "memory/architecture.md", .data = "# arch" });

    const skills = try listSkillPaths(io, gpa, home_dir);
    defer freeStringList(gpa, skills);
    try std.testing.expectEqual(@as(usize, 2), skills.len);
    try std.testing.expectEqualStrings("skills/audit/SKILL.md", skills[0]);
    try std.testing.expectEqualStrings("skills/deploy/SKILL.md", skills[1]);

    const topics = try listMemoryTopics(io, gpa, home_dir);
    defer freeStringList(gpa, topics);
    try std.testing.expectEqual(@as(usize, 2), topics.len);
    try std.testing.expectEqualStrings("memory/architecture.md", topics[0]);
    try std.testing.expectEqualStrings("memory/zig.md", topics[1]);
}
