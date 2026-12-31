//! Pure portable ACP v2 wire protocol types, JSON-RPC 2.0 envelope codec,
//! and strict schema-aligned validation.
//! Reference: packages/acp/schemas/acp-v2.schema.json and meta.json.
const std = @import("std");
const Allocator = std.mem.Allocator;
const V = std.json.Value;
const Text = []const u8;
const eql = std.mem.eql;

pub const protocol_version: u16 = 2;
pub const max_json_bytes: usize = 16 * 1024 * 1024;
pub const max_json_depth: usize = 64;
pub const max_json_tokens: usize = 262_144;
pub const min_safe_int: i64 = -9_007_199_254_740_991;
pub const max_safe_int: i64 = 9_007_199_254_740_991;

pub const methods = struct {
    // Agent methods
    pub const initialize = "initialize";
    pub const session_new = "session/new";
    pub const session_resume = "session/resume";
    pub const session_list = "session/list";
    pub const session_close = "session/close";
    pub const session_delete = "session/delete";
    pub const session_options = "session/options";
    pub const session_set_config_option = "session/set_config_option";
    pub const session_set_title = "session/set_title";
    pub const session_prompt = "session/prompt";
    pub const session_cancel = "session/cancel";
    pub const tool_call_cancel = "tool_call/cancel";
    pub const terminal_cancel = "terminal/cancel";
    pub const auth_status = "auth/status";
    pub const auth_login = "auth/login";
    pub const auth_logout = "auth/logout";

    // Client methods
    pub const session_update = "session/update";
    pub const session_request_permission = "session/request_permission";
    pub const elicitation_create = "elicitation/create";
    pub const elicitation_complete = "elicitation/complete";
    pub const auth_status_update = "auth/status_update";

    // Protocol methods
    pub const cancel_request = "$/cancel_request";
};

pub const ErrorCode = struct {
    pub const parse_error: i32 = -32700;
    pub const invalid_request: i32 = -32600;
    pub const method_not_found: i32 = -32601;
    pub const invalid_params: i32 = -32602;
    pub const internal_error: i32 = -32603;
    pub const request_cancelled: i32 = -32800;
    pub const auth_required: i32 = -32000;
    pub const resource_not_found: i32 = -32002;
    pub const unsupported_protocol_version: i32 = -32022;
};

pub const Empty = struct {};

pub const RequestId = union(enum) {
    integer: i64,
    string: Text,

    pub fn eqlId(self: RequestId, other: RequestId) bool {
        return switch (self) {
            .integer => |n| other == .integer and other.integer == n,
            .string => |s| other == .string and eql(u8, other.string, s),
        };
    }

    pub fn clone(self: RequestId, a: Allocator) !RequestId {
        return switch (self) {
            .integer => |n| .{ .integer = n },
            .string => |s| .{ .string = try a.dupe(u8, s) },
        };
    }

    pub fn toJson(self: RequestId) V {
        return switch (self) {
            .integer => |n| .{ .integer = n },
            .string => |s| .{ .string = s },
        };
    }

    pub fn fromJson(val: V) !RequestId {
        return switch (val) {
            .integer => |n| {
                if (n < min_safe_int or n > max_safe_int) return error.InvalidRequest;
                return .{ .integer = n };
            },
            .string => |s| .{ .string = s },
            else => error.InvalidRequest,
        };
    }
};

pub const RpcError = struct {
    code: i32,
    message: Text,
    data: ?V = null,

    pub fn unsupportedVersion(a: Allocator, requested: u16) !RpcError {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "requested", .{ .integer = requested });
        var supported = std.json.Array.init(a);
        try supported.append(.{ .integer = protocol_version });
        try obj.put(a, "supported", .{ .array = supported });
        return .{
            .code = ErrorCode.unsupported_protocol_version,
            .message = "Unsupported protocol version",
            .data = .{ .object = obj },
        };
    }

    pub fn sessionNotFound(a: Allocator, session_id: Text) !RpcError {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = session_id });
        return .{
            .code = ErrorCode.resource_not_found,
            .message = "Session not found",
            .data = .{ .object = obj },
        };
    }

    pub fn toJson(self: RpcError, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "code", .{ .integer = self.code });
        try obj.put(a, "message", .{ .string = self.message });
        if (self.data) |d| try obj.put(a, "data", d);
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !RpcError {
        if (val != .object) return error.InvalidRequest;
        const code_v = val.object.get("code") orelse return error.InvalidRequest;
        if (code_v != .integer) return error.InvalidRequest;
        const code = std.math.cast(i32, code_v.integer) orelse return error.InvalidRequest;
        const msg_v = val.object.get("message") orelse return error.InvalidRequest;
        if (msg_v != .string) return error.InvalidRequest;
        const data = if (val.object.get("data")) |d| (if (d == .null) null else d) else null;
        return .{ .code = code, .message = msg_v.string, .data = data };
    }
};

pub const Message = union(enum) {
    request: struct {
        id: RequestId,
        method: Text,
        params: ?V = null,
    },
    notification: struct {
        method: Text,
        params: ?V = null,
    },
    response: struct {
        id: RequestId,
        result: V,
    },
    err: struct {
        id: ?RequestId,
        @"error": RpcError,
    },
};

/// Bounds-checks JSON depth, token count, and byte length before building a Value tree.
pub fn checkJsonBounds(a: Allocator, bytes: []const u8, max_bytes: usize, max_tokens: usize) !void {
    if (bytes.len == 0 or bytes.len > max_bytes) return error.ParseError;
    if (!std.unicode.utf8ValidateSlice(bytes)) return error.ParseError;
    var scanner = std.json.Scanner.initCompleteInput(a, bytes);
    defer scanner.deinit();
    var depth: usize = 0;
    var tokens: usize = 0;
    while (true) {
        const tok = scanner.next() catch return error.ParseError;
        tokens += 1;
        if (tokens > max_tokens) return error.ParseError;
        switch (tok) {
            .object_begin, .array_begin => {
                depth += 1;
                if (depth > max_json_depth) return error.ParseError;
            },
            .object_end, .array_end => {
                if (depth == 0) return error.ParseError;
                depth -= 1;
            },
            .end_of_document => return,
            else => {},
        }
    }
}

/// Parses a single JSON-RPC 2.0 frame into an arena-owned `Message`.
pub fn decodeMessage(a: Allocator, bytes: []const u8) !Message {
    try checkJsonBounds(a, bytes, max_json_bytes, max_json_tokens);
    const root = std.json.parseFromSliceLeaky(V, a, bytes, .{
        .allocate = .alloc_always,
        .duplicate_field_behavior = .@"error",
    }) catch return error.ParseError;
    if (root != .object) return error.InvalidRequest;
    const obj = root.object;
    const ver = obj.get("jsonrpc") orelse return error.InvalidRequest;
    if (ver != .string or !eql(u8, ver.string, "2.0")) return error.InvalidRequest;

    const has_method = obj.contains("method");
    const has_result = obj.contains("result");
    const has_error = obj.contains("error");
    const id_val = obj.get("id");

    if (has_method) {
        if (has_result or has_error) return error.InvalidRequest;
        const m = obj.get("method").?;
        if (m != .string or m.string.len == 0) return error.InvalidRequest;
        const params = obj.get("params");
        if (params) |p| {
            if (p != .object and p != .array and p != .null) return error.InvalidRequest;
        }
        if (id_val) |iv| {
            if (iv == .null) return error.InvalidRequest;
            return .{ .request = .{
                .id = try RequestId.fromJson(iv),
                .method = m.string,
                .params = if (params) |p| (if (p == .null) null else p) else null,
            } };
        }
        return .{ .notification = .{
            .method = m.string,
            .params = if (params) |p| (if (p == .null) null else p) else null,
        } };
    }

    if (has_result and has_error) return error.InvalidRequest;
    if (has_result) {
        const iv = id_val orelse return error.InvalidRequest;
        if (iv == .null) return error.InvalidRequest;
        return .{ .response = .{
            .id = try RequestId.fromJson(iv),
            .result = obj.get("result").?,
        } };
    }
    if (has_error) {
        const parsed_id: ?RequestId = if (id_val) |iv| (if (iv == .null) null else try RequestId.fromJson(iv)) else null;
        return .{ .err = .{
            .id = parsed_id,
            .@"error" = try RpcError.fromJson(obj.get("error").?),
        } };
    }
    return error.InvalidRequest;
}

pub fn encodeRequest(a: Allocator, id: RequestId, method: Text, params: ?V) ![]u8 {
    var obj: std.json.ObjectMap = .empty;
    try obj.put(a, "jsonrpc", .{ .string = "2.0" });
    try obj.put(a, "id", id.toJson());
    try obj.put(a, "method", .{ .string = method });
    if (params) |p| try obj.put(a, "params", p);
    return std.json.Stringify.valueAlloc(a, V{ .object = obj }, .{});
}

pub fn encodeNotification(a: Allocator, method: Text, params: ?V) ![]u8 {
    var obj: std.json.ObjectMap = .empty;
    try obj.put(a, "jsonrpc", .{ .string = "2.0" });
    try obj.put(a, "method", .{ .string = method });
    if (params) |p| try obj.put(a, "params", p);
    return std.json.Stringify.valueAlloc(a, V{ .object = obj }, .{});
}

pub fn encodeResponse(a: Allocator, id: RequestId, result: V) ![]u8 {
    var obj: std.json.ObjectMap = .empty;
    try obj.put(a, "jsonrpc", .{ .string = "2.0" });
    try obj.put(a, "id", id.toJson());
    try obj.put(a, "result", result);
    return std.json.Stringify.valueAlloc(a, V{ .object = obj }, .{});
}

pub fn encodeError(a: Allocator, id: ?RequestId, err: RpcError) ![]u8 {
    var obj: std.json.ObjectMap = .empty;
    try obj.put(a, "jsonrpc", .{ .string = "2.0" });
    try obj.put(a, "id", if (id) |v| v.toJson() else .null);
    try obj.put(a, "error", try err.toJson(a));
    return std.json.Stringify.valueAlloc(a, V{ .object = obj }, .{});
}

/// Tri-state patch field used in ACP v2 updates (omit vs explicit null vs value).
pub fn Patch(comptime T: type) type {
    return union(enum) {
        omit,
        clear,
        set: T,
    };
}

// ---------------------------------------------------------------------------
// Core ACP v2 data structures
// ---------------------------------------------------------------------------

pub const Implementation = struct {
    name: Text,
    version: Text,
    title: ?Text = null,

    pub fn toJson(self: Implementation, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "name", .{ .string = self.name });
        try obj.put(a, "version", .{ .string = self.version });
        if (self.title) |t| try obj.put(a, "title", .{ .string = t });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !Implementation {
        if (val != .object) return error.InvalidParams;
        const name = try reqStr(val.object, "name");
        const version = try reqStr(val.object, "version");
        const title = try optStr(val.object, "title");
        return .{ .name = name, .version = version, .title = title };
    }
};

pub const PromptCapabilities = struct {
    image: bool = false,
    audio: bool = false,
    embedded_context: bool = false,

    pub fn toJson(self: PromptCapabilities, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.image) try obj.put(a, "image", .{ .object = .empty });
        if (self.audio) try obj.put(a, "audio", .{ .object = .empty });
        if (self.embedded_context) try obj.put(a, "embeddedContext", .{ .object = .empty });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !PromptCapabilities {
        if (val != .object) return error.InvalidParams;
        return .{
            .image = hasObject(val.object, "image"),
            .audio = hasObject(val.object, "audio"),
            .embedded_context = hasObject(val.object, "embeddedContext"),
        };
    }
};

pub const McpCapabilities = struct {
    stdio: bool = false,
    http: bool = false,

    pub fn toJson(self: McpCapabilities, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.stdio) try obj.put(a, "stdio", .{ .object = .empty });
        if (self.http) try obj.put(a, "http", .{ .object = .empty });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !McpCapabilities {
        if (val != .object) return error.InvalidParams;
        return .{
            .stdio = hasObject(val.object, "stdio"),
            .http = hasObject(val.object, "http"),
        };
    }
};

