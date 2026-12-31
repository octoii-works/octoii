//! Bidirectional ACP v2 Client.
//! Sends requests/notifications, tracks per-session projected SessionState,
//! dispatches streaming `session/update` notifications, and answers Agent
//! reverse calls (`session/request_permission`, `elicitation/create`).
const std = @import("std");
const protocol = @import("protocol.zig");
const state_mod = @import("session_state.zig");
const transport_mod = @import("transport.zig");
const Allocator = std.mem.Allocator;
const Io = std.Io;
const V = std.json.Value;
const Text = []const u8;
const eql = std.mem.eql;

pub const Transport = transport_mod.Transport;
pub const SessionState = state_mod.SessionState;

pub const UpdateCallback = struct {
    context: *anyopaque,
    on_update: *const fn (*anyopaque, Text, protocol.SessionUpdate) void,
};

pub const ReverseHandlers = struct {
    context: *anyopaque,
    request_permission: ?*const fn (*anyopaque, Allocator, u64, protocol.RequestId, protocol.RequestPermissionRequest) anyerror!protocol.RequestPermissionResponse = null,
    elicitation_create: ?*const fn (*anyopaque, Allocator, u64, protocol.RequestId, protocol.CreateElicitationRequest) anyerror!protocol.CreateElicitationResponse = null,
    elicitation_complete: ?*const fn (*anyopaque, Text) void = null,
    auth_status_update: ?*const fn (*anyopaque, protocol.AuthStatusUpdateNotification) void = null,
    cancel_request: ?*const fn (*anyopaque, protocol.RequestId) void = null,
    on_reverse_done: ?*const fn (*anyopaque, u64) void = null,
    on_disconnect: ?*const fn (*anyopaque) void = null,
};

pub const RpcCallError = error{
    RpcError,
    UnsupportedProtocolVersion,
    InvalidParams,
    InvalidRequest,
    MethodNotFound,
    ResourceNotFound,
    RequestCancelled,
    Disconnected,
    Timeout,
    OutOfMemory,
};

pub const LastRpcError = struct {
    code: i32,
    message: []u8,
};

const PendingCall = struct {
    id: i64,
    done: Io.Event = .unset,
    response_bytes: ?[]u8 = null,
    err_code: ?i32 = null,
    err_message: ?[]u8 = null,
    closed: bool = false,
};

const TrackedSession = struct {
    id: []u8,
    state: SessionState,
    idle_epoch: u64 = 0,
    wait_after_epoch: u64 = 0,

    fn deinit(self: *TrackedSession, gpa: Allocator) void {
        gpa.free(self.id);
        self.state.deinit();
    }
};