pub const SessionCapabilities = struct {
    prompt: ?PromptCapabilities = null,
    mcp: ?McpCapabilities = null,
    delete: bool = false,
    options: bool = false,
    title: bool = false,

    pub fn toJson(self: SessionCapabilities, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.prompt) |p| try obj.put(a, "prompt", try p.toJson(a));
        if (self.mcp) |m| {
            if (m.stdio or m.http) try obj.put(a, "mcp", try m.toJson(a));
        }
        if (self.delete) try obj.put(a, "delete", .{ .object = .empty });
        if (self.options) try obj.put(a, "options", .{ .object = .empty });
        if (self.title) try obj.put(a, "title", .{ .object = .empty });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !SessionCapabilities {
        if (val != .object) return error.InvalidParams;
        const prompt: ?PromptCapabilities = if (val.object.get("prompt")) |pv|
            (if (pv == .null) null else try PromptCapabilities.fromJson(pv))
        else
            null;
        const mcp: ?McpCapabilities = if (val.object.get("mcp")) |mv|
            (if (mv == .null) null else try McpCapabilities.fromJson(mv))
        else
            null;
        return .{
            .prompt = prompt,
            .mcp = mcp,
            .delete = hasObject(val.object, "delete"),
            .options = hasObject(val.object, "options"),
            .title = hasObject(val.object, "title"),
        };
    }
};

pub const AgentAuthCapabilities = struct {
    status: bool = false,

    pub fn toJson(self: AgentAuthCapabilities, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.status) try obj.put(a, "status", .{ .object = .empty });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !AgentAuthCapabilities {
        if (val != .object) return error.InvalidParams;
        return .{ .status = hasObject(val.object, "status") };
    }
};

pub const AgentCapabilities = struct {
    session: ?SessionCapabilities = null,
    auth: ?AgentAuthCapabilities = null,

    pub fn toJson(self: AgentCapabilities, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.session) |s| try obj.put(a, "session", try s.toJson(a));
        if (self.auth) |au| {
            if (au.status) try obj.put(a, "auth", try au.toJson(a));
        }
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !AgentCapabilities {
        if (val != .object) return error.InvalidParams;
        const session: ?SessionCapabilities = if (val.object.get("session")) |sv|
            (if (sv == .null) null else try SessionCapabilities.fromJson(sv))
        else
            null;
        const auth: ?AgentAuthCapabilities = if (val.object.get("auth")) |av|
            (if (av == .null) null else try AgentAuthCapabilities.fromJson(av))
        else
            null;
        return .{ .session = session, .auth = auth };
    }
};

pub const ClientCapabilities = struct {
    auth_terminal: bool = false,
    elicitation_form: bool = false,
    elicitation_url: bool = false,

    pub fn toJson(self: ClientCapabilities, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.auth_terminal) {
            var au: std.json.ObjectMap = .empty;
            try au.put(a, "terminal", .{ .object = .empty });
            try obj.put(a, "auth", .{ .object = au });
        }
        if (self.elicitation_form or self.elicitation_url) {
            var el: std.json.ObjectMap = .empty;
            if (self.elicitation_form) try el.put(a, "form", .{ .object = .empty });
            if (self.elicitation_url) try el.put(a, "url", .{ .object = .empty });
            try obj.put(a, "elicitation", .{ .object = el });
        }
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !ClientCapabilities {
        if (val != .object) return error.InvalidParams;
        var out: ClientCapabilities = .{};
        if (val.object.get("auth")) |av| {
            if (av == .object) out.auth_terminal = hasObject(av.object, "terminal");
        }
        if (val.object.get("elicitation")) |ev| {
            if (ev == .object) {
                out.elicitation_form = hasObject(ev.object, "form");
                out.elicitation_url = hasObject(ev.object, "url");
            }
        }
        return out;
    }
};