pub const Client = struct {
    gpa: Allocator,
    io: Io,
    transport: Transport,
    observer: ?UpdateCallback = null,
    handlers: ?ReverseHandlers = null,
    lock: Io.Mutex = .init,
    next_id: i64 = 1,
    next_reverse_seq: u64 = 1,
    pending: std.ArrayList(*PendingCall) = .empty,
    sessions: std.ArrayList(*TrackedSession) = .empty,
    state_changed: Io.Event = .unset,
    reader_task: ?Io.Future(void) = null,
    reader_done: Io.Event = .unset,
    reader_stopped: std.atomic.Value(bool) = .init(false),
    last_error: ?LastRpcError = null,

    pub fn init(gpa: Allocator, io: Io, transport: Transport) Client {
        return .{ .gpa = gpa, .io = io, .transport = transport };
    }

    pub fn start(self: *Client) !void {
        if (self.reader_task != null) return;
        self.reader_done.reset();
        self.reader_stopped.store(false, .release);
        self.reader_task = try self.io.concurrent(readerLoop, .{self});
    }

    pub fn stop(self: *Client) void {
        self.transport.close();
        if (self.reader_task) |*task| {
            // Allow buffered in-memory notifications to drain briefly, then cancel
            // any blocking read (e.g. borrowed-fd StdioTransport with open peer).
            self.reader_done.waitTimeout(self.io, .{ .duration = .{
                .clock = .awake,
                .raw = .fromMilliseconds(10),
            } }) catch {};
            if (self.reader_stopped.load(.acquire)) {
                task.await(self.io);
            } else {
                task.cancel(self.io);
            }
            self.reader_task = null;
        }
    }

    pub fn deinit(self: *Client) void {
        self.stop();
        for (self.sessions.items) |s| {
            s.deinit(self.gpa);
            self.gpa.destroy(s);
        }
        self.sessions.deinit(self.gpa);
        self.pending.deinit(self.gpa);
        if (self.last_error) |e| self.gpa.free(e.message);
    }

    pub fn initialize(
        self: *Client,
        a: Allocator,
        req: protocol.InitializeRequest,
    ) !protocol.InitializeResponse {
        const result = try self.call(a, protocol.methods.initialize, try req.toJson(a));
        const resp = try protocol.InitializeResponse.fromJson(a, result);
        if (resp.protocol_version != protocol.protocol_version) return error.UnsupportedProtocolVersion;
        return resp;
    }

    pub fn newSession(self: *Client, a: Allocator, cwd: Text) !protocol.NewSessionResponse {
        return self.newSessionWithRequest(a, .{ .cwd = cwd });
    }

    pub fn newSessionWithRequest(self: *Client, a: Allocator, req: protocol.NewSessionRequest) !protocol.NewSessionResponse {
        const result = try self.call(a, protocol.methods.session_new, try req.toJson(a));
        const resp = try protocol.NewSessionResponse.fromJson(a, result);
        try self.lock.lock(self.io);
        defer self.lock.unlock(self.io);
        const s = try self.ensureSessionLocked(resp.session_id);
        if (s.state.foreground == .unknown) s.state.foreground = .idle;
        if (resp.config_options.len != 0) try s.state.replaceConfigOptions(resp.config_options);
        return resp;
    }

    pub fn resumeSession(self: *Client, a: Allocator, req: protocol.ResumeSessionRequest) !protocol.ResumeSessionResponse {
        const result = try self.call(a, protocol.methods.session_resume, try req.toJson(a));
        const resp = try protocol.ResumeSessionResponse.fromJson(a, result);
        try self.lock.lock(self.io);
        defer self.lock.unlock(self.io);
        const s = try self.ensureSessionLocked(req.session_id);
        if (resp.config_options.len != 0) try s.state.replaceConfigOptions(resp.config_options);
        return resp;
    }

    pub fn listSessions(self: *Client, a: Allocator, req: protocol.ListSessionsRequest) !protocol.ListSessionsResponse {
        const result = try self.call(a, protocol.methods.session_list, try req.toJson(a));
        return protocol.ListSessionsResponse.fromJson(a, result);
    }

    pub fn closeSession(self: *Client, a: Allocator, session_id: Text) !void {
        _ = try self.call(a, protocol.methods.session_close, try (protocol.SessionIdParam{ .session_id = session_id }).toJson(a));
    }

    pub fn deleteSession(self: *Client, a: Allocator, session_id: Text) !void {
        _ = try self.call(a, protocol.methods.session_delete, try (protocol.SessionIdParam{ .session_id = session_id }).toJson(a));
    }

    pub fn sessionOptions(self: *Client, a: Allocator, req: protocol.SessionOptionsRequest) !protocol.SessionOptionsResponse {
        const result = try self.call(a, protocol.methods.session_options, try req.toJson(a));
        return protocol.SessionOptionsResponse.fromJson(a, result);
    }

    pub fn setConfigOption(self: *Client, a: Allocator, req: protocol.SetSessionConfigOptionRequest) !protocol.SetSessionConfigOptionResponse {
        const result = try self.call(a, protocol.methods.session_set_config_option, try req.toJson(a));
        const resp = try protocol.SetSessionConfigOptionResponse.fromJson(a, result);
        try self.lock.lock(self.io);
        defer self.lock.unlock(self.io);
        const s = try self.ensureSessionLocked(req.session_id);
        try s.state.replaceConfigOptions(resp.config_options);
        return resp;
    }

    pub fn setTitle(self: *Client, a: Allocator, session_id: Text, title: Text) !protocol.SetSessionTitleResponse {
        const req: protocol.SetSessionTitleRequest = .{ .session_id = session_id, .title = title };
        const result = try self.call(a, protocol.methods.session_set_title, try req.toJson(a));
        return protocol.SetSessionTitleResponse.fromJson(result);
    }

    pub fn prompt(self: *Client, a: Allocator, req: protocol.PromptRequest) !protocol.PromptResponse {
        {
            try self.lock.lock(self.io);
            defer self.lock.unlock(self.io);
            const s = try self.ensureSessionLocked(req.session_id);
            s.wait_after_epoch = s.idle_epoch;
        }
        const result = try self.call(a, protocol.methods.session_prompt, try req.toJson(a));
        return protocol.PromptResponse.fromJson(result);
    }

    pub fn cancelSession(self: *Client, a: Allocator, session_id: Text) !void {
        const payload = try protocol.encodeNotification(
            a,
            protocol.methods.session_cancel,
            try (protocol.SessionIdParam{ .session_id = session_id }).toJson(a),
        );
        try self.transport.writeFrame(payload);
    }

    pub fn cancelToolCall(self: *Client, a: Allocator, session_id: Text, tool_call_id: Text) !void {
        const req: protocol.CancelToolCallRequest = .{ .session_id = session_id, .tool_call_id = tool_call_id };
        _ = try self.call(a, protocol.methods.tool_call_cancel, try req.toJson(a));
    }

    pub fn authStatus(self: *Client, a: Allocator) !protocol.AuthStatusResponse {
        const result = try self.call(a, protocol.methods.auth_status, .{ .object = .empty });
        return protocol.AuthStatusResponse.fromJson(a, result);
    }

    pub fn authLogin(self: *Client, a: Allocator, method_id: Text) !void {
        const req: protocol.LoginAuthRequest = .{ .method_id = method_id };
        _ = try self.call(a, protocol.methods.auth_login, try req.toJson(a));
    }

    pub fn authLogout(self: *Client, a: Allocator) !void {
        _ = try self.call(a, protocol.methods.auth_logout, .{ .object = .empty });
    }

    pub fn cancelRequest(self: *Client, a: Allocator, request_id: protocol.RequestId) !void {
        const payload = try protocol.encodeNotification(
            a,
            protocol.methods.cancel_request,
            try (protocol.CancelRequestNotification{ .request_id = request_id }).toJson(a),
        );
        try self.transport.writeFrame(payload);
    }

    pub fn waitForIdle(self: *Client, session_id: Text, timeout_ms: i64) !?protocol.StopReason {
        const start_ms = Io.Clock.awake.now(self.io).toMilliseconds();
        while (true) {
            try self.lock.lock(self.io);
            const done: ?(?protocol.StopReason) = blk: {
                if (self.findSessionLocked(session_id)) |s| {
                    if (s.idle_epoch > s.wait_after_epoch and s.state.foreground == .idle) {
                        break :blk s.state.stop_reason;
                    }
                }
                break :blk null;
            };
            self.state_changed.reset();
            self.lock.unlock(self.io);
            if (done) |sr| return sr;
            if (self.reader_stopped.load(.acquire)) return error.Disconnected;
            const elapsed = Io.Clock.awake.now(self.io).toMilliseconds() - start_ms;
            if (elapsed >= timeout_ms) return error.Timeout;
            const remaining = @max(@as(i64, 1), timeout_ms - elapsed);
            self.state_changed.waitTimeout(self.io, .{ .duration = .{
                .clock = .awake,
                .raw = .fromMilliseconds(@min(remaining, 100)),
            } }) catch |err| switch (err) {
                error.Timeout => {},
                else => return err,
            };
        }
    }

    pub fn snapshotForeground(self: *Client, session_id: Text) !state_mod.ForegroundState {
        try self.lock.lock(self.io);
        defer self.lock.unlock(self.io);
        if (self.findSessionLocked(session_id)) |s| return s.state.foreground;
        return .unknown;
    }

    /// Invokes a raw JSON-RPC method and returns the arena-owned result Value.
    pub fn call(self: *Client, a: Allocator, method: Text, params: ?V) !V {
        var slot: PendingCall = .{ .id = 0 };
        {
            try self.lock.lock(self.io);
            defer self.lock.unlock(self.io);
            if (self.reader_stopped.load(.acquire)) return error.Disconnected;
            slot.id = self.next_id;
            self.next_id += 1;
            try self.pending.append(self.gpa, &slot);
        }
        errdefer {
            self.lock.lockUncancelable(self.io);
            self.removePendingLocked(&slot);
            self.lock.unlock(self.io);
            if (slot.response_bytes) |b| {
                self.gpa.free(b);
                slot.response_bytes = null;
            }
            if (slot.err_message) |m| {
                self.gpa.free(m);
                slot.err_message = null;
            }
        }
        const frame = try protocol.encodeRequest(a, .{ .integer = slot.id }, method, params);
        try self.transport.writeFrame(frame);

        try slot.done.wait(self.io);
        {
            self.lock.lockUncancelable(self.io);
            self.removePendingLocked(&slot);
            self.lock.unlock(self.io);
        }
        if (slot.err_code) |code| {
            const msg_owned = slot.err_message;
            slot.err_message = null;
            {
                self.lock.lockUncancelable(self.io);
                defer self.lock.unlock(self.io);
                if (self.last_error) |old| self.gpa.free(old.message);
                self.last_error = if (msg_owned) |m| .{ .code = code, .message = m } else null;
            }
            return mapRpcError(code);
        }
        if (slot.response_bytes) |raw| {
            slot.response_bytes = null;
            defer self.gpa.free(raw);
            return std.json.parseFromSliceLeaky(V, a, raw, .{ .allocate = .alloc_always });
        }
        return error.Disconnected;
    }

    fn mapRpcError(code: i32) anyerror {
        return switch (code) {
            protocol.ErrorCode.unsupported_protocol_version => error.UnsupportedProtocolVersion,
            protocol.ErrorCode.invalid_params => error.InvalidParams,
            protocol.ErrorCode.invalid_request => error.InvalidRequest,
            protocol.ErrorCode.method_not_found => error.MethodNotFound,
            protocol.ErrorCode.resource_not_found => error.ResourceNotFound,
            protocol.ErrorCode.request_cancelled => error.RequestCancelled,
            else => error.RpcError,
        };
    }

    fn removePendingLocked(self: *Client, target: *PendingCall) void {
        for (self.pending.items, 0..) |item, i| {
            if (item == target) {
                _ = self.pending.swapRemove(i);
                return;
            }
        }
    }

    pub fn findSessionLocked(self: *Client, id: Text) ?*TrackedSession {
        for (self.sessions.items) |s| if (eql(u8, s.id, id)) return s;
        return null;
    }

    fn ensureSessionLocked(self: *Client, id: Text) !*TrackedSession {
        if (self.findSessionLocked(id)) |s| return s;
        const created = try self.gpa.create(TrackedSession);
        errdefer self.gpa.destroy(created);
        const owned_id = try self.gpa.dupe(u8, id);
        errdefer self.gpa.free(owned_id);
        created.* = .{
            .id = owned_id,
            .state = SessionState.init(self.gpa),
        };
        try self.sessions.append(self.gpa, created);
        return created;
    }

    fn readerLoop(self: *Client) void {
        var reverse_group: Io.Group = .init;
        defer reverse_group.cancel(self.io);
        // LIFO defer order: notify disconnect & wake pending calls/handlers BEFORE
        // `reverse_group.cancel` joins any in-flight reverse request tasks.
        defer {
            self.reader_stopped.store(true, .release);
            self.lock.lockUncancelable(self.io);
            for (self.pending.items) |slot| {
                if (slot.response_bytes == null and slot.err_code == null) {
                    slot.closed = true;
                    slot.done.set(self.io);
                }
            }
            self.state_changed.set(self.io);
            self.lock.unlock(self.io);
            if (self.handlers) |h| if (h.on_disconnect) |cb| cb(h.context);
            self.reader_done.set(self.io);
        }
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        defer arena.deinit();
        while (true) {
            _ = arena.reset(.{ .retain_with_limit = 65536 });
            const a = arena.allocator();
            const frame = (self.transport.readFrame(a) catch return) orelse return;
            const msg = protocol.decodeMessage(a, frame) catch continue;
            switch (msg) {
                .response => |resp| {
                    if (resp.id != .integer) continue;
                    const encoded = std.json.Stringify.valueAlloc(self.gpa, resp.result, .{}) catch continue;
                    self.lock.lock(self.io) catch {
                        self.gpa.free(encoded);
                        return;
                    };
                    var matched = false;
                    for (self.pending.items) |slot| {
                        if (slot.id == resp.id.integer) {
                            slot.response_bytes = encoded;
                            slot.done.set(self.io);
                            matched = true;
                            break;
                        }
                    }
                    self.lock.unlock(self.io);
                    if (!matched) self.gpa.free(encoded);
                },
                .err => |e| {
                    const rid = e.id orelse continue;
                    if (rid != .integer) continue;
                    const copy_msg = self.gpa.dupe(u8, e.@"error".message) catch null;
                    self.lock.lock(self.io) catch {
                        if (copy_msg) |m| self.gpa.free(m);
                        return;
                    };
                    var matched = false;
                    for (self.pending.items) |slot| {
                        if (slot.id == rid.integer) {
                            slot.err_code = e.@"error".code;
                            slot.err_message = copy_msg;
                            slot.done.set(self.io);
                            matched = true;
                            break;
                        }
                    }
                    self.lock.unlock(self.io);
                    if (!matched) if (copy_msg) |m| self.gpa.free(m);
                },
                .notification => |note| {
                    if (eql(u8, note.method, protocol.methods.session_update)) {
                        const params = note.params orelse continue;
                        const parsed = protocol.UpdateSessionNotification.fromJson(a, params) catch continue;
                        self.lock.lock(self.io) catch return;
                        if (self.ensureSessionLocked(parsed.session_id)) |s| {
                            s.state.apply(parsed.update) catch {};
                            if (parsed.update == .state_update and parsed.update.state_update == .idle) {
                                s.idle_epoch += 1;
                            }
                        } else |_| {}
                        self.state_changed.set(self.io);
                        self.lock.unlock(self.io);
                        if (self.observer) |obs| obs.on_update(obs.context, parsed.session_id, parsed.update);
                    } else if (eql(u8, note.method, protocol.methods.elicitation_complete)) {
                        const params = note.params orelse continue;
                        const parsed = protocol.CompleteElicitationNotification.fromJson(params) catch continue;
                        if (self.handlers) |h| if (h.elicitation_complete) |cb| cb(h.context, parsed.elicitation_id);
                    } else if (eql(u8, note.method, protocol.methods.auth_status_update)) {
                        const params = note.params orelse continue;
                        const parsed = protocol.AuthStatusUpdateNotification.fromJson(a, params) catch continue;
                        if (self.handlers) |h| if (h.auth_status_update) |cb| cb(h.context, parsed);
                    } else if (eql(u8, note.method, protocol.methods.cancel_request)) {
                        const params = note.params orelse continue;
                        const parsed = protocol.CancelRequestNotification.fromJson(params) catch continue;
                        if (self.handlers) |h| if (h.cancel_request) |cb| cb(h.context, parsed.request_id);
                    }
                },
                .request => |req| {
                    // Stamp arrival order serially on readerLoop before spawning the async
                    // reverse-request task so interactive UIs can preserve strict wire FIFO.
                    const is_interactive = eql(u8, req.method, protocol.methods.session_request_permission) or
                        eql(u8, req.method, protocol.methods.elicitation_create);
                    const seq: u64 = if (is_interactive) blk: {
                        const s = self.next_reverse_seq;
                        self.next_reverse_seq += 1;
                        break :blk s;
                    } else 0;
                    const owned_frame = self.gpa.dupe(u8, frame) catch {
                        if (seq != 0) if (self.handlers) |h| if (h.on_reverse_done) |cb| cb(h.context, seq);
                        continue;
                    };
                    reverse_group.concurrent(self.io, reverseRequestTask, .{ self, seq, owned_frame }) catch {
                        self.gpa.free(owned_frame);
                        if (seq != 0) if (self.handlers) |h| if (h.on_reverse_done) |cb| cb(h.context, seq);
                        continue;
                    };
                },
            }
        }
    }

    fn reverseRequestTask(self: *Client, seq: u64, owned_frame: []u8) void {
        defer self.gpa.free(owned_frame);
        defer if (seq != 0) if (self.handlers) |h| if (h.on_reverse_done) |cb| cb(h.context, seq);
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        defer arena.deinit();
        const a = arena.allocator();
        const msg = protocol.decodeMessage(a, owned_frame) catch return;
        if (msg == .request) {
            self.handleReverseRequest(a, seq, msg.request.id, msg.request.method, msg.request.params);
        }
    }

    fn handleReverseRequest(self: *Client, a: Allocator, seq: u64, id: protocol.RequestId, method: Text, params: ?V) void {
        if (eql(u8, method, protocol.methods.session_request_permission)) {
            const p = params orelse return self.replyErr(a, id, protocol.ErrorCode.invalid_params, "Missing params");
            const parsed = protocol.RequestPermissionRequest.fromJson(a, p) catch return self.replyErr(a, id, protocol.ErrorCode.invalid_params, "Invalid permission request");
            // Per ACP v2 x-state, upsert subject.toolCall into stored session state before showing prompt.
            if (parsed.subject) |sub| {
                if (sub == .tool_call) {
                    self.lock.lock(self.io) catch return;
                    if (self.ensureSessionLocked(parsed.session_id)) |s| {
                        s.state.apply(.{ .tool_call_update = sub.tool_call }) catch {};
                    } else |_| {}
                    self.lock.unlock(self.io);
                }
            }
            if (self.handlers) |h| if (h.request_permission) |cb| {
                const resp = cb(h.context, a, seq, id, parsed) catch return self.replyErr(a, id, protocol.ErrorCode.internal_error, "Permission handler failed");
                const wire = protocol.encodeResponse(a, id, resp.toJson(a) catch return) catch return;
                self.transport.writeFrame(wire) catch {};
                return;
            };
            const cancelled: protocol.RequestPermissionResponse = .{ .outcome = .cancelled };
            const wire = protocol.encodeResponse(a, id, cancelled.toJson(a) catch return) catch return;
            self.transport.writeFrame(wire) catch {};
            return;
        }
        if (eql(u8, method, protocol.methods.elicitation_create)) {
            const p = params orelse return self.replyErr(a, id, protocol.ErrorCode.invalid_params, "Missing params");
            const parsed = protocol.CreateElicitationRequest.fromJson(p) catch return self.replyErr(a, id, protocol.ErrorCode.invalid_params, "Invalid elicitation request");
            if (self.handlers) |h| if (h.elicitation_create) |cb| {
                const resp = cb(h.context, a, seq, id, parsed) catch return self.replyErr(a, id, protocol.ErrorCode.internal_error, "Elicitation handler failed");
                const wire = protocol.encodeResponse(a, id, resp.toJson(a) catch return) catch return;
                self.transport.writeFrame(wire) catch {};
                return;
            };
            const cancelled: protocol.CreateElicitationResponse = .cancel;
            const wire = protocol.encodeResponse(a, id, cancelled.toJson(a) catch return) catch return;
            self.transport.writeFrame(wire) catch {};
            return;
        }
        self.replyErr(a, id, protocol.ErrorCode.method_not_found, "Method not found");
    }

    fn replyErr(self: *Client, a: Allocator, id: protocol.RequestId, code: i32, message: Text) void {
        const wire = protocol.encodeError(a, id, .{ .code = code, .message = message }) catch return;
        self.transport.writeFrame(wire) catch {};
    }
};