pub const AuthMethod = struct {
    pub const Kind = enum { agent, terminal, other };

    kind: Kind = .agent,
    method_id: Text,
    name: Text,
    description: ?Text = null,
    other_type: ?Text = null,
    raw_object: ?V = null,

    pub fn toJson(self: AuthMethod, a: Allocator) !V {
        if (self.kind == .other) {
            if (self.raw_object) |raw| {
                if (raw == .object) {
                    var copy: std.json.ObjectMap = .empty;
                    var it = raw.object.iterator();
                    while (it.next()) |e| try copy.put(a, e.key_ptr.*, e.value_ptr.*);
                    return .{ .object = copy };
                }
            }
        }
        var obj: std.json.ObjectMap = .empty;
        const kind_str: Text = switch (self.kind) {
            .agent => "agent",
            .terminal => "terminal",
            .other => self.other_type orelse "_unknown",
        };
        try obj.put(a, "type", .{ .string = kind_str });
        try obj.put(a, "methodId", .{ .string = self.method_id });
        try obj.put(a, "name", .{ .string = self.name });
        if (self.description) |d| try obj.put(a, "description", .{ .string = d });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !AuthMethod {
        if (val != .object) return error.InvalidParams;
        const kind_str = try reqStr(val.object, "type");
        const mid = try reqStr(val.object, "methodId");
        const name = try reqStr(val.object, "name");
        const desc = try optStr(val.object, "description");
        if (eql(u8, kind_str, "agent")) {
            return .{ .kind = .agent, .method_id = mid, .name = name, .description = desc };
        }
        if (eql(u8, kind_str, "terminal")) {
            return .{ .kind = .terminal, .method_id = mid, .name = name, .description = desc };
        }
        return .{ .kind = .other, .method_id = mid, .name = name, .description = desc, .other_type = kind_str, .raw_object = val };
    }
};

pub const InitializeRequest = struct {
    protocol_version: u16 = protocol_version,
    info: Implementation,
    capabilities: ClientCapabilities = .{},

    pub fn toJson(self: InitializeRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "protocolVersion", .{ .integer = self.protocol_version });
        try obj.put(a, "info", try self.info.toJson(a));
        try obj.put(a, "capabilities", try self.capabilities.toJson(a));
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !InitializeRequest {
        if (val != .object) return error.InvalidParams;
        const pv = val.object.get("protocolVersion") orelse return error.InvalidParams;
        if (pv != .integer) return error.InvalidParams;
        const version = std.math.cast(u16, pv.integer) orelse return error.InvalidParams;
        const info_v = val.object.get("info") orelse return error.InvalidParams;
        const caps: ClientCapabilities = if (val.object.get("capabilities")) |cv|
            (if (cv == .object) try ClientCapabilities.fromJson(cv) else .{})
        else
            .{};
        return .{
            .protocol_version = version,
            .info = try Implementation.fromJson(info_v),
            .capabilities = caps,
        };
    }
};

pub const InitializeResponse = struct {
    protocol_version: u16 = protocol_version,
    info: Implementation,
    capabilities: AgentCapabilities = .{},
    auth_methods: []const AuthMethod = &.{},

    pub fn toJson(self: InitializeResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "protocolVersion", .{ .integer = self.protocol_version });
        try obj.put(a, "info", try self.info.toJson(a));
        try obj.put(a, "capabilities", try self.capabilities.toJson(a));
        if (self.auth_methods.len != 0) {
            var arr = std.json.Array.init(a);
            for (self.auth_methods) |m| try arr.append(try m.toJson(a));
            try obj.put(a, "authMethods", .{ .array = arr });
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !InitializeResponse {
        if (val != .object) return error.InvalidParams;
        const pv = val.object.get("protocolVersion") orelse return error.InvalidParams;
        if (pv != .integer) return error.InvalidParams;
        const version = std.math.cast(u16, pv.integer) orelse return error.InvalidParams;
        const info_v = val.object.get("info") orelse return error.InvalidParams;
        const caps: AgentCapabilities = if (val.object.get("capabilities")) |cv|
            (if (cv == .object) try AgentCapabilities.fromJson(cv) else .{})
        else
            .{};
        var methods_list: std.ArrayList(AuthMethod) = .empty;
        if (val.object.get("authMethods")) |mv| {
            if (mv == .array) {
                for (mv.array.items) |item| {
                    const parsed = AuthMethod.fromJson(item) catch continue;
                    try methods_list.append(a, parsed);
                }
            }
        }
        return .{
            .protocol_version = version,
            .info = try Implementation.fromJson(info_v),
            .capabilities = caps,
            .auth_methods = methods_list.items,
        };
    }
};

pub const SessionConfigSelectOption = struct {
    value: Text,
    name: Text,
    description: ?Text = null,

    pub fn toJson(self: SessionConfigSelectOption, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "value", .{ .string = self.value });
        try obj.put(a, "name", .{ .string = self.name });
        if (self.description) |d| try obj.put(a, "description", .{ .string = d });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !SessionConfigSelectOption {
        if (val != .object) return error.InvalidParams;
        return .{
            .value = try reqStr(val.object, "value"),
            .name = try reqStr(val.object, "name"),
            .description = try optStr(val.object, "description"),
        };
    }
};

pub const SessionConfigSelectGroup = struct {
    group_id: Text,
    name: Text,
    options: []const SessionConfigSelectOption,

    pub fn toJson(self: SessionConfigSelectGroup, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "groupId", .{ .string = self.group_id });
        try obj.put(a, "name", .{ .string = self.name });
        var arr = std.json.Array.init(a);
        for (self.options) |opt| try arr.append(try opt.toJson(a));
        try obj.put(a, "options", .{ .array = arr });
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !SessionConfigSelectGroup {
        if (val != .object) return error.InvalidParams;
        const group_id = try reqStr(val.object, "groupId");
        const name = try reqStr(val.object, "name");
        const opts_v = val.object.get("options") orelse return error.InvalidParams;
        if (opts_v != .array or opts_v.array.items.len == 0) return error.InvalidParams;
        var list: std.ArrayList(SessionConfigSelectOption) = .empty;
        for (opts_v.array.items) |item| {
            try list.append(a, try SessionConfigSelectOption.fromJson(item));
        }
        return .{
            .group_id = group_id,
            .name = name,
            .options = list.items,
        };
    }
};

pub const SessionConfigOption = struct {
    pub const Kind = enum { select, boolean, other };

    kind: Kind = .select,
    config_id: Text,
    name: Text,
    description: ?Text = null,
    category: ?Text = null,
    /// For `select`: currently selected value ID.
    current_value: Text = "",
    /// For `boolean`: currently selected boolean value.
    current_bool: bool = false,
    /// For `select`: all selectable options (flattened across groups when grouped).
    options: []const SessionConfigSelectOption = &.{},
    /// For grouped `select`: preserves group headers and nested options.
    groups: []const SessionConfigSelectGroup = &.{},
    /// For forward-compatible `other` option types (preserves full raw JSON object when decoded).
    other_type: ?Text = null,
    raw_value: ?V = null,
    raw_object: ?V = null,

    pub fn toJson(self: SessionConfigOption, a: Allocator) !V {
        if (self.kind == .other) {
            if (self.raw_object) |raw| {
                if (raw == .object) {
                    var copy: std.json.ObjectMap = .empty;
                    var it = raw.object.iterator();
                    while (it.next()) |entry| {
                        try copy.put(a, entry.key_ptr.*, entry.value_ptr.*);
                    }
                    return .{ .object = copy };
                }
            }
        }
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "configId", .{ .string = self.config_id });
        try obj.put(a, "name", .{ .string = self.name });
        if (self.description) |d| try obj.put(a, "description", .{ .string = d });
        if (self.category) |c| try obj.put(a, "category", .{ .string = c });
        switch (self.kind) {
            .select => {
                try obj.put(a, "type", .{ .string = "select" });
                try obj.put(a, "currentValue", .{ .string = self.current_value });
                var arr = std.json.Array.init(a);
                if (self.groups.len != 0) {
                    for (self.groups) |g| try arr.append(try g.toJson(a));
                } else {
                    for (self.options) |opt| try arr.append(try opt.toJson(a));
                }
                try obj.put(a, "options", .{ .array = arr });
            },
            .boolean => {
                try obj.put(a, "type", .{ .string = "boolean" });
                try obj.put(a, "currentValue", .{ .bool = self.current_bool });
            },
            .other => {
                try obj.put(a, "type", .{ .string = self.other_type orelse "_unknown" });
                try obj.put(a, "currentValue", self.raw_value orelse .null);
            },
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !SessionConfigOption {
        if (val != .object) return error.InvalidParams;
        const kind_str = try reqStr(val.object, "type");
        const config_id = try reqStr(val.object, "configId");
        const name = try reqStr(val.object, "name");
        const description = try optStr(val.object, "description");
        const category = try optStr(val.object, "category");

        if (eql(u8, kind_str, "select")) {
            const current_value = try reqStr(val.object, "currentValue");
            const opts_v = val.object.get("options") orelse return error.InvalidParams;
            if (opts_v != .array or opts_v.array.items.len == 0) return error.InvalidParams;
            const first = opts_v.array.items[0];
            if (first != .object) return error.InvalidParams;
            if (first.object.get("groupId") != null) {
                var groups_list: std.ArrayList(SessionConfigSelectGroup) = .empty;
                var flat_list: std.ArrayList(SessionConfigSelectOption) = .empty;
                for (opts_v.array.items) |item| {
                    const g = try SessionConfigSelectGroup.fromJson(a, item);
                    try groups_list.append(a, g);
                    for (g.options) |opt| try flat_list.append(a, opt);
                }
                return .{
                    .kind = .select,
                    .config_id = config_id,
                    .name = name,
                    .description = description,
                    .category = category,
                    .current_value = current_value,
                    .options = flat_list.items,
                    .groups = groups_list.items,
                };
            }
            var list: std.ArrayList(SessionConfigSelectOption) = .empty;
            for (opts_v.array.items) |item| {
                try list.append(a, try SessionConfigSelectOption.fromJson(item));
            }
            return .{
                .kind = .select,
                .config_id = config_id,
                .name = name,
                .description = description,
                .category = category,
                .current_value = current_value,
                .options = list.items,
            };
        }

        if (eql(u8, kind_str, "boolean")) {
            const cv = val.object.get("currentValue") orelse return error.InvalidParams;
            if (cv != .bool) return error.InvalidParams;
            return .{
                .kind = .boolean,
                .config_id = config_id,
                .name = name,
                .description = description,
                .category = category,
                .current_bool = cv.bool,
            };
        }

        // Forward-compatible "other" config option per ACP v2 schema: preserve full raw payload.
        const cv = val.object.get("currentValue") orelse return error.InvalidParams;
        return .{
            .kind = .other,
            .config_id = config_id,
            .name = name,
            .description = description,
            .category = category,
            .other_type = kind_str,
            .raw_value = cv,
            .raw_object = val,
        };
    }
};

pub fn encodeConfigOptions(a: Allocator, options: []const SessionConfigOption) !V {
    var arr = std.json.Array.init(a);
    for (options) |opt| try arr.append(try opt.toJson(a));
    return .{ .array = arr };
}

pub fn decodeConfigOptions(a: Allocator, val: V) ![]const SessionConfigOption {
    if (val != .array) return error.InvalidParams;
    var list: std.ArrayList(SessionConfigOption) = .empty;
    for (val.array.items) |item| {
        try list.append(a, try SessionConfigOption.fromJson(a, item));
    }
    return list.items;
}

pub const ConfigOptionValue = union(enum) {
    id: Text,
    boolean: bool,
};

pub const InitialConfigOption = struct {
    config_id: Text,
    value: ConfigOptionValue,

    pub fn toJson(self: InitialConfigOption, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "configId", .{ .string = self.config_id });
        switch (self.value) {
            .id => |v| {
                try obj.put(a, "type", .{ .string = "id" });
                try obj.put(a, "value", .{ .string = v });
            },
            .boolean => |b| {
                try obj.put(a, "type", .{ .string = "boolean" });
                try obj.put(a, "value", .{ .bool = b });
            },
        }
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !InitialConfigOption {
        if (val != .object) return error.InvalidParams;
        const cid = try reqStr(val.object, "configId");
        if (cid.len == 0) return error.InvalidParams;
        const kind = try reqStr(val.object, "type");
        const raw_val = val.object.get("value") orelse return error.InvalidParams;
        const value: ConfigOptionValue = if (eql(u8, kind, "id")) blk: {
            if (raw_val != .string) return error.InvalidParams;
            break :blk .{ .id = raw_val.string };
        } else if (eql(u8, kind, "boolean")) blk: {
            if (raw_val != .bool) return error.InvalidParams;
            break :blk .{ .boolean = raw_val.bool };
        } else return error.InvalidParams;
        return .{ .config_id = cid, .value = value };
    }
};

fn decodeInitialConfigOptions(a: Allocator, val: V) ![]const InitialConfigOption {
    if (val == .null) return &.{};
    if (val != .array) return error.InvalidParams;
    if (val.array.items.len > 64) return error.InvalidParams;
    var list: std.ArrayList(InitialConfigOption) = .empty;
    for (val.array.items) |item| {
        const parsed = try InitialConfigOption.fromJson(item);
        for (list.items) |prev| {
            if (eql(u8, prev.config_id, parsed.config_id)) return error.InvalidParams;
        }
        try list.append(a, parsed);
    }
    return list.items;
}

pub const EnvVariable = struct {
    name: Text,
    value: Text,

    pub fn toJson(self: EnvVariable, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "name", .{ .string = self.name });
        try obj.put(a, "value", .{ .string = self.value });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !EnvVariable {
        if (val != .object) return error.InvalidParams;
        const name = try reqStr(val.object, "name");
        const value = try reqStr(val.object, "value");
        if (name.len == 0 or std.mem.findAny(u8, name, "=:\r\n\x00") != null or std.mem.findScalar(u8, value, 0) != null) {
            return error.InvalidParams;
        }
        return .{ .name = name, .value = value };
    }
};

pub const HttpHeader = struct {
    name: Text,
    value: Text,

    pub fn toJson(self: HttpHeader, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "name", .{ .string = self.name });
        try obj.put(a, "value", .{ .string = self.value });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !HttpHeader {
        if (val != .object) return error.InvalidParams;
        const name = try reqStr(val.object, "name");
        const value = try reqStr(val.object, "value");
        if (name.len == 0 or name.len > 128) return error.InvalidParams;
        for (name) |ch| if (!std.ascii.isAlphanumeric(ch) and ch != '-') return error.InvalidParams;
        if (std.ascii.startsWithIgnoreCase(name, "Mcp-Param-")) return error.InvalidParams;
        for ([_]Text{
            "Host",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Content-Type",
            "Accept",
            "Mcp-Session-Id",
            "MCP-Protocol-Version",
            "Mcp-Method",
            "Mcp-Name",
            "Last-Event-ID",
        }) |reserved| {
            if (std.ascii.eqlIgnoreCase(name, reserved)) return error.InvalidParams;
        }
        if (std.mem.findAny(u8, value, "\r\n\x00") != null) return error.InvalidParams;
        return .{ .name = name, .value = value };
    }
};

pub const McpServer = union(enum) {
    stdio: struct {
        name: Text,
        command: Text,
        args: []const Text = &.{},
        env: []const EnvVariable = &.{},
    },
    http: struct {
        name: Text,
        url: Text,
        headers: []const HttpHeader = &.{},
    },

    pub fn serverName(self: McpServer) Text {
        return switch (self) {
            .stdio => |s| s.name,
            .http => |h| h.name,
        };
    }

    pub fn toJson(self: McpServer, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        switch (self) {
            .stdio => |s| {
                try obj.put(a, "type", .{ .string = "stdio" });
                try obj.put(a, "name", .{ .string = s.name });
                try obj.put(a, "command", .{ .string = s.command });
                if (s.args.len != 0) {
                    var arr = std.json.Array.init(a);
                    for (s.args) |arg| try arr.append(.{ .string = arg });
                    try obj.put(a, "args", .{ .array = arr });
                }
                if (s.env.len != 0) {
                    var arr = std.json.Array.init(a);
                    for (s.env) |ev| try arr.append(try ev.toJson(a));
                    try obj.put(a, "env", .{ .array = arr });
                }
            },
            .http => |h| {
                try obj.put(a, "type", .{ .string = "http" });
                try obj.put(a, "name", .{ .string = h.name });
                try obj.put(a, "url", .{ .string = h.url });
                if (h.headers.len != 0) {
                    var arr = std.json.Array.init(a);
                    for (h.headers) |hdr| try arr.append(try hdr.toJson(a));
                    try obj.put(a, "headers", .{ .array = arr });
                }
            },
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !McpServer {
        if (val != .object) return error.InvalidParams;
        const kind = try reqStr(val.object, "type");
        const name = try reqStr(val.object, "name");
        if (name.len == 0 or name.len > 128 or std.mem.findScalar(u8, name, '.') != null or
            eql(u8, name, "mcp") or eql(u8, name, "execute"))
        {
            return error.InvalidParams;
        }
        for (name) |ch| if (ch < 33 or ch == 127) return error.InvalidParams;

        if (eql(u8, kind, "stdio")) {
            const command = try reqStr(val.object, "command");
            if (command.len == 0 or !std.fs.path.isAbsolute(command) or std.mem.findScalar(u8, command, 0) != null) {
                return error.InvalidParams;
            }
            var args_list: std.ArrayList(Text) = .empty;
            if (val.object.get("args")) |av| {
                if (av != .null) {
                    if (av != .array or av.array.items.len > 256) return error.InvalidParams;
                    for (av.array.items) |it| {
                        if (it != .string or std.mem.findScalar(u8, it.string, 0) != null) return error.InvalidParams;
                        try args_list.append(a, it.string);
                    }
                }
            }
            var env_list: std.ArrayList(EnvVariable) = .empty;
            if (val.object.get("env")) |ev| {
                if (ev != .null) {
                    if (ev != .array or ev.array.items.len > 64) return error.InvalidParams;
                    for (ev.array.items) |it| {
                        try env_list.append(a, try EnvVariable.fromJson(it));
                    }
                }
            }
            return .{ .stdio = .{
                .name = name,
                .command = command,
                .args = args_list.items,
                .env = env_list.items,
            } };
        }

        if (eql(u8, kind, "http")) {
            const url = try reqStr(val.object, "url");
            if (url.len == 0 or url.len > 4096) return error.InvalidParams;
            for (url) |ch| if (ch <= 32 or ch == 127 or ch == '\\') return error.InvalidParams;
            const uri = std.Uri.parse(url) catch return error.InvalidParams;
            if (uri.host == null or uri.user != null or uri.password != null or uri.fragment != null or
                (!eql(u8, uri.scheme, "http") and !eql(u8, uri.scheme, "https")))
            {
                return error.InvalidParams;
            }
            var hdr_list: std.ArrayList(HttpHeader) = .empty;
            if (val.object.get("headers")) |hv| {
                if (hv != .null) {
                    if (hv != .array or hv.array.items.len > 64) return error.InvalidParams;
                    for (hv.array.items) |it| {
                        const h = try HttpHeader.fromJson(it);
                        try hdr_list.append(a, h);
                    }
                }
            }
            return .{ .http = .{
                .name = name,
                .url = url,
                .headers = hdr_list.items,
            } };
        }

        return error.InvalidParams;
    }
};

fn decodeMcpServers(a: Allocator, val: V) ![]const McpServer {
    if (val == .null) return &.{};
    if (val != .array or val.array.items.len > 16) return error.InvalidParams;
    var list: std.ArrayList(McpServer) = .empty;
    for (val.array.items) |item| {
        const parsed = try McpServer.fromJson(a, item);
        for (list.items) |prev| {
            if (eql(u8, prev.serverName(), parsed.serverName())) return error.InvalidParams;
        }
        try list.append(a, parsed);
    }
    return list.items;
}

pub const NewSessionRequest = struct {
    cwd: Text,
    config_options: []const InitialConfigOption = &.{},
    mcp_servers: []const McpServer = &.{},

    pub fn toJson(self: NewSessionRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "cwd", .{ .string = self.cwd });
        if (self.config_options.len != 0) {
            var arr = std.json.Array.init(a);
            for (self.config_options) |opt| try arr.append(try opt.toJson(a));
            try obj.put(a, "configOptions", .{ .array = arr });
        }
        if (self.mcp_servers.len != 0) {
            var arr = std.json.Array.init(a);
            for (self.mcp_servers) |srv| try arr.append(try srv.toJson(a));
            try obj.put(a, "mcpServers", .{ .array = arr });
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !NewSessionRequest {
        if (val != .object) return error.InvalidParams;
        const cwd = try reqStr(val.object, "cwd");
        if (cwd.len == 0) return error.InvalidParams;
        const opts = if (val.object.get("configOptions")) |cv| try decodeInitialConfigOptions(a, cv) else &.{};
        const servers = if (val.object.get("mcpServers")) |mv| try decodeMcpServers(a, mv) else &.{};
        return .{ .cwd = cwd, .config_options = opts, .mcp_servers = servers };
    }
};

pub const NewSessionResponse = struct {
    session_id: Text,
    config_options: []const SessionConfigOption = &.{},

    pub fn toJson(self: NewSessionResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        if (self.config_options.len != 0) {
            try obj.put(a, "configOptions", try encodeConfigOptions(a, self.config_options));
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !NewSessionResponse {
        if (val != .object) return error.InvalidParams;
        const sid = try reqStr(val.object, "sessionId");
        const opts = if (val.object.get("configOptions")) |cv| try decodeConfigOptions(a, cv) else &.{};
        return .{ .session_id = sid, .config_options = opts };
    }
};

pub const ReplayFrom = union(enum) {
    start,
    /// Implementation-specific `_`-prefixed incremental cursor (valid under ACP v2 ReplayFrom "other").
    message: Text,

    pub fn toJson(self: ReplayFrom, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        switch (self) {
            .start => try obj.put(a, "type", .{ .string = "start" }),
            .message => |mid| {
                try obj.put(a, "type", .{ .string = "_message" });
                try obj.put(a, "messageId", .{ .string = mid });
            },
        }
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !ReplayFrom {
        if (val != .object) return error.InvalidParams;
        const kind = try reqStr(val.object, "type");
        if (eql(u8, kind, "start")) return .start;
        if (eql(u8, kind, "_message")) {
            const mid = try reqStr(val.object, "messageId");
            if (mid.len == 0) return error.InvalidParams;
            return .{ .message = mid };
        }
        return error.InvalidParams;
    }
};

pub const ResumeSessionRequest = struct {
    session_id: Text,
    cwd: Text,
    replay_from: ?ReplayFrom = null,
    config_options: []const InitialConfigOption = &.{},
    mcp_servers: []const McpServer = &.{},

    pub fn toJson(self: ResumeSessionRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        try obj.put(a, "cwd", .{ .string = self.cwd });
        if (self.replay_from) |rf| try obj.put(a, "replayFrom", try rf.toJson(a));
        if (self.config_options.len != 0) {
            var arr = std.json.Array.init(a);
            for (self.config_options) |opt| try arr.append(try opt.toJson(a));
            try obj.put(a, "configOptions", .{ .array = arr });
        }
        if (self.mcp_servers.len != 0) {
            var arr = std.json.Array.init(a);
            for (self.mcp_servers) |srv| try arr.append(try srv.toJson(a));
            try obj.put(a, "mcpServers", .{ .array = arr });
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !ResumeSessionRequest {
        if (val != .object) return error.InvalidParams;
        const sid = try reqStr(val.object, "sessionId");
        const cwd = try reqStr(val.object, "cwd");
        if (sid.len == 0 or cwd.len == 0) return error.InvalidParams;
        const rf: ?ReplayFrom = if (val.object.get("replayFrom")) |rv|
            (if (rv == .null) null else try ReplayFrom.fromJson(rv))
        else
            null;
        const opts = if (val.object.get("configOptions")) |cv| try decodeInitialConfigOptions(a, cv) else &.{};
        const servers = if (val.object.get("mcpServers")) |mv| try decodeMcpServers(a, mv) else &.{};
        return .{ .session_id = sid, .cwd = cwd, .replay_from = rf, .config_options = opts, .mcp_servers = servers };
    }
};

pub const ResumeSessionResponse = struct {
    config_options: []const SessionConfigOption = &.{},

    pub fn toJson(self: ResumeSessionResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.config_options.len != 0) {
            try obj.put(a, "configOptions", try encodeConfigOptions(a, self.config_options));
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !ResumeSessionResponse {
        if (val != .object) return error.InvalidParams;
        const opts = if (val.object.get("configOptions")) |cv| try decodeConfigOptions(a, cv) else &.{};
        return .{ .config_options = opts };
    }
};

pub const SessionInfo = struct {
    session_id: Text,
    cwd: Text,
    title: ?Text = null,
    updated_at: ?Text = null,

    pub fn toJson(self: SessionInfo, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        try obj.put(a, "cwd", .{ .string = self.cwd });
        if (self.title) |t| try obj.put(a, "title", .{ .string = t });
        if (self.updated_at) |u| try obj.put(a, "updatedAt", .{ .string = u });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !SessionInfo {
        if (val != .object) return error.InvalidParams;
        return .{
            .session_id = try reqStr(val.object, "sessionId"),
            .cwd = try reqStr(val.object, "cwd"),
            .title = try optStr(val.object, "title"),
            .updated_at = try optStr(val.object, "updatedAt"),
        };
    }
};

pub const ListSessionsRequest = struct {
    cwd: ?Text = null,
    cursor: ?Text = null,

    pub fn toJson(self: ListSessionsRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.cwd) |c| try obj.put(a, "cwd", .{ .string = c });
        if (self.cursor) |cur| try obj.put(a, "cursor", .{ .string = cur });
        return .{ .object = obj };
    }

    pub fn fromJson(val: ?V) !ListSessionsRequest {
        const v = val orelse return .{};
        if (v != .object) return error.InvalidParams;
        return .{
            .cwd = try optStr(v.object, "cwd"),
            .cursor = try optStr(v.object, "cursor"),
        };
    }
};

pub const ListSessionsResponse = struct {
    sessions: []const SessionInfo,
    next_cursor: ?Text = null,

    pub fn toJson(self: ListSessionsResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        var arr = std.json.Array.init(a);
        for (self.sessions) |s| try arr.append(try s.toJson(a));
        try obj.put(a, "sessions", .{ .array = arr });
        if (self.next_cursor) |c| try obj.put(a, "nextCursor", .{ .string = c });
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !ListSessionsResponse {
        if (val != .object) return error.InvalidParams;
        const sv = val.object.get("sessions") orelse return error.InvalidParams;
        if (sv != .array) return error.InvalidParams;
        var list: std.ArrayList(SessionInfo) = .empty;
        for (sv.array.items) |item| try list.append(a, try SessionInfo.fromJson(item));
        return .{
            .sessions = list.items,
            .next_cursor = try optStr(val.object, "nextCursor"),
        };
    }
};

pub const SessionIdParam = struct {
    session_id: Text,

    pub fn toJson(self: SessionIdParam, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !SessionIdParam {
        if (val != .object) return error.InvalidParams;
        const sid = try reqStr(val.object, "sessionId");
        if (sid.len == 0) return error.InvalidParams;
        return .{ .session_id = sid };
    }
};

pub const SessionOptionsRequest = struct {
    cwd: Text,
    session_id: ?Text = null,

    pub fn toJson(self: SessionOptionsRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "cwd", .{ .string = self.cwd });
        if (self.session_id) |sid| try obj.put(a, "sessionId", .{ .string = sid });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !SessionOptionsRequest {
        if (val != .object) return error.InvalidParams;
        const cwd = try reqStr(val.object, "cwd");
        if (cwd.len == 0) return error.InvalidParams;
        return .{
            .cwd = cwd,
            .session_id = try optStr(val.object, "sessionId"),
        };
    }
};

pub const SessionOptionsResponse = struct {
    config_options: []const SessionConfigOption = &.{},

    pub fn toJson(self: SessionOptionsResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.config_options.len != 0) {
            try obj.put(a, "configOptions", try encodeConfigOptions(a, self.config_options));
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !SessionOptionsResponse {
        if (val != .object) return error.InvalidParams;
        const opts = if (val.object.get("configOptions")) |cv| try decodeConfigOptions(a, cv) else &.{};
        return .{ .config_options = opts };
    }
};

pub const SetSessionConfigOptionRequest = struct {
    session_id: Text,
    config_id: Text,
    value: ConfigOptionValue,

    pub fn toJson(self: SetSessionConfigOptionRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        try obj.put(a, "configId", .{ .string = self.config_id });
        switch (self.value) {
            .id => |v| {
                try obj.put(a, "type", .{ .string = "id" });
                try obj.put(a, "value", .{ .string = v });
            },
            .boolean => |b| {
                try obj.put(a, "type", .{ .string = "boolean" });
                try obj.put(a, "value", .{ .bool = b });
            },
        }
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !SetSessionConfigOptionRequest {
        if (val != .object) return error.InvalidParams;
        const sid = try reqStr(val.object, "sessionId");
        const cid = try reqStr(val.object, "configId");
        const kind = try reqStr(val.object, "type");
        const raw_val = val.object.get("value") orelse return error.InvalidParams;
        const value: ConfigOptionValue = if (eql(u8, kind, "id")) blk: {
            if (raw_val != .string) return error.InvalidParams;
            break :blk .{ .id = raw_val.string };
        } else if (eql(u8, kind, "boolean")) blk: {
            if (raw_val != .bool) return error.InvalidParams;
            break :blk .{ .boolean = raw_val.bool };
        } else return error.InvalidParams;
        return .{ .session_id = sid, .config_id = cid, .value = value };
    }
};

pub const SetSessionConfigOptionResponse = struct {
    config_options: []const SessionConfigOption,

    pub fn toJson(self: SetSessionConfigOptionResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "configOptions", try encodeConfigOptions(a, self.config_options));
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !SetSessionConfigOptionResponse {
        if (val != .object) return error.InvalidParams;
        const cv = val.object.get("configOptions") orelse return error.InvalidParams;
        return .{ .config_options = try decodeConfigOptions(a, cv) };
    }
};

pub const SetSessionTitleRequest = struct {
    session_id: Text,
    title: Text,

    pub fn toJson(self: SetSessionTitleRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        try obj.put(a, "title", .{ .string = self.title });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !SetSessionTitleRequest {
        if (val != .object) return error.InvalidParams;
        return .{
            .session_id = try reqStr(val.object, "sessionId"),
            .title = try reqStr(val.object, "title"),
        };
    }
};

pub const SetSessionTitleResponse = struct {
    title: Text,

    pub fn toJson(self: SetSessionTitleResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "title", .{ .string = self.title });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !SetSessionTitleResponse {
        if (val != .object) return error.InvalidParams;
        return .{ .title = try reqStr(val.object, "title") };
    }
};

pub const ContentBlock = union(enum) {
    text: Text,
    image: struct {
        data: Text,
        mime_type: Text,
        uri: ?Text = null,
    },
    resource_link: struct {
        name: Text,
        uri: Text,
        title: ?Text = null,
        description: ?Text = null,
        mime_type: ?Text = null,
    },
    unknown: struct {
        kind: Text,
        raw: V,
    },

    pub fn toJson(self: ContentBlock, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        switch (self) {
            .text => |t| {
                try obj.put(a, "type", .{ .string = "text" });
                try obj.put(a, "text", .{ .string = t });
            },
            .image => |img| {
                try obj.put(a, "type", .{ .string = "image" });
                try obj.put(a, "data", .{ .string = img.data });
                try obj.put(a, "mimeType", .{ .string = img.mime_type });
                if (img.uri) |u| try obj.put(a, "uri", .{ .string = u });
            },
            .resource_link => |rl| {
                try obj.put(a, "type", .{ .string = "resource_link" });
                try obj.put(a, "name", .{ .string = rl.name });
                try obj.put(a, "uri", .{ .string = rl.uri });
                if (rl.title) |t| try obj.put(a, "title", .{ .string = t });
                if (rl.description) |d| try obj.put(a, "description", .{ .string = d });
                if (rl.mime_type) |m| try obj.put(a, "mimeType", .{ .string = m });
            },
            .unknown => |u| return u.raw,
        }
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !ContentBlock {
        if (val != .object) return error.InvalidParams;
        const kind = try reqStr(val.object, "type");
        if (eql(u8, kind, "text")) {
            return .{ .text = try reqStr(val.object, "text") };
        }
        if (eql(u8, kind, "image")) {
            return .{ .image = .{
                .data = try reqStr(val.object, "data"),
                .mime_type = try reqStr(val.object, "mimeType"),
                .uri = try optStr(val.object, "uri"),
            } };
        }
        if (eql(u8, kind, "resource_link")) {
            return .{ .resource_link = .{
                .name = try reqStr(val.object, "name"),
                .uri = try reqStr(val.object, "uri"),
                .title = try optStr(val.object, "title"),
                .description = try optStr(val.object, "description"),
                .mime_type = try optStr(val.object, "mimeType"),
            } };
        }
        return .{ .unknown = .{ .kind = kind, .raw = val } };
    }
};

pub const PromptRequest = struct {
    session_id: Text,
    prompt: []const ContentBlock,
    idempotency_key: ?Text = null,

    pub fn toJson(self: PromptRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        var arr = std.json.Array.init(a);
        for (self.prompt) |block| try arr.append(try block.toJson(a));
        try obj.put(a, "prompt", .{ .array = arr });
        if (self.idempotency_key) |k| try obj.put(a, "idempotencyKey", .{ .string = k });
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !PromptRequest {
        if (val != .object) return error.InvalidParams;
        const sid = try reqStr(val.object, "sessionId");
        const pv = val.object.get("prompt") orelse return error.InvalidParams;
        if (pv != .array or pv.array.items.len == 0 or pv.array.items.len > 1024) return error.InvalidParams;
        var list: std.ArrayList(ContentBlock) = .empty;
        for (pv.array.items) |item| try list.append(a, try ContentBlock.fromJson(item));
        const key = try optStr(val.object, "idempotencyKey");
        if (key) |k| {
            const count = std.unicode.utf8CountCodepoints(k) catch return error.InvalidParams;
            if (count == 0 or count > 255) return error.InvalidParams;
        }
        return .{ .session_id = sid, .prompt = list.items, .idempotency_key = key };
    }
};

pub const PromptResponse = struct {
    message_id: Text,

    pub fn toJson(self: PromptResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "messageId", .{ .string = self.message_id });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !PromptResponse {
        if (val != .object) return error.InvalidParams;
        return .{ .message_id = try reqStr(val.object, "messageId") };
    }
};

pub const CancelToolCallRequest = struct {
    session_id: Text,
    tool_call_id: Text,

    pub fn toJson(self: CancelToolCallRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        try obj.put(a, "toolCallId", .{ .string = self.tool_call_id });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !CancelToolCallRequest {
        if (val != .object) return error.InvalidParams;
        return .{
            .session_id = try reqStr(val.object, "sessionId"),
            .tool_call_id = try reqStr(val.object, "toolCallId"),
        };
    }
};

pub const CancelRequestNotification = struct {
    request_id: RequestId,

    pub fn toJson(self: CancelRequestNotification, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "requestId", self.request_id.toJson());
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !CancelRequestNotification {
        if (val != .object) return error.InvalidParams;
        const rv = val.object.get("requestId") orelse return error.InvalidParams;
        return .{ .request_id = RequestId.fromJson(rv) catch return error.InvalidParams };
    }
};

// ---------------------------------------------------------------------------
// SessionUpdate variants
// ---------------------------------------------------------------------------

pub const StopReason = enum {
    end_turn,
    max_tokens,
    max_turn_requests,
    refusal,
    cancelled,
    @"error",

    pub fn str(self: StopReason) Text {
        return switch (self) {
            .end_turn => "end_turn",
            .max_tokens => "max_tokens",
            .max_turn_requests => "max_turn_requests",
            .refusal => "refusal",
            .cancelled => "cancelled",
            .@"error" => "error",
        };
    }

    pub fn parse(s: Text) ?StopReason {
        if (eql(u8, s, "end_turn")) return .end_turn;
        if (eql(u8, s, "max_tokens")) return .max_tokens;
        if (eql(u8, s, "max_turn_requests")) return .max_turn_requests;
        if (eql(u8, s, "refusal")) return .refusal;
        if (eql(u8, s, "cancelled")) return .cancelled;
        if (eql(u8, s, "error")) return .@"error";
        return null;
    }
};

pub const StateUpdate = union(enum) {
    running,
    idle: struct {
        stop_reason: ?StopReason = null,
        err: ?RpcError = null,
    },
    requires_action,
    unknown: Text,

    pub fn putFields(self: StateUpdate, a: Allocator, obj: *std.json.ObjectMap) !void {
        switch (self) {
            .running => try obj.put(a, "state", .{ .string = "running" }),
            .idle => |idle| {
                try obj.put(a, "state", .{ .string = "idle" });
                if (idle.stop_reason) |sr| {
                    try obj.put(a, "stopReason", .{ .string = sr.str() });
                    if (sr == .@"error") {
                        if (idle.err) |e| try obj.put(a, "error", try e.toJson(a));
                    }
                }
            },
            .requires_action => try obj.put(a, "state", .{ .string = "requires_action" }),
            .unknown => |s| try obj.put(a, "state", .{ .string = s }),
        }
    }

    pub fn fromObject(obj: std.json.ObjectMap) !StateUpdate {
        const st = try reqStr(obj, "state");
        if (eql(u8, st, "running")) return .running;
        if (eql(u8, st, "requires_action")) return .requires_action;
        if (eql(u8, st, "idle")) {
            const sr_text = try optStr(obj, "stopReason");
            const sr = if (sr_text) |t| StopReason.parse(t) else null;
            const err_val: ?RpcError = if (obj.get("error")) |ev|
                (if (ev == .null) null else try RpcError.fromJson(ev))
            else
                null;
            return .{ .idle = .{ .stop_reason = sr, .err = err_val } };
        }
        return .{ .unknown = st };
    }
};

pub const ToolKind = enum {
    read,
    edit,
    delete,
    move,
    search,
    execute,
    think,
    fetch,
    switch_mode,
    other,

    pub fn str(self: ToolKind) Text {
        return @tagName(self);
    }

    pub fn parse(s: Text) ToolKind {
        return std.meta.stringToEnum(ToolKind, s) orelse .other;
    }
};

pub const ToolCallStatus = enum {
    pending,
    in_progress,
    paused,
    completed,
    failed,
    cancelled,

    pub fn str(self: ToolCallStatus) Text {
        return @tagName(self);
    }

    pub fn parse(s: Text) ?ToolCallStatus {
        return std.meta.stringToEnum(ToolCallStatus, s);
    }
};

pub const ToolCallContent = union(enum) {
    content: ContentBlock,
    unknown: V,

    pub fn toJson(self: ToolCallContent, a: Allocator) !V {
        switch (self) {
            .content => |blk| {
                var obj: std.json.ObjectMap = .empty;
                try obj.put(a, "type", .{ .string = "content" });
                try obj.put(a, "content", try blk.toJson(a));
                return .{ .object = obj };
            },
            .unknown => |raw| return raw,
        }
    }

    pub fn fromJson(val: V) !ToolCallContent {
        if (val != .object) return error.InvalidParams;
        const kind = try reqStr(val.object, "type");
        if (eql(u8, kind, "content")) {
            const inner = val.object.get("content") orelse return error.InvalidParams;
            return .{ .content = try ContentBlock.fromJson(inner) };
        }
        return .{ .unknown = val };
    }
};

pub const ToolCallLocation = struct {
    path: Text,
    line: ?u32 = null,

    pub fn toJson(self: ToolCallLocation, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "path", .{ .string = self.path });
        if (self.line) |l| try obj.put(a, "line", .{ .integer = l });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !ToolCallLocation {
        if (val != .object) return error.InvalidParams;
        const path = try reqStr(val.object, "path");
        const line: ?u32 = if (val.object.get("line")) |lv| switch (lv) {
            .null => null,
            .integer => |n| std.math.cast(u32, n) orelse return error.InvalidParams,
            else => return error.InvalidParams,
        } else null;
        return .{ .path = path, .line = line };
    }
};

pub const ToolCallCapabilities = struct {
    cancel: bool = false,

    pub fn toJson(self: ToolCallCapabilities, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        if (self.cancel) try obj.put(a, "cancel", .{ .object = .empty });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !ToolCallCapabilities {
        if (val != .object) return error.InvalidParams;
        return .{ .cancel = hasObject(val.object, "cancel") };
    }
};

pub const ToolCallUpdate = struct {
    tool_call_id: Text,
    name: Patch(Text) = .omit,
    title: Patch(Text) = .omit,
    kind: Patch(ToolKind) = .omit,
    status: Patch(ToolCallStatus) = .omit,
    content: Patch([]const ToolCallContent) = .omit,
    locations: Patch([]const ToolCallLocation) = .omit,
    raw_input: Patch(V) = .omit,
    raw_output: Patch(V) = .omit,
    capabilities: Patch(ToolCallCapabilities) = .omit,

    pub fn putFields(self: ToolCallUpdate, a: Allocator, obj: *std.json.ObjectMap) !void {
        try obj.put(a, "toolCallId", .{ .string = self.tool_call_id });
        try putPatchStr(a, obj, "name", self.name);
        try putPatchStr(a, obj, "title", self.title);
        switch (self.kind) {
            .omit => {},
            .clear => try obj.put(a, "kind", .null),
            .set => |k| try obj.put(a, "kind", .{ .string = k.str() }),
        }
        switch (self.status) {
            .omit => {},
            .clear => try obj.put(a, "status", .null),
            .set => |st| try obj.put(a, "status", .{ .string = st.str() }),
        }
        switch (self.content) {
            .omit => {},
            .clear => try obj.put(a, "content", .null),
            .set => |items| {
                var arr = std.json.Array.init(a);
                for (items) |it| try arr.append(try it.toJson(a));
                try obj.put(a, "content", .{ .array = arr });
            },
        }
        switch (self.locations) {
            .omit => {},
            .clear => try obj.put(a, "locations", .null),
            .set => |locs| {
                var arr = std.json.Array.init(a);
                for (locs) |loc| try arr.append(try loc.toJson(a));
                try obj.put(a, "locations", .{ .array = arr });
            },
        }
        switch (self.raw_input) {
            .omit => {},
            .clear => try obj.put(a, "rawInput", .null),
            .set => |v| try obj.put(a, "rawInput", v),
        }
        switch (self.raw_output) {
            .omit => {},
            .clear => try obj.put(a, "rawOutput", .null),
            .set => |v| try obj.put(a, "rawOutput", v),
        }
        switch (self.capabilities) {
            .omit => {},
            .clear => try obj.put(a, "capabilities", .null),
            .set => |c| try obj.put(a, "capabilities", try c.toJson(a)),
        }
    }

    pub fn fromObject(a: Allocator, obj: std.json.ObjectMap) !ToolCallUpdate {
        var out: ToolCallUpdate = .{ .tool_call_id = try reqStr(obj, "toolCallId") };
        out.name = try readPatchStr(obj, "name");
        out.title = try readPatchStr(obj, "title");
        if (obj.get("kind")) |kv| {
            out.kind = switch (kv) {
                .null => .clear,
                .string => |s| .{ .set = ToolKind.parse(s) },
                else => return error.InvalidParams,
            };
        }
        if (obj.get("status")) |sv| {
            out.status = switch (sv) {
                .null => .clear,
                .string => |s| .{ .set = ToolCallStatus.parse(s) orelse return error.InvalidParams },
                else => return error.InvalidParams,
            };
        }
        if (obj.get("content")) |cv| {
            out.content = switch (cv) {
                .null => .clear,
                .array => |arr| blk: {
                    var list: std.ArrayList(ToolCallContent) = .empty;
                    for (arr.items) |it| try list.append(a, try ToolCallContent.fromJson(it));
                    break :blk .{ .set = list.items };
                },
                else => return error.InvalidParams,
            };
        }
        if (obj.get("locations")) |lv| {
            out.locations = switch (lv) {
                .null => .clear,
                .array => |arr| blk: {
                    var list: std.ArrayList(ToolCallLocation) = .empty;
                    for (arr.items) |it| try list.append(a, try ToolCallLocation.fromJson(it));
                    break :blk .{ .set = list.items };
                },
                else => return error.InvalidParams,
            };
        }
        if (obj.get("rawInput")) |iv| out.raw_input = if (iv == .null) .clear else .{ .set = iv };
        if (obj.get("rawOutput")) |ov| out.raw_output = if (ov == .null) .clear else .{ .set = ov };
        if (obj.get("capabilities")) |capv| {
            out.capabilities = if (capv == .null) .clear else .{ .set = try ToolCallCapabilities.fromJson(capv) };
        }
        return out;
    }
};

pub const CompactionStatus = enum {
    in_progress,
    completed,
    failed,
    cancelled,

    pub fn str(self: CompactionStatus) Text {
        return @tagName(self);
    }

    pub fn parse(s: Text) ?CompactionStatus {
        return std.meta.stringToEnum(CompactionStatus, s);
    }
};

pub const CompactionUpdate = struct {
    compaction_id: Text,
    status: Patch(CompactionStatus) = .omit,
    summary: Patch([]const ContentBlock) = .omit,
    err: Patch(Text) = .omit,

    pub fn putFields(self: CompactionUpdate, a: Allocator, obj: *std.json.ObjectMap) !void {
        try obj.put(a, "compactionId", .{ .string = self.compaction_id });
        switch (self.status) {
            .omit => {},
            .clear => try obj.put(a, "status", .null),
            .set => |st| try obj.put(a, "status", .{ .string = st.str() }),
        }
        switch (self.summary) {
            .omit => {},
            .clear => try obj.put(a, "summary", .null),
            .set => |blocks| {
                var arr = std.json.Array.init(a);
                for (blocks) |blk| try arr.append(try blk.toJson(a));
                try obj.put(a, "summary", .{ .array = arr });
            },
        }
        try putPatchStr(a, obj, "error", self.err);
    }

    pub fn fromObject(a: Allocator, obj: std.json.ObjectMap) !CompactionUpdate {
        var out: CompactionUpdate = .{ .compaction_id = try reqStr(obj, "compactionId") };
        if (obj.get("status")) |sv| {
            out.status = switch (sv) {
                .null => .clear,
                .string => |s| .{ .set = CompactionStatus.parse(s) orelse return error.InvalidParams },
                else => return error.InvalidParams,
            };
        }
        if (obj.get("summary")) |sumv| {
            out.summary = switch (sumv) {
                .null => .clear,
                .array => |arr| blk: {
                    var list: std.ArrayList(ContentBlock) = .empty;
                    for (arr.items) |it| try list.append(a, try ContentBlock.fromJson(it));
                    break :blk .{ .set = list.items };
                },
                else => return error.InvalidParams,
            };
        }
        out.err = try readPatchStr(obj, "error");
        return out;
    }
};

pub const Cost = struct {
    amount: f64,
    currency: Text = "USD",

    pub fn toJson(self: Cost, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "amount", .{ .float = self.amount });
        try obj.put(a, "currency", .{ .string = self.currency });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !Cost {
        if (val != .object) return error.InvalidParams;
        const av = val.object.get("amount") orelse return error.InvalidParams;
        const amount: f64 = switch (av) {
            .float => |f| f,
            .integer => |n| @floatFromInt(n),
            else => return error.InvalidParams,
        };
        const currency = try reqStr(val.object, "currency");
        return .{ .amount = amount, .currency = currency };
    }
};

pub const UsageUpdate = struct {
    used: ?u64 = null,
    size: ?u64 = null,
    cost: ?Cost = null,

    pub fn putFields(self: UsageUpdate, a: Allocator, obj: *std.json.ObjectMap) !void {
        if (self.used) |u| try obj.put(a, "used", .{ .integer = std.math.cast(i64, u) orelse max_safe_int });
        if (self.size) |s| try obj.put(a, "size", .{ .integer = std.math.cast(i64, s) orelse max_safe_int });
        if (self.cost) |c| try obj.put(a, "cost", try c.toJson(a));
    }

    pub fn fromObject(obj: std.json.ObjectMap) !UsageUpdate {
        const used: ?u64 = if (obj.get("used")) |uv| switch (uv) {
            .null => null,
            .integer => |n| std.math.cast(u64, n) orelse return error.InvalidParams,
            else => return error.InvalidParams,
        } else null;
        const size: ?u64 = if (obj.get("size")) |sv| switch (sv) {
            .null => null,
            .integer => |n| std.math.cast(u64, n) orelse return error.InvalidParams,
            else => return error.InvalidParams,
        } else null;
        const cost: ?Cost = if (obj.get("cost")) |cv|
            (if (cv == .null) null else try Cost.fromJson(cv))
        else
            null;
        return .{ .used = used, .size = size, .cost = cost };
    }
};

pub const SessionInfoUpdate = struct {
    title: Patch(Text) = .omit,
    updated_at: Patch(Text) = .omit,

    pub fn putFields(self: SessionInfoUpdate, a: Allocator, obj: *std.json.ObjectMap) !void {
        try putPatchStr(a, obj, "title", self.title);
        try putPatchStr(a, obj, "updatedAt", self.updated_at);
    }

    pub fn fromObject(obj: std.json.ObjectMap) !SessionInfoUpdate {
        return .{
            .title = try readPatchStr(obj, "title"),
            .updated_at = try readPatchStr(obj, "updatedAt"),
        };
    }
};

pub const SessionUpdate = union(enum) {
    user_message_chunk: struct { message_id: Text, content: ContentBlock },
    user_message: struct { message_id: Text, content: ?[]const ContentBlock = null },
    agent_message_chunk: struct { message_id: Text, content: ContentBlock },
    agent_message: struct { message_id: Text, content: ?[]const ContentBlock = null },
    agent_thought_chunk: struct { message_id: Text, content: ContentBlock },
    agent_thought: struct { message_id: Text, content: ?[]const ContentBlock = null },
    state_update: StateUpdate,
    tool_call_update: ToolCallUpdate,
    tool_call_content_chunk: struct { tool_call_id: Text, content: ToolCallContent },
    compaction_update: CompactionUpdate,
    usage_update: UsageUpdate,
    config_option_update: []const SessionConfigOption,
    session_info_update: SessionInfoUpdate,
    replay_complete,
    unknown: struct { tag: Text, raw: V },

    pub fn toJson(self: SessionUpdate, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        switch (self) {
            .user_message_chunk => |c| {
                try obj.put(a, "sessionUpdate", .{ .string = "user_message_chunk" });
                try obj.put(a, "messageId", .{ .string = c.message_id });
                try obj.put(a, "content", try c.content.toJson(a));
            },
            .user_message => |m| {
                try obj.put(a, "sessionUpdate", .{ .string = "user_message" });
                try obj.put(a, "messageId", .{ .string = m.message_id });
                if (m.content) |blocks| try putBlocks(a, &obj, blocks);
            },
            .agent_message_chunk => |c| {
                try obj.put(a, "sessionUpdate", .{ .string = "agent_message_chunk" });
                try obj.put(a, "messageId", .{ .string = c.message_id });
                try obj.put(a, "content", try c.content.toJson(a));
            },
            .agent_message => |m| {
                try obj.put(a, "sessionUpdate", .{ .string = "agent_message" });
                try obj.put(a, "messageId", .{ .string = m.message_id });
                if (m.content) |blocks| try putBlocks(a, &obj, blocks);
            },
            .agent_thought_chunk => |c| {
                try obj.put(a, "sessionUpdate", .{ .string = "agent_thought_chunk" });
                try obj.put(a, "messageId", .{ .string = c.message_id });
                try obj.put(a, "content", try c.content.toJson(a));
            },
            .agent_thought => |m| {
                try obj.put(a, "sessionUpdate", .{ .string = "agent_thought" });
                try obj.put(a, "messageId", .{ .string = m.message_id });
                if (m.content) |blocks| try putBlocks(a, &obj, blocks);
            },
            .state_update => |st| {
                try obj.put(a, "sessionUpdate", .{ .string = "state_update" });
                try st.putFields(a, &obj);
            },
            .tool_call_update => |tc| {
                try obj.put(a, "sessionUpdate", .{ .string = "tool_call_update" });
                try tc.putFields(a, &obj);
            },
            .tool_call_content_chunk => |cc| {
                try obj.put(a, "sessionUpdate", .{ .string = "tool_call_content_chunk" });
                try obj.put(a, "toolCallId", .{ .string = cc.tool_call_id });
                try obj.put(a, "content", try cc.content.toJson(a));
            },
            .compaction_update => |cu| {
                try obj.put(a, "sessionUpdate", .{ .string = "compaction_update" });
                try cu.putFields(a, &obj);
            },
            .usage_update => |uu| {
                try obj.put(a, "sessionUpdate", .{ .string = "usage_update" });
                try uu.putFields(a, &obj);
            },
            .config_option_update => |opts| {
                try obj.put(a, "sessionUpdate", .{ .string = "config_option_update" });
                try obj.put(a, "configOptions", try encodeConfigOptions(a, opts));
            },
            .session_info_update => |info| {
                try obj.put(a, "sessionUpdate", .{ .string = "session_info_update" });
                try info.putFields(a, &obj);
            },
            .replay_complete => {
                try obj.put(a, "sessionUpdate", .{ .string = "replay_complete" });
            },
            .unknown => |u| return u.raw,
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !SessionUpdate {
        if (val != .object) return error.InvalidParams;
        const obj = val.object;
        const tag = try reqStr(obj, "sessionUpdate");
        if (eql(u8, tag, "user_message_chunk")) {
            return .{ .user_message_chunk = .{
                .message_id = try reqStr(obj, "messageId"),
                .content = try ContentBlock.fromJson(obj.get("content") orelse return error.InvalidParams),
            } };
        }
        if (eql(u8, tag, "user_message")) {
            return .{ .user_message = .{
                .message_id = try reqStr(obj, "messageId"),
                .content = try readOptBlocks(a, obj),
            } };
        }
        if (eql(u8, tag, "agent_message_chunk")) {
            return .{ .agent_message_chunk = .{
                .message_id = try reqStr(obj, "messageId"),
                .content = try ContentBlock.fromJson(obj.get("content") orelse return error.InvalidParams),
            } };
        }
        if (eql(u8, tag, "agent_message")) {
            return .{ .agent_message = .{
                .message_id = try reqStr(obj, "messageId"),
                .content = try readOptBlocks(a, obj),
            } };
        }
        if (eql(u8, tag, "agent_thought_chunk")) {
            return .{ .agent_thought_chunk = .{
                .message_id = try reqStr(obj, "messageId"),
                .content = try ContentBlock.fromJson(obj.get("content") orelse return error.InvalidParams),
            } };
        }
        if (eql(u8, tag, "agent_thought")) {
            return .{ .agent_thought = .{
                .message_id = try reqStr(obj, "messageId"),
                .content = try readOptBlocks(a, obj),
            } };
        }
        if (eql(u8, tag, "state_update")) return .{ .state_update = try StateUpdate.fromObject(obj) };
        if (eql(u8, tag, "tool_call_update")) return .{ .tool_call_update = try ToolCallUpdate.fromObject(a, obj) };
        if (eql(u8, tag, "tool_call_content_chunk")) {
            return .{ .tool_call_content_chunk = .{
                .tool_call_id = try reqStr(obj, "toolCallId"),
                .content = try ToolCallContent.fromJson(obj.get("content") orelse return error.InvalidParams),
            } };
        }
        if (eql(u8, tag, "compaction_update")) return .{ .compaction_update = try CompactionUpdate.fromObject(a, obj) };
        if (eql(u8, tag, "usage_update")) return .{ .usage_update = try UsageUpdate.fromObject(obj) };
        if (eql(u8, tag, "config_option_update")) {
            const cv = obj.get("configOptions") orelse return error.InvalidParams;
            return .{ .config_option_update = try decodeConfigOptions(a, cv) };
        }
        if (eql(u8, tag, "session_info_update")) return .{ .session_info_update = try SessionInfoUpdate.fromObject(obj) };
        if (eql(u8, tag, "replay_complete")) return .replay_complete;
        return .{ .unknown = .{ .tag = tag, .raw = val } };
    }
};

pub const UpdateSessionNotification = struct {
    session_id: Text,
    update: SessionUpdate,

    pub fn toJson(self: UpdateSessionNotification, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        try obj.put(a, "update", try self.update.toJson(a));
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !UpdateSessionNotification {
        if (val != .object) return error.InvalidParams;
        const sid = try reqStr(val.object, "sessionId");
        const uv = val.object.get("update") orelse return error.InvalidParams;
        return .{ .session_id = sid, .update = try SessionUpdate.fromJson(a, uv) };
    }
};

// ---------------------------------------------------------------------------
// Reverse-call (permission / elicitation) and auth wire types
// ---------------------------------------------------------------------------

pub const PermissionOption = struct {
    option_id: Text,
    name: Text,
    kind: Text,

    pub fn toJson(self: PermissionOption, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "optionId", .{ .string = self.option_id });
        try obj.put(a, "name", .{ .string = self.name });
        try obj.put(a, "kind", .{ .string = self.kind });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !PermissionOption {
        if (val != .object) return error.InvalidParams;
        return .{
            .option_id = try reqStr(val.object, "optionId"),
            .name = try reqStr(val.object, "name"),
            .kind = try reqStr(val.object, "kind"),
        };
    }
};

pub const PermissionSubject = union(enum) {
    tool_call: ToolCallUpdate,
    command: struct {
        command: Text,
        cwd: Text,
        tool_call_id: ?Text = null,
        terminal_id: ?Text = null,
    },
    other: struct {
        kind: Text,
        raw: V,
    },

    pub fn toJson(self: PermissionSubject, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        switch (self) {
            .tool_call => |tc| {
                try obj.put(a, "type", .{ .string = "tool_call" });
                var tc_obj: std.json.ObjectMap = .empty;
                try tc.putFields(a, &tc_obj);
                try obj.put(a, "toolCall", .{ .object = tc_obj });
            },
            .command => |cmd| {
                try obj.put(a, "type", .{ .string = "command" });
                try obj.put(a, "command", .{ .string = cmd.command });
                try obj.put(a, "cwd", .{ .string = cmd.cwd });
                if (cmd.tool_call_id) |tid| try obj.put(a, "toolCallId", .{ .string = tid });
                if (cmd.terminal_id) |term| try obj.put(a, "terminalId", .{ .string = term });
            },
            .other => |o| {
                if (o.raw == .object) return o.raw;
                try obj.put(a, "type", .{ .string = o.kind });
            },
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !PermissionSubject {
        if (val != .object) return error.InvalidParams;
        const kind = try reqStr(val.object, "type");
        if (eql(u8, kind, "tool_call")) {
            const tv = val.object.get("toolCall") orelse return error.InvalidParams;
            if (tv != .object) return error.InvalidParams;
            return .{ .tool_call = try ToolCallUpdate.fromObject(a, tv.object) };
        }
        if (eql(u8, kind, "command")) {
            return .{ .command = .{
                .command = try reqStr(val.object, "command"),
                .cwd = try reqStr(val.object, "cwd"),
                .tool_call_id = try optStr(val.object, "toolCallId"),
                .terminal_id = try optStr(val.object, "terminalId"),
            } };
        }
        return .{ .other = .{ .kind = kind, .raw = val } };
    }
};

pub const RequestPermissionRequest = struct {
    session_id: Text,
    title: Text,
    description: ?Text = null,
    subject: ?PermissionSubject = null,
    options: []const PermissionOption,

    pub fn toJson(self: RequestPermissionRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "sessionId", .{ .string = self.session_id });
        try obj.put(a, "title", .{ .string = self.title });
        if (self.description) |d| try obj.put(a, "description", .{ .string = d });
        if (self.subject) |sub| try obj.put(a, "subject", try sub.toJson(a));
        var arr = std.json.Array.init(a);
        for (self.options) |opt| try arr.append(try opt.toJson(a));
        try obj.put(a, "options", .{ .array = arr });
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !RequestPermissionRequest {
        if (val != .object) return error.InvalidParams;
        const ov = val.object.get("options") orelse return error.InvalidParams;
        if (ov != .array or ov.array.items.len == 0) return error.InvalidParams;
        var list: std.ArrayList(PermissionOption) = .empty;
        for (ov.array.items) |it| try list.append(a, try PermissionOption.fromJson(it));
        const subject: ?PermissionSubject = if (val.object.get("subject")) |sv|
            (if (sv == .null) null else try PermissionSubject.fromJson(a, sv))
        else
            null;
        return .{
            .session_id = try reqStr(val.object, "sessionId"),
            .title = try reqStr(val.object, "title"),
            .description = try optStr(val.object, "description"),
            .subject = subject,
            .options = list.items,
        };
    }
};

pub const RequestPermissionOutcome = union(enum) {
    cancelled,
    selected: Text,
    other: Text,

    pub fn toJson(self: RequestPermissionOutcome, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        switch (self) {
            .cancelled => try obj.put(a, "outcome", .{ .string = "cancelled" }),
            .selected => |oid| {
                try obj.put(a, "outcome", .{ .string = "selected" });
                try obj.put(a, "optionId", .{ .string = oid });
            },
            .other => |tag| try obj.put(a, "outcome", .{ .string = tag }),
        }
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !RequestPermissionOutcome {
        if (val != .object) return error.InvalidParams;
        const tag = try reqStr(val.object, "outcome");
        if (eql(u8, tag, "cancelled")) return .cancelled;
        if (eql(u8, tag, "selected")) return .{ .selected = try reqStr(val.object, "optionId") };
        return .{ .other = tag };
    }
};

pub const RequestPermissionResponse = struct {
    outcome: RequestPermissionOutcome,

    pub fn toJson(self: RequestPermissionResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "outcome", try self.outcome.toJson(a));
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !RequestPermissionResponse {
        if (val != .object) return error.InvalidParams;
        const ov = val.object.get("outcome") orelse return error.InvalidParams;
        return .{ .outcome = try RequestPermissionOutcome.fromJson(ov) };
    }
};

pub const CreateElicitationRequest = struct {
    mode: Text,
    message: Text,
    session_id: ?Text = null,
    tool_call_id: ?Text = null,
    request_id: ?RequestId = null,
    elicitation_id: ?Text = null,
    url: ?Text = null,
    requested_schema: ?V = null,

    pub fn toJson(self: CreateElicitationRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "mode", .{ .string = self.mode });
        try obj.put(a, "message", .{ .string = self.message });
        if (self.request_id) |rid| {
            try obj.put(a, "requestId", rid.toJson());
        } else {
            if (self.session_id) |s| try obj.put(a, "sessionId", .{ .string = s });
            if (self.tool_call_id) |tc| try obj.put(a, "toolCallId", .{ .string = tc });
        }
        if (self.elicitation_id) |eid| try obj.put(a, "elicitationId", .{ .string = eid });
        if (self.url) |u| try obj.put(a, "url", .{ .string = u });
        if (self.requested_schema) |rs| try obj.put(a, "requestedSchema", rs);
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !CreateElicitationRequest {
        if (val != .object) return error.InvalidParams;
        const req_id: ?RequestId = if (val.object.get("requestId")) |rv|
            (if (rv == .null) null else RequestId.fromJson(rv) catch return error.InvalidParams)
        else
            null;
        return .{
            .mode = try reqStr(val.object, "mode"),
            .message = try reqStr(val.object, "message"),
            .session_id = try optStr(val.object, "sessionId"),
            .tool_call_id = try optStr(val.object, "toolCallId"),
            .request_id = req_id,
            .elicitation_id = try optStr(val.object, "elicitationId"),
            .url = try optStr(val.object, "url"),
            .requested_schema = val.object.get("requestedSchema"),
        };
    }
};

pub const CreateElicitationResponse = union(enum) {
    accept: ?V,
    decline,
    cancel,
    other: Text,

    pub fn toJson(self: CreateElicitationResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        switch (self) {
            .accept => |content| {
                try obj.put(a, "action", .{ .string = "accept" });
                if (content) |c| try obj.put(a, "content", c);
            },
            .decline => try obj.put(a, "action", .{ .string = "decline" }),
            .cancel => try obj.put(a, "action", .{ .string = "cancel" }),
            .other => |tag| try obj.put(a, "action", .{ .string = tag }),
        }
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !CreateElicitationResponse {
        if (val != .object) return error.InvalidParams;
        const action = try reqStr(val.object, "action");
        if (eql(u8, action, "accept")) {
            const c = if (val.object.get("content")) |cv| (if (cv == .null) null else cv) else null;
            return .{ .accept = c };
        }
        if (eql(u8, action, "decline")) return .decline;
        if (eql(u8, action, "cancel")) return .cancel;
        return .{ .other = action };
    }
};

pub const CompleteElicitationNotification = struct {
    elicitation_id: Text,

    pub fn toJson(self: CompleteElicitationNotification, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "elicitationId", .{ .string = self.elicitation_id });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !CompleteElicitationNotification {
        if (val != .object) return error.InvalidParams;
        return .{ .elicitation_id = try reqStr(val.object, "elicitationId") };
    }
};

pub const AuthState = enum {
    authenticated,
    unauthenticated,
    not_required,
    unknown,

    pub fn str(self: AuthState) Text {
        return @tagName(self);
    }

    pub fn parse(s: Text) AuthState {
        return std.meta.stringToEnum(AuthState, s) orelse .unknown;
    }
};

pub const AuthAccount = struct {
    label: Text,
    description: ?Text = null,
    active: ?bool = null,
    name: ?Text = null,
    email: ?Text = null,
    organization: ?Text = null,

    pub fn toJson(self: AuthAccount, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "label", .{ .string = self.label });
        if (self.description) |d| try obj.put(a, "description", .{ .string = d });
        if (self.active) |ac| try obj.put(a, "active", .{ .bool = ac });
        if (self.name) |n| try obj.put(a, "name", .{ .string = n });
        if (self.email) |e| try obj.put(a, "email", .{ .string = e });
        if (self.organization) |o| try obj.put(a, "organization", .{ .string = o });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !AuthAccount {
        if (val != .object) return error.InvalidParams;
        const active: ?bool = if (val.object.get("active")) |av| switch (av) {
            .null => null,
            .bool => |b| b,
            else => null,
        } else null;
        return .{
            .label = try reqStr(val.object, "label"),
            .description = try optStr(val.object, "description"),
            .active = active,
            .name = try optStr(val.object, "name"),
            .email = try optStr(val.object, "email"),
            .organization = try optStr(val.object, "organization"),
        };
    }
};

pub const AuthStatusResponse = struct {
    state: AuthState,
    accounts: []const AuthAccount = &.{},

    pub fn toJson(self: AuthStatusResponse, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "state", .{ .string = self.state.str() });
        if (self.accounts.len != 0) {
            var arr = std.json.Array.init(a);
            for (self.accounts) |acct| try arr.append(try acct.toJson(a));
            try obj.put(a, "accounts", .{ .array = arr });
        }
        return .{ .object = obj };
    }

    pub fn fromJson(a: Allocator, val: V) !AuthStatusResponse {
        if (val != .object) return error.InvalidParams;
        const state = AuthState.parse(try reqStr(val.object, "state"));
        var list: std.ArrayList(AuthAccount) = .empty;
        if (val.object.get("accounts")) |av| {
            if (av == .array) {
                for (av.array.items) |it| {
                    const acct = AuthAccount.fromJson(it) catch continue;
                    try list.append(a, acct);
                }
            }
        }
        return .{ .state = state, .accounts = list.items };
    }
};

pub const AuthStatusUpdateNotification = AuthStatusResponse;

pub const LoginAuthRequest = struct {
    method_id: Text,

    pub fn toJson(self: LoginAuthRequest, a: Allocator) !V {
        var obj: std.json.ObjectMap = .empty;
        try obj.put(a, "methodId", .{ .string = self.method_id });
        return .{ .object = obj };
    }

    pub fn fromJson(val: V) !LoginAuthRequest {
        if (val != .object) return error.InvalidParams;
        return .{ .method_id = try reqStr(val.object, "methodId") };
    }
};

/// Formats UTC epoch milliseconds as an RFC 3339 date-time string (`YYYY-MM-DDTHH:MM:SS.sssZ`).
pub fn formatRfc3339(buf: *[32]u8, epoch_ms: u64) []const u8 {
    const total_secs = epoch_ms / 1000;
    const ms: u16 = @intCast(epoch_ms % 1000);
    const secs_of_day: u32 = @intCast(total_secs % 86400);
    const hour: u8 = @intCast(secs_of_day / 3600);
    const minute: u8 = @intCast((secs_of_day % 3600) / 60);
    const second: u8 = @intCast(secs_of_day % 60);

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    const z: i64 = @as(i64, @intCast(total_secs / 86400)) + 719468;
    const era: i64 = @divFloor(z, 146097);
    const doe: u64 = @intCast(z - era * 146097);
    const yoe: u64 = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    var year: i64 = @as(i64, @intCast(yoe)) + era * 400;
    const doy: u64 = doe - (365 * yoe + yoe / 4 - yoe / 100);
    const mp: u64 = (5 * doy + 2) / 153;
    const day: u8 = @intCast(doy - (153 * mp + 2) / 5 + 1);
    const month: u8 = @intCast(if (mp < 10) mp + 3 else mp - 9);
    if (month <= 2) year += 1;
    const y_clamped: u32 = @intCast(@max(0, @min(9999, year)));

    return std.fmt.bufPrint(buf, "{d:0>4}-{d:0>2}-{d:0>2}T{d:0>2}:{d:0>2}:{d:0>2}.{d:0>3}Z", .{
        y_clamped, month, day, hour, minute, second, ms,
    }) catch unreachable;
}

// ---------------------------------------------------------------------------
// Internal JSON helpers
// ---------------------------------------------------------------------------

fn hasObject(obj: std.json.ObjectMap, key: Text) bool {
    const val = obj.get(key) orelse return false;
    return val == .object;
}

fn reqStr(obj: std.json.ObjectMap, key: Text) !Text {
    const val = obj.get(key) orelse return error.InvalidParams;
    if (val != .string) return error.InvalidParams;
    return val.string;
}

fn optStr(obj: std.json.ObjectMap, key: Text) !?Text {
    const val = obj.get(key) orelse return null;
    return switch (val) {
        .null => null,
        .string => |s| s,
        else => error.InvalidParams,
    };
}

fn putPatchStr(a: Allocator, obj: *std.json.ObjectMap, key: Text, patch: Patch(Text)) !void {
    switch (patch) {
        .omit => {},
        .clear => try obj.put(a, key, .null),
        .set => |s| try obj.put(a, key, .{ .string = s }),
    }
}

fn readPatchStr(obj: std.json.ObjectMap, key: Text) !Patch(Text) {
    const val = obj.get(key) orelse return .omit;
    return switch (val) {
        .null => .clear,
        .string => |s| .{ .set = s },
        else => error.InvalidParams,
    };
}

fn putBlocks(a: Allocator, obj: *std.json.ObjectMap, blocks: []const ContentBlock) !void {
    var arr = std.json.Array.init(a);
    for (blocks) |blk| try arr.append(try blk.toJson(a));
    try obj.put(a, "content", .{ .array = arr });
}

fn readOptBlocks(a: Allocator, obj: std.json.ObjectMap) !?[]const ContentBlock {
    const val = obj.get("content") orelse return null;
    return switch (val) {
        .null => null,
        .array => |arr| blk: {
            var list: std.ArrayList(ContentBlock) = .empty;
            for (arr.items) |it| try list.append(a, try ContentBlock.fromJson(it));
            break :blk list.items;
        },
        else => error.InvalidParams,
    };
}

test "ACP v2 wire golden round trips and error code envelopes" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    // Initialize handshake uses empty objects for capabilities.
    const init_resp: InitializeResponse = .{
        .info = .{ .name = "octoii", .version = "0.1.0-dev", .title = "Octoii" },
        .capabilities = .{
            .session = .{
                .prompt = .{ .image = true },
                .delete = true,
                .options = true,
                .title = true,
            },
        },
    };
    const encoded_init = try encodeResponse(a, .{ .integer = 1 }, try init_resp.toJson(a));
    try t.expect(std.mem.find(u8, encoded_init, "\"image\":{}") != null);
    try t.expect(std.mem.find(u8, encoded_init, "\"delete\":{}") != null);
    try t.expect(std.mem.find(u8, encoded_init, "\"options\":{}") != null);
    try t.expect(std.mem.find(u8, encoded_init, "\"title\":{}") != null);
    const decoded_msg = try decodeMessage(a, encoded_init);
    const parsed_init = try InitializeResponse.fromJson(a, decoded_msg.response.result);
    try t.expectEqual(protocol_version, parsed_init.protocol_version);
    try t.expect(parsed_init.capabilities.session.?.prompt.?.image);
    try t.expect(parsed_init.capabilities.session.?.delete);

    // -32022 carries required UnsupportedProtocolVersionErrorData.
    const ver_err = try RpcError.unsupportedVersion(a, 1);
    const encoded_err = try encodeError(a, .{ .integer = 2 }, ver_err);
    const decoded_err = try decodeMessage(a, encoded_err);
    try t.expectEqual(ErrorCode.unsupported_protocol_version, decoded_err.err.@"error".code);
    const data_obj = decoded_err.err.@"error".data.?.object;
    try t.expectEqual(@as(i64, 1), data_obj.get("requested").?.integer);
    try t.expectEqual(@as(i64, 2), data_obj.get("supported").?.array.items[0].integer);

    // SetSessionConfigOptionRequest uses type="id" + value.
    const set_req: SetSessionConfigOptionRequest = .{
        .session_id = "sess-1",
        .config_id = "model",
        .value = .{ .id = "local/fixture" },
    };
    const set_wire = try encodeRequest(a, .{ .string = "req-1" }, methods.session_set_config_option, try set_req.toJson(a));
    const parsed_set_msg = try decodeMessage(a, set_wire);
    const parsed_set = try SetSessionConfigOptionRequest.fromJson(parsed_set_msg.request.params.?);
    try t.expectEqualStrings("model", parsed_set.config_id);
    try t.expectEqualStrings("local/fixture", parsed_set.value.id);

    // ToolCallUpdate preserves tri-state omit / clear / set.
    const tc_update: SessionUpdate = .{ .tool_call_update = .{
        .tool_call_id = "call-1",
        .title = .clear,
        .status = .{ .set = .completed },
    } };
    const notif_wire = try encodeNotification(a, methods.session_update, try (UpdateSessionNotification{
        .session_id = "sess-1",
        .update = tc_update,
    }).toJson(a));
    const parsed_notif = try decodeMessage(a, notif_wire);
    const parsed_update = try UpdateSessionNotification.fromJson(a, parsed_notif.notification.params.?);
    try t.expect(parsed_update.update.tool_call_update.name == .omit);
    try t.expect(parsed_update.update.tool_call_update.title == .clear);
    try t.expectEqual(ToolCallStatus.completed, parsed_update.update.tool_call_update.status.set);

    // RFC 3339 timestamp formatting.
    var ts_buf: [32]u8 = undefined;
    try t.expectEqualStrings("1970-01-01T00:00:00.000Z", formatRfc3339(&ts_buf, 0));
    try t.expectEqualStrings("2026-12-31T00:00:00.123Z", formatRfc3339(&ts_buf, 1798675200123));

    // SessionConfigOption supports boolean, grouped select, and forward-compatible other variants.
    const bool_resp_json = try std.json.parseFromSliceLeaky(V, a,
        \\{"sessionId":"sid","configOptions":[{"type":"boolean","configId":"auto","name":"Auto","currentValue":true}]}
    , .{});
    const bool_resp = try NewSessionResponse.fromJson(a, bool_resp_json);
    try t.expectEqual(SessionConfigOption.Kind.boolean, bool_resp.config_options[0].kind);
    try t.expect(bool_resp.config_options[0].current_bool);

    const grouped_resp_json = try std.json.parseFromSliceLeaky(V, a,
        \\{"sessionId":"sid","configOptions":[{"type":"select","configId":"model","name":"Model","currentValue":"a","options":[{"groupId":"g","name":"Group","options":[{"value":"a","name":"A"}]}]},{"type":"_slider","configId":"slider","name":"Threshold","currentValue":42,"min":0,"max":100}]}
    , .{});
    const grouped_resp = try NewSessionResponse.fromJson(a, grouped_resp_json);
    try t.expectEqual(@as(usize, 2), grouped_resp.config_options.len);
    try t.expectEqual(@as(usize, 1), grouped_resp.config_options[0].groups.len);
    try t.expectEqualStrings("g", grouped_resp.config_options[0].groups[0].group_id);
    try t.expectEqualStrings("a", grouped_resp.config_options[0].options[0].value);
    try t.expectEqual(SessionConfigOption.Kind.other, grouped_resp.config_options[1].kind);
    try t.expectEqualStrings("_slider", grouped_resp.config_options[1].other_type.?);
    const roundtripped = try grouped_resp.toJson(a);
    const slider_obj = roundtripped.object.get("configOptions").?.array.items[1].object;
    try t.expectEqual(@as(i64, 42), slider_obj.get("currentValue").?.integer);
    try t.expectEqual(@as(i64, 0), slider_obj.get("min").?.integer);
    try t.expectEqual(@as(i64, 100), slider_obj.get("max").?.integer);
    // Test Stage 2B wire types: McpServer (stdio/http + validation), PermissionSubject, AuthStatus, AuthMethod.
    const mcp_json = try std.json.parseFromSliceLeaky(V, a,
        \\{"cwd":"/work","mcpServers":[{"type":"stdio","name":"fs","command":"/usr/bin/env","args":["echo"],"env":[{"name":"FOO","value":"1"}]},{"type":"http","name":"api","url":"https://example.invalid/mcp","headers":[{"name":"X-Custom","value":"ok"}]}]}
    , .{});
    const new_with_mcp = try NewSessionRequest.fromJson(a, mcp_json);
    try t.expectEqual(@as(usize, 2), new_with_mcp.mcp_servers.len);
    try t.expectEqualStrings("fs", new_with_mcp.mcp_servers[0].serverName());
    try t.expectEqualStrings("api", new_with_mcp.mcp_servers[1].serverName());

    // Relative stdio command, duplicate names, and reserved Host / Mcp-Param-* headers are rejected.
    const bad_mcp_rel = try std.json.parseFromSliceLeaky(V, a,
        \\{"cwd":"/work","mcpServers":[{"type":"stdio","name":"bad","command":"relative/bin"}]}
    , .{});
    try t.expectError(error.InvalidParams, NewSessionRequest.fromJson(a, bad_mcp_rel));
    const bad_mcp_hdr = try std.json.parseFromSliceLeaky(V, a,
        \\{"cwd":"/work","mcpServers":[{"type":"http","name":"bad","url":"https://example.invalid","headers":[{"name":"Host","value":"evil"}]}]}
    , .{});
    try t.expectError(error.InvalidParams, NewSessionRequest.fromJson(a, bad_mcp_hdr));
    const bad_mcp_param = try std.json.parseFromSliceLeaky(V, a,
        \\{"cwd":"/work","mcpServers":[{"type":"http","name":"bad","url":"https://example.invalid","headers":[{"name":"Mcp-Param-X","value":"1"}]}]}
    , .{});
    try t.expectError(error.InvalidParams, NewSessionRequest.fromJson(a, bad_mcp_param));

    // RequestPermissionRequest with tool_call subject round-trip.
    const perm_req: RequestPermissionRequest = .{
        .session_id = "s1",
        .title = "Allow write?",
        .description = "Write note.txt",
        .subject = .{ .tool_call = .{
            .tool_call_id = "9",
            .name = .{ .set = "write" },
            .kind = .{ .set = .edit },
            .status = .{ .set = .pending },
        } },
        .options = &.{.{ .option_id = "allow_once", .name = "Allow once", .kind = "allow_once" }},
    };
    const perm_parsed = try RequestPermissionRequest.fromJson(a, try perm_req.toJson(a));
    try t.expectEqualStrings("9", perm_parsed.subject.?.tool_call.tool_call_id);

    // AuthStatusResponse with accounts round-trip.
    const auth_resp: AuthStatusResponse = .{
        .state = .authenticated,
        .accounts = &.{.{ .label = "OpenAI API key", .description = "Environment variable", .active = true }},
    };
    const auth_parsed = try AuthStatusResponse.fromJson(a, try auth_resp.toJson(a));
    try t.expectEqual(AuthState.authenticated, auth_parsed.state);
    try t.expectEqual(@as(usize, 1), auth_parsed.accounts.len);
    try t.expectEqualStrings("OpenAI API key", auth_parsed.accounts[0].label);
}

test "fuzz ACP v2 JSON-RPC and SessionUpdate decoders" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            const a = arena.allocator();
            var buf: [4096]u8 = undefined;
            const raw = buf[0..smith.slice(&buf)];
            const msg = decodeMessage(a, raw) catch return;
            switch (msg) {
                .request => |r| if (r.params) |p| {
                    _ = InitializeRequest.fromJson(p) catch {};
                    _ = NewSessionRequest.fromJson(a, p) catch {};
                    _ = ResumeSessionRequest.fromJson(a, p) catch {};
                    _ = PromptRequest.fromJson(a, p) catch {};
                    _ = SetSessionConfigOptionRequest.fromJson(p) catch {};
                    _ = SetSessionTitleRequest.fromJson(p) catch {};
                    _ = RequestPermissionRequest.fromJson(a, p) catch {};
                    _ = CreateElicitationRequest.fromJson(p) catch {};
                    _ = LoginAuthRequest.fromJson(p) catch {};
                },
                .notification => |n| if (n.params) |p| {
                    _ = UpdateSessionNotification.fromJson(a, p) catch {};
                    _ = CancelRequestNotification.fromJson(p) catch {};
                    _ = AuthStatusUpdateNotification.fromJson(a, p) catch {};
                    _ = CompleteElicitationNotification.fromJson(p) catch {};
                },
                .response => |r| {
                    _ = InitializeResponse.fromJson(a, r.result) catch {};
                    _ = ListSessionsResponse.fromJson(a, r.result) catch {};
                    _ = AuthStatusResponse.fromJson(a, r.result) catch {};
                    _ = RequestPermissionResponse.fromJson(r.result) catch {};
                    _ = CreateElicitationResponse.fromJson(r.result) catch {};
                },
                .err => {},
            }
        }
    }.check, .{});
}
