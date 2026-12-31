//! Terminal ACP v2 Client (`octoii --connect`).
//! Single-foreground terminal ownership: concurrent reverse RPC tasks enqueue
//! permission/elicitation requests into `UiState`'s sequence-ordered FIFO queue
//! keyed by exact JSON-RPC `RequestId` and wire arrival sequence (`seq`), while
//! only the foreground terminal loop reads stdin and presents prompts
//! (including while awaiting foreground RPCs such as `session/new`,
//! `session/resume`, and `session/prompt`).
const std = @import("std");
const acp = @import("octoii_acp");
const cli = @import("cli.zig");

const protocol = acp.protocol;
const Allocator = std.mem.Allocator;
const Io = std.Io;
const Dir = Io.Dir;
const V = std.json.Value;
const Text = []const u8;
const eql = std.mem.eql;
const native_posix = @import("builtin").os.tag == .macos or @import("builtin").os.tag == .linux;

const OwnedRequestId = union(enum) {
    integer: i64,
    string: []u8,

    fn clone(gpa: Allocator, id: protocol.RequestId) !OwnedRequestId {
        return switch (id) {
            .integer => |n| .{ .integer = n },
            .string => |s| .{ .string = try gpa.dupe(u8, s) },
        };
    }

    fn deinit(self: OwnedRequestId, gpa: Allocator) void {
        if (self == .string) gpa.free(self.string);
    }

    fn matches(self: OwnedRequestId, other: protocol.RequestId) bool {
        return switch (self) {
            .integer => |a| other == .integer and a == other.integer,
            .string => |a| other == .string and eql(u8, a, other.string),
        };
    }
};

const OwnedPermissionOption = struct {
    option_id: []u8,
    name: []u8,
    kind: []u8,
};

const PendingPermission = struct {
    title: []u8,
    description: ?[]u8 = null,
    options: []OwnedPermissionOption = &.{},
    selected_option_id: ?[]u8 = null,
    cancelled: bool = false,
};

const PendingElicitation = struct {
    is_url: bool = false,
    message: []u8,
    schema_json: ?[]u8 = null,
    url: ?[]u8 = null,
    action: enum { accept, decline, cancel } = .cancel,
    content_json: ?[]u8 = null,
};

const PendingInteraction = struct {
    seq: u64,
    rpc_request_id: OwnedRequestId,
    /// Session owning this interaction (`null` for requestId-scoped elicitation).
    session_id: ?[]u8 = null,
    kind: union(enum) {
        permission: PendingPermission,
        elicitation: PendingElicitation,
    },
    done: Io.Event = .unset,
    claimed: bool = false,
    cancelled: std.atomic.Value(bool) = .init(false),
};

const RawTty = struct {
    active: bool = false,
    saved: if (native_posix) std.posix.termios else void = undefined,

    fn start() RawTty {
        if (!native_posix) return .{};
        const fd = Io.File.stdin().handle;
        const old = std.posix.tcgetattr(fd) catch return .{};
        var mode = old;
        mode.lflag.ECHO = false;
        mode.lflag.ICANON = false;
        mode.lflag.IEXTEN = false;
        mode.iflag.IXON = false;
        mode.cc[@backingInt(std.posix.V.MIN)] = 1;
        mode.cc[@backingInt(std.posix.V.TIME)] = 0;
        std.posix.tcsetattr(fd, .NOW, mode) catch return .{};
        return .{ .active = true, .saved = old };
    }

    fn stop(self: RawTty) void {
        if (!native_posix or !self.active) return;
        std.posix.tcsetattr(Io.File.stdin().handle, .NOW, self.saved) catch {};
    }
};

const UiState = struct {
    gpa: Allocator,
    io: Io,
    print_mode: bool,
    tty_stdout: bool,
    io_lock: Io.Mutex = .init,
    streamed_text: bool = false,
    at_line_start: bool = true,
    saw_error_msg: bool = false,
    suppress_replay: std.atomic.Value(bool) = .init(false),
    disconnected: std.atomic.Value(bool) = .init(false),

    // Single-foreground sequence-ordered FIFO reverse-interaction queue (guarded by pending_lock)
    pending_lock: Io.Mutex = .init,
    pending_cond: Io.Condition = .init,
    queue: std.ArrayList(*PendingInteraction) = .empty,
    cancelled_ids: std.ArrayList(OwnedRequestId) = .empty,
    done_seqs: std.ArrayList(u64) = .empty,
    next_claim_seq: u64 = 1,
    shutting_down: bool = false,

    fn deinit(self: *UiState) void {
        self.queue.deinit(self.gpa);
        for (self.cancelled_ids.items) |cid| cid.deinit(self.gpa);
        self.cancelled_ids.deinit(self.gpa);
        self.done_seqs.deinit(self.gpa);
    }

    fn isDisconnected(self: *const UiState) bool {
        return self.disconnected.load(.acquire);
    }

    fn writeStdout(self: *UiState, bytes: Text) void {
        if (bytes.len == 0) return;
        self.io_lock.lockUncancelable(self.io);
        defer self.io_lock.unlock(self.io);
        Io.File.stdout().writeStreamingAll(self.io, bytes) catch {};
        self.at_line_start = bytes[bytes.len - 1] == '\n';
    }

    fn writeStderr(self: *UiState, bytes: Text) void {
        if (bytes.len == 0) return;
        self.io_lock.lockUncancelable(self.io);
        defer self.io_lock.unlock(self.io);
        Io.File.stderr().writeStreamingAll(self.io, bytes) catch {};
    }

    fn ensureStdoutNewline(self: *UiState) void {
        self.io_lock.lockUncancelable(self.io);
        defer self.io_lock.unlock(self.io);
        if (!self.at_line_start) {
            Io.File.stdout().writeStreamingAll(self.io, "\n") catch {};
            self.at_line_start = true;
        }
    }

    fn shutdownLocked(self: *UiState) void {
        self.disconnected.store(true, .release);
        self.shutting_down = true;
        for (self.queue.items) |p| {
            p.cancelled.store(true, .release);
            p.done.set(self.io);
        }
        self.pending_cond.broadcast(self.io);
    }

    fn cancelPendingAndShutdown(self: *UiState) void {
        self.pending_lock.lockUncancelable(self.io);
        self.shutdownLocked();
        self.pending_lock.unlock(self.io);
    }

    fn onDisconnect(ctx: *anyopaque) void {
        const self: *UiState = @ptrCast(@alignCast(ctx));
        self.cancelPendingAndShutdown();
    }

    fn markSeqDoneLocked(self: *UiState, seq: u64) void {
        if (seq < self.next_claim_seq) return;
        for (self.done_seqs.items) |d| if (d == seq) {
            self.advanceNextClaimSeqLocked();
            return;
        };
        self.done_seqs.append(self.gpa, seq) catch {
            self.shutdownLocked();
            return;
        };
        self.advanceNextClaimSeqLocked();
    }

    fn advanceNextClaimSeqLocked(self: *UiState) void {
        while (true) {
            var advanced = false;
            var i: usize = 0;
            while (i < self.done_seqs.items.len) {
                const d = self.done_seqs.items[i];
                if (d < self.next_claim_seq) {
                    _ = self.done_seqs.swapRemove(i);
                    continue;
                }
                if (d == self.next_claim_seq) {
                    _ = self.done_seqs.swapRemove(i);
                    self.next_claim_seq += 1;
                    advanced = true;
                    break;
                }
                i += 1;
            }
            if (advanced) continue;
            for (self.queue.items, 0..) |item, q_idx| {
                if (item.seq == self.next_claim_seq and !item.claimed and item.cancelled.load(.acquire)) {
                    _ = self.queue.orderedRemove(q_idx);
                    self.next_claim_seq += 1;
                    advanced = true;
                    break;
                }
            }
            if (!advanced) break;
        }
    }

    fn onReverseDone(ctx: *anyopaque, seq: u64) void {
        const self: *UiState = @ptrCast(@alignCast(ctx));
        self.pending_lock.lockUncancelable(self.io);
        self.markSeqDoneLocked(seq);
        self.pending_cond.broadcast(self.io);
        self.pending_lock.unlock(self.io);
    }

    fn onCancelRequest(ctx: *anyopaque, req_id: protocol.RequestId) void {
        const self: *UiState = @ptrCast(@alignCast(ctx));
        self.pending_lock.lockUncancelable(self.io);
        var matched = false;
        for (self.queue.items) |item| {
            if (item.rpc_request_id.matches(req_id)) {
                item.cancelled.store(true, .release);
                item.done.set(self.io);
                if (!item.claimed) self.markSeqDoneLocked(item.seq);
                matched = true;
                break;
            }
        }
        if (!matched) {
            // Remember early cancellation when `$/cancel_request` arrives on readerLoop
            // before the concurrently spawned reverse-request task reaches `submitPending`.
            if (self.cancelled_ids.items.len >= 128) {
                self.cancelled_ids.orderedRemove(0).deinit(self.gpa);
            }
            if (OwnedRequestId.clone(self.gpa, req_id)) |owned| {
                self.cancelled_ids.append(self.gpa, owned) catch owned.deinit(self.gpa);
            } else |_| {}
        }
        self.pending_cond.broadcast(self.io);
        self.pending_lock.unlock(self.io);
    }

    fn consumeEarlyCancelLocked(self: *UiState, id: OwnedRequestId) bool {
        for (self.cancelled_ids.items, 0..) |cid, i| {
            const same = switch (cid) {
                .integer => |a| id == .integer and a == id.integer,
                .string => |a| id == .string and eql(u8, a, id.string),
            };
            if (same) {
                self.cancelled_ids.orderedRemove(i).deinit(self.gpa);
                return true;
            }
        }
        return false;
    }

    fn removeFromQueueLocked(self: *UiState, item: *PendingInteraction) void {
        for (self.queue.items, 0..) |entry, i| {
            if (entry == item) {
                _ = self.queue.orderedRemove(i);
                return;
            }
        }
    }

    fn submitPending(self: *UiState, item: *PendingInteraction) void {
        self.pending_lock.lockUncancelable(self.io);
        if (self.shutting_down or self.consumeEarlyCancelLocked(item.rpc_request_id)) {
            item.cancelled.store(true, .release);
            item.done.set(self.io);
            self.markSeqDoneLocked(item.seq);
            self.pending_cond.broadcast(self.io);
            self.pending_lock.unlock(self.io);
            return;
        }
        // Insert sorted by wire arrival sequence (`seq`) for deterministic FIFO ordering.
        var pos: usize = self.queue.items.len;
        for (self.queue.items, 0..) |existing, i| {
            if (item.seq < existing.seq) {
                pos = i;
                break;
            }
        }
        self.queue.insert(self.gpa, pos, item) catch {
            item.cancelled.store(true, .release);
            item.done.set(self.io);
            self.markSeqDoneLocked(item.seq);
            self.pending_cond.broadcast(self.io);
            self.pending_lock.unlock(self.io);
            return;
        };
        self.pending_cond.broadcast(self.io);
        self.pending_lock.unlock(self.io);

        item.done.waitUncancelable(self.io);

        self.pending_lock.lockUncancelable(self.io);
        while (item.claimed) {
            self.pending_cond.waitUncancelable(self.io, &self.pending_lock);
        }
        self.removeFromQueueLocked(item);
        self.markSeqDoneLocked(item.seq);
        self.pending_lock.unlock(self.io);
    }

    fn claimPending(self: *UiState) ?*PendingInteraction {
        self.pending_lock.lockUncancelable(self.io);
        defer self.pending_lock.unlock(self.io);
        self.advanceNextClaimSeqLocked();
        for (self.queue.items) |item| {
            if (item.seq != self.next_claim_seq) continue;
            if (item.claimed or item.done.isSet() or item.cancelled.load(.acquire)) continue;
            item.claimed = true;
            return item;
        }
        return null;
    }

    fn finishPending(self: *UiState, item: *PendingInteraction) void {
        self.pending_lock.lockUncancelable(self.io);
        item.claimed = false;
        self.removeFromQueueLocked(item);
        self.markSeqDoneLocked(item.seq);
        item.done.set(self.io);
        self.pending_cond.broadcast(self.io);
        self.pending_lock.unlock(self.io);
    }

    fn handlePermission(
        ctx: *anyopaque,
        a: Allocator,
        seq: u64,
        req_id: protocol.RequestId,
        req: protocol.RequestPermissionRequest,
    ) anyerror!protocol.RequestPermissionResponse {
        const self: *UiState = @ptrCast(@alignCast(ctx));
        if (self.print_mode) {
            return .{ .outcome = .cancelled };
        }
        const owned_id = try OwnedRequestId.clone(self.gpa, req_id);
        defer owned_id.deinit(self.gpa);
        const owned_sid = try self.gpa.dupe(u8, req.session_id);
        defer self.gpa.free(owned_sid);

        const opts = try self.gpa.alloc(OwnedPermissionOption, req.options.len);
        var built: usize = 0;
        defer {
            for (opts[0..built]) |o| {
                self.gpa.free(o.option_id);
                self.gpa.free(o.name);
                self.gpa.free(o.kind);
            }
            self.gpa.free(opts);
        }
        for (req.options, 0..) |o, idx| {
            const option_id = try self.gpa.dupe(u8, o.option_id);
            errdefer self.gpa.free(option_id);
            const name = try self.gpa.dupe(u8, o.name);
            errdefer self.gpa.free(name);
            const kind = try self.gpa.dupe(u8, o.kind);
            opts[idx] = .{
                .option_id = option_id,
                .name = name,
                .kind = kind,
            };
            built = idx + 1;
        }
        const title = try self.gpa.dupe(u8, req.title);
        defer self.gpa.free(title);
        const desc = if (req.description) |d| try self.gpa.dupe(u8, d) else null;
        defer if (desc) |d| self.gpa.free(d);

        var pending: PendingInteraction = .{
            .seq = seq,
            .rpc_request_id = owned_id,
            .session_id = owned_sid,
            .kind = .{ .permission = .{
                .title = title,
                .description = desc,
                .options = opts,
            } },
        };
        defer if (pending.kind.permission.selected_option_id) |sid| self.gpa.free(sid);

        self.submitPending(&pending);
        if (pending.cancelled.load(.acquire) or pending.kind.permission.cancelled) {
            return .{ .outcome = .cancelled };
        }
        if (pending.kind.permission.selected_option_id) |oid| {
            return .{ .outcome = .{ .selected = try a.dupe(u8, oid) } };
        }
        return .{ .outcome = .cancelled };
    }

    fn handleElicitation(
        ctx: *anyopaque,
        a: Allocator,
        seq: u64,
        req_id: protocol.RequestId,
        req: protocol.CreateElicitationRequest,
    ) anyerror!protocol.CreateElicitationResponse {
        const self: *UiState = @ptrCast(@alignCast(ctx));
        if (self.print_mode) {
            return .decline;
        }
        const owned_id = try OwnedRequestId.clone(self.gpa, req_id);
        defer owned_id.deinit(self.gpa);
        const owned_sid = if (req.session_id) |sid| try self.gpa.dupe(u8, sid) else null;
        defer if (owned_sid) |sid| self.gpa.free(sid);

        const is_url = eql(u8, req.mode, "url");
        const msg = try self.gpa.dupe(u8, req.message);
        defer self.gpa.free(msg);
        const schema_json = if (req.requested_schema) |rs| try std.json.Stringify.valueAlloc(self.gpa, rs, .{}) else null;
        defer if (schema_json) |sj| self.gpa.free(sj);
        const url = if (req.url) |u| try self.gpa.dupe(u8, u) else null;
        defer if (url) |u| self.gpa.free(u);

        var pending: PendingInteraction = .{
            .seq = seq,
            .rpc_request_id = owned_id,
            .session_id = owned_sid,
            .kind = .{ .elicitation = .{
                .is_url = is_url,
                .message = msg,
                .schema_json = schema_json,
                .url = url,
            } },
        };
        defer if (pending.kind.elicitation.content_json) |cj| self.gpa.free(cj);

        self.submitPending(&pending);
        if (pending.cancelled.load(.acquire)) return .cancel;
        return switch (pending.kind.elicitation.action) {
            .accept => blk: {
                if (pending.kind.elicitation.content_json) |cj| {
                    const parsed = std.json.parseFromSliceLeaky(V, a, cj, .{ .allocate = .alloc_always }) catch return .cancel;
                    break :blk .{ .accept = parsed };
                }
                break :blk .{ .accept = null };
            },
            .decline => .decline,
            .cancel => .cancel,
        };
    }

    fn onUpdate(ctx: *anyopaque, _: Text, update: protocol.SessionUpdate) void {
        const self: *UiState = @ptrCast(@alignCast(ctx));
        if (update == .replay_complete) {
            self.suppress_replay.store(false, .release);
            return;
        }
        if (self.suppress_replay.load(.acquire)) {
            if (update != .state_update) return;
        }

        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const a = scratch.allocator();

        switch (update) {
            .agent_message_chunk => |chunk| {
                if (chunk.content == .text) {
                    const text = if (self.tty_stdout) (cli.safe(a, chunk.content.text) catch chunk.content.text) else chunk.content.text;
                    self.writeStdout(text);
                    self.streamed_text = true;
                }
            },
            .agent_message => |msg| {
                if (!self.streamed_text) {
                    if (msg.content) |blocks| {
                        for (blocks) |blk| if (blk == .text) {
                            const text = if (self.tty_stdout) (cli.safe(a, blk.text) catch blk.text) else blk.text;
                            self.writeStdout(text);
                        };
                        self.ensureStdoutNewline();
                    }
                }
                self.streamed_text = false;
            },
            .agent_thought_chunk => |chunk| {
                if (!self.print_mode and chunk.content == .text) {
                    const text = cli.safe(a, chunk.content.text) catch return;
                    self.writeStderr(text);
                }
            },
            .tool_call_update => |tc| {
                const name = switch (tc.name) {
                    .set => |n| n,
                    else => switch (tc.title) {
                        .set => |t| t,
                        else => tc.tool_call_id,
                    },
                };
                const st_str: Text = switch (tc.status) {
                    .set => |s| s.str(),
                    else => "update",
                };
                const line = std.fmt.allocPrint(a, "[tool] {s} ({s})\n", .{ name, st_str }) catch return;
                self.writeStderr(line);
            },
            .compaction_update => |cu| {
                const st_str: Text = switch (cu.status) {
                    .set => |s| s.str(),
                    else => "update",
                };
                const line = std.fmt.allocPrint(a, "[compaction] {s}\n", .{st_str}) catch return;
                self.writeStderr(line);
            },
            .session_info_update => |si| {
                if (si.title == .set) {
                    const safe_title = cli.safe(a, si.title.set) catch return;
                    const line = std.fmt.allocPrint(a, "[session] title: {s}\n", .{safe_title}) catch return;
                    self.writeStderr(line);
                }
            },
            .state_update => |st| {
                if (st == .idle) {
                    if (!self.suppress_replay.load(.acquire)) self.ensureStdoutNewline();
                    self.streamed_text = false;
                    if (st.idle.stop_reason == .@"error") {
                        self.saw_error_msg = true;
                        if (st.idle.err) |e| {
                            const line = std.fmt.allocPrint(a, "Agent error ({d}): {s}\n", .{ e.code, e.message }) catch return;
                            self.writeStderr(line);
                        }
                    } else if (st.idle.stop_reason == .cancelled and !self.print_mode) {
                        self.writeStderr("Turn cancelled.\n");
                    }
                }
            },
            else => {},
        }
    }
};

fn stdinReadable(io: Io, ms: i32) bool {
    if (native_posix) {
        var fds = [_]std.posix.pollfd{.{ .fd = Io.File.stdin().handle, .events = std.posix.POLL.IN, .revents = 0 }};
        const rc = std.posix.poll(&fds, ms) catch return false;
        return rc > 0 and (fds[0].revents & (std.posix.POLL.IN | std.posix.POLL.HUP | std.posix.POLL.ERR)) != 0;
    }
    io.sleep(.fromMilliseconds(@intCast(@max(ms, 1))), .awake) catch {};
    return true;
}

const InputEvent = union(enum) {
    none,
    eof,
    esc,
    line: []u8,
};

/// Bounded byte reader over stdin. Callers pass their own draft buffer so
/// interactive prompts and the main prompt loop never cross-pollute drafts,
/// while batched or pre-typed multi-line input stays in `raw` across prompts.
const LineReader = struct {
    const max_raw_bytes: usize = 256 * 1024;

    gpa: Allocator,
    io: Io,
    raw_echo: bool = false,
    raw: std.ArrayList(u8) = .empty,
    raw_pos: usize = 0,
    eof: bool = false,

    fn deinit(self: *LineReader) void {
        self.raw.deinit(self.gpa);
    }

    fn availableLen(self: *const LineReader) usize {
        return self.raw.items.len - self.raw_pos;
    }

    fn compact(self: *LineReader) void {
        if (self.raw_pos == 0) return;
        if (self.raw_pos >= self.raw.items.len) {
            self.raw.clearRetainingCapacity();
            self.raw_pos = 0;
            return;
        }
        if (self.raw_pos >= 4096 or self.raw.items.len >= max_raw_bytes) {
            const rem = self.raw.items.len - self.raw_pos;
            std.mem.copyForwards(u8, self.raw.items[0..rem], self.raw.items[self.raw_pos..]);
            self.raw.shrinkRetainingCapacity(rem);
            self.raw_pos = 0;
        }
    }

    fn drainAvailable(self: *LineReader) void {
        self.compact();
        while (!self.eof and self.availableLen() < max_raw_bytes) {
            if (!stdinReadable(self.io, 0)) break;
            const to_read = @min(@as(usize, 4096), max_raw_bytes - self.availableLen());
            self.raw.ensureUnusedCapacity(self.gpa, to_read) catch break;
            const dst = self.raw.unusedCapacitySlice()[0..to_read];
            const n = Io.File.stdin().readStreaming(self.io, &.{dst}) catch {
                self.eof = true;
                break;
            };
            if (n == 0) {
                self.eof = true;
                break;
            }
            self.raw.items.len += n;
        }
    }

    fn echo(self: *LineReader, bytes: Text) void {
        if (!self.raw_echo or bytes.len == 0) return;
        Io.File.stdout().writeStreamingAll(self.io, bytes) catch {};
    }

    fn eraseLastChar(self: *LineReader, draft: *std.ArrayList(u8)) void {
        if (draft.items.len == 0) return;
        var idx = draft.items.len - 1;
        while (idx > 0 and (draft.items[idx] & 0xC0) == 0x80) idx -= 1;
        draft.shrinkRetainingCapacity(idx);
        self.echo("\x08 \x08");
    }

    fn clearLine(self: *LineReader, draft: *std.ArrayList(u8)) void {
        while (draft.items.len > 0) self.eraseLastChar(draft);
    }

    fn refill(self: *LineReader, ms: i32) !bool {
        if (self.raw_pos < self.raw.items.len) return true;
        self.compact();
        if (self.eof) return false;
        if (!stdinReadable(self.io, ms)) return false;
        const to_read = @min(@as(usize, 4096), max_raw_bytes - self.availableLen());
        if (to_read == 0) return false;
        try self.raw.ensureUnusedCapacity(self.gpa, to_read);
        const dst = self.raw.unusedCapacitySlice()[0..to_read];
        const n = Io.File.stdin().readStreaming(self.io, &.{dst}) catch {
            self.eof = true;
            return false;
        };
        if (n == 0) {
            self.eof = true;
            return false;
        }
        self.raw.items.len += n;
        self.drainAvailable();
        return self.raw_pos < self.raw.items.len;
    }

    fn peekByteWait(self: *LineReader, ms: i32) !?u8 {
        if (!try self.refill(ms)) return null;
        return self.raw.items[self.raw_pos];
    }

    fn consumeEscapeSequence(self: *LineReader) !bool {
        // Distinguish standalone Escape from multi-byte ANSI CSI/SS3 sequences.
        const first = (try self.peekByteWait(35)) orelse return true;
        if (first != '[' and first != 'O') return true;
        self.raw_pos += 1;
        var count: usize = 0;
        while (count < 24) : (count += 1) {
            const b = (try self.peekByteWait(35)) orelse break;
            self.raw_pos += 1;
            if (b >= 0x40 and b <= 0x7E) break;
        }
        return false; // swallowed ANSI sequence, not standalone Esc
    }

    /// Consumes buffered stdin bytes first (preserving batched multi-line input),
    /// then polls stdin for up to `ms` milliseconds when the buffer is empty.
    fn pollEvent(self: *LineReader, draft: *std.ArrayList(u8), ms: i32) !InputEvent {
        if (self.raw_pos >= self.raw.items.len) {
            self.compact();
            if (self.eof) {
                if (draft.items.len != 0) {
                    const out = try self.gpa.dupe(u8, draft.items);
                    draft.clearRetainingCapacity();
                    return .{ .line = out };
                }
                return .eof;
            }
            if (!try self.refill(ms)) {
                if (self.eof) {
                    if (draft.items.len != 0) {
                        const out = try self.gpa.dupe(u8, draft.items);
                        draft.clearRetainingCapacity();
                        return .{ .line = out };
                    }
                    return .eof;
                }
                return .none;
            }
        }

        while (self.raw_pos < self.raw.items.len) {
            const b = self.raw.items[self.raw_pos];
            self.raw_pos += 1;
            switch (b) {
                0x1b => {
                    if (try self.consumeEscapeSequence()) return .esc;
                },
                '\r', '\n' => {
                    if (b == '\r' and self.raw_pos < self.raw.items.len and self.raw.items[self.raw_pos] == '\n') {
                        self.raw_pos += 1;
                    }
                    self.echo("\r\n");
                    const out = try self.gpa.dupe(u8, draft.items);
                    draft.clearRetainingCapacity();
                    return .{ .line = out };
                },
                0x7f, 0x08 => self.eraseLastChar(draft),
                0x15 => self.clearLine(draft), // Ctrl-U
                0x04 => {
                    if (draft.items.len == 0) {
                        self.eof = true;
                        return .eof;
                    }
                },
                else => {
                    if (b >= 32 or b == '\t') {
                        try draft.append(self.gpa, b);
                        self.echo(&.{b});
                    }
                },
            }
        }
        return .none;
    }

    fn consumeInteractiveEscape(self: *LineReader) bool {
        if (!stdinReadable(self.io, 35)) return true;
        var first: [1]u8 = undefined;
        const n = Io.File.stdin().readStreaming(self.io, &.{&first}) catch return true;
        if (n == 0) {
            self.eof = true;
            return true;
        }
        if (first[0] != '[' and first[0] != 'O') return true;
        var count: usize = 0;
        while (count < 24 and stdinReadable(self.io, 35)) : (count += 1) {
            var b: [1]u8 = undefined;
            const got = Io.File.stdin().readStreaming(self.io, &.{&b}) catch break;
            if (got == 0) break;
            if (b[0] >= 0x40 and b[0] <= 0x7E) break;
        }
        return false;
    }

    /// Reads one line directly from stdin (1 byte at a time) into an isolated
    /// prompt-local draft buffer, keeping `self.raw` intact for the main loop.
    fn readPromptResponse(
        self: *LineReader,
        ui: *const UiState,
        cancel_flag: *const std.atomic.Value(bool),
    ) !union(enum) { cancelled, esc, eof, line: []u8 } {
        var prompt_draft: std.ArrayList(u8) = .empty;
        defer prompt_draft.deinit(self.gpa);
        while (true) {
            if (cancel_flag.load(.acquire) or ui.isDisconnected()) return .cancelled;
            if (self.eof) return .eof;
            if (!stdinReadable(self.io, 20)) continue;
            var byte: [1]u8 = undefined;
            const n = Io.File.stdin().readStreaming(self.io, &.{&byte}) catch {
                self.eof = true;
                return .eof;
            };
            if (n == 0) {
                self.eof = true;
                return .eof;
            }
            switch (byte[0]) {
                0x1b => {
                    if (self.consumeInteractiveEscape()) return .esc;
                },
                '\r', '\n' => {
                    self.echo("\r\n");
                    const out = try self.gpa.dupe(u8, prompt_draft.items);
                    return .{ .line = out };
                },
                0x7f, 0x08 => self.eraseLastChar(&prompt_draft),
                0x15 => self.clearLine(&prompt_draft),
                0x04 => {
                    if (prompt_draft.items.len == 0) {
                        self.eof = true;
                        return .eof;
                    }
                },
                else => {
                    if (byte[0] >= 32 or byte[0] == '\t') {
                        try prompt_draft.append(self.gpa, byte[0]);
                        self.echo(&byte);
                    }
                },
            }
        }
    }
};

fn sendSessionCancel(client: *acp.Client, gpa: Allocator, session_id: ?Text) void {
    const sid = session_id orelse return;
    var cancel_arena = std.heap.ArenaAllocator.init(gpa);
    defer cancel_arena.deinit();
    client.cancelSession(cancel_arena.allocator(), sid) catch {};
}

fn presentPending(
    ui: *UiState,
    client: *acp.Client,
    reader: *LineReader,
    item: *PendingInteraction,
) void {
    var cancel_turn = false;
    defer {
        // Cancel ONLY the session that owns this interaction (`item.session_id`);
        // requestId-scoped interactions have `item.session_id == null` and never
        // cancel any session.
        if (cancel_turn) sendSessionCancel(client, ui.gpa, item.session_id);
        ui.finishPending(item);
    }
    reader.drainAvailable();

    var scratch = std.heap.ArenaAllocator.init(ui.gpa);
    defer scratch.deinit();
    const a = scratch.allocator();

    ui.ensureStdoutNewline();
    switch (item.kind) {
        .permission => |*perm| {
            const safe_title = cli.safe(a, perm.title) catch perm.title;
            const hdr = std.fmt.allocPrint(a, "\nPermission requested: {s}\n", .{safe_title}) catch return;
            ui.writeStdout(hdr);
            if (perm.description) |desc| {
                const safe_desc = cli.safe(a, desc) catch desc;
                const dline = std.fmt.allocPrint(a, "  {s}\n", .{safe_desc}) catch return;
                ui.writeStdout(dline);
            }
            for (perm.options, 1..) |opt, idx| {
                const safe_name = cli.safe(a, opt.name) catch opt.name;
                const oline = std.fmt.allocPrint(a, "  {d}. {s} [{s}]\n", .{ idx, safe_name, opt.kind }) catch return;
                ui.writeStdout(oline);
            }
            ui.writeStdout("Choose option number (or c to cancel, /cancel to cancel turn): ");
            const input = reader.readPromptResponse(ui, &item.cancelled) catch {
                perm.cancelled = true;
                return;
            };
            switch (input) {
                .cancelled, .eof => {
                    perm.cancelled = true;
                    return;
                },
                .esc => {
                    perm.cancelled = true;
                    cancel_turn = true;
                    return;
                },
                .line => |raw| {
                    defer ui.gpa.free(raw);
                    const trimmed = std.mem.trim(u8, raw, " \t");
                    if (eql(u8, trimmed, "/cancel")) {
                        perm.cancelled = true;
                        cancel_turn = true;
                        return;
                    }
                    if (trimmed.len == 0 or eql(u8, trimmed, "c") or eql(u8, trimmed, "cancel")) {
                        perm.cancelled = true;
                        return;
                    }
                    if (std.fmt.parseInt(usize, trimmed, 10)) |num| {
                        if (num >= 1 and num <= perm.options.len) {
                            perm.selected_option_id = ui.gpa.dupe(u8, perm.options[num - 1].option_id) catch {
                                perm.cancelled = true;
                                return;
                            };
                            return;
                        }
                    } else |_| {}
                    for (perm.options) |opt| {
                        if (eql(u8, trimmed, opt.option_id)) {
                            perm.selected_option_id = ui.gpa.dupe(u8, opt.option_id) catch {
                                perm.cancelled = true;
                                return;
                            };
                            return;
                        }
                    }
                    perm.cancelled = true;
                },
            }
        },
        .elicitation => |*el| {
            const safe_msg = cli.safe(a, el.message) catch el.message;
            const hdr = std.fmt.allocPrint(a, "\nElicitation: {s}\n", .{safe_msg}) catch return;
            ui.writeStdout(hdr);
            if (el.is_url) {
                if (el.url) |u| {
                    const safe_u = cli.safe(a, u) catch u;
                    const uline = std.fmt.allocPrint(a, "URL: {s}\n", .{safe_u}) catch return;
                    ui.writeStdout(uline);
                }
                ui.writeStdout("Type accept, decline, or cancel: ");
                const input = reader.readPromptResponse(ui, &item.cancelled) catch {
                    el.action = .cancel;
                    return;
                };
                switch (input) {
                    .cancelled, .eof => {
                        el.action = .cancel;
                        return;
                    },
                    .esc => {
                        el.action = .cancel;
                        cancel_turn = true;
                        return;
                    },
                    .line => |raw| {
                        defer ui.gpa.free(raw);
                        const trimmed = std.mem.trim(u8, raw, " \t");
                        if (eql(u8, trimmed, "/cancel")) {
                            el.action = .cancel;
                            cancel_turn = true;
                        } else if (eql(u8, trimmed, "accept") or eql(u8, trimmed, "open")) {
                            el.action = .accept;
                        } else if (eql(u8, trimmed, "decline")) {
                            el.action = .decline;
                        } else {
                            el.action = .cancel;
                        }
                    },
                }
            } else {
                if (el.schema_json) |sj| {
                    const sline = std.fmt.allocPrint(a, "Schema: {s}\n", .{sj}) catch return;
                    ui.writeStdout(sline);
                }
                ui.writeStdout("Enter JSON object (or decline / cancel): ");
                const input = reader.readPromptResponse(ui, &item.cancelled) catch {
                    el.action = .cancel;
                    return;
                };
                switch (input) {
                    .cancelled, .eof => {
                        el.action = .cancel;
                        return;
                    },
                    .esc => {
                        el.action = .cancel;
                        cancel_turn = true;
                        return;
                    },
                    .line => |raw| {
                        defer ui.gpa.free(raw);
                        const trimmed = std.mem.trim(u8, raw, " \t");
                        if (eql(u8, trimmed, "/cancel")) {
                            el.action = .cancel;
                            cancel_turn = true;
                        } else if (eql(u8, trimmed, "decline")) {
                            el.action = .decline;
                        } else if (trimmed.len == 0 or eql(u8, trimmed, "cancel")) {
                            el.action = .cancel;
                        } else {
                            const parsed = std.json.parseFromSliceLeaky(V, a, trimmed, .{}) catch {
                                ui.writeStderr("Invalid JSON object; declining elicitation.\n");
                                el.action = .decline;
                                return;
                            };
                            if (parsed != .object) {
                                ui.writeStderr("Expected JSON object; declining elicitation.\n");
                                el.action = .decline;
                                return;
                            }
                            el.content_json = ui.gpa.dupe(u8, trimmed) catch {
                                el.action = .cancel;
                                return;
                            };
                            el.action = .accept;
                        }
                    },
                }
            }
        },
    }
}

/// Runs any foreground RPC concurrently while keeping the interactive terminal
/// loop actively servicing reverse `session/request_permission` and
/// `elicitation/create` requests (including `requestId`-scoped setup forms).
fn callInteractive(
    ui: *UiState,
    client: *acp.Client,
    reader: *LineReader,
    comptime func: anytype,
    args: anytype,
) !@typeInfo(@TypeOf(func)).@"fn".return_type.? {
    const Ret = @typeInfo(@TypeOf(func)).@"fn".return_type.?;
    const Runner = struct {
        fn run(done: *Io.Event, io: Io, call_args: @TypeOf(args)) Ret {
            defer done.set(io);
            return @call(.auto, func, call_args);
        }
    };
    var done: Io.Event = .unset;
    var future = try ui.io.concurrent(Runner.run, .{ &done, ui.io, args });
    while (!done.isSet()) {
        reader.drainAvailable();
        if (ui.claimPending()) |pending| {
            presentPending(ui, client, reader, pending);
            continue;
        }
        if (ui.isDisconnected()) break;
        done.waitTimeout(ui.io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(15) } }) catch |err| switch (err) {
            error.Timeout => {},
            else => break,
        };
    }
    return future.await(ui.io);
}

fn printConfigOption(ui: *UiState, a: Allocator, opt: protocol.SessionConfigOption) void {
    const hdr = std.fmt.allocPrint(a, "{s} ({s}): {s}\n", .{ opt.name, opt.config_id, opt.current_value }) catch return;
    ui.writeStdout(hdr);
    for (opt.options) |item| {
        const line = std.fmt.allocPrint(a, "  {s}  {s}\n", .{ item.value, item.name }) catch return;
        ui.writeStdout(line);
    }
    for (opt.groups) |g| {
        for (g.options) |item| {
            const line = std.fmt.allocPrint(a, "  {s}  {s} ({s})\n", .{ item.value, item.name, g.name }) catch return;
            ui.writeStdout(line);
        }
    }
}

fn handleSlashCommand(
    ui: *UiState,
    client: *acp.Client,
    reader: *LineReader,
    session_id: *[]u8,
    cwd: Text,
    line: Text,
) !bool {
    reader.drainAvailable();

    var scratch = std.heap.ArenaAllocator.init(ui.gpa);
    defer scratch.deinit();
    const a = scratch.allocator();

    if (eql(u8, line, "/exit") or eql(u8, line, "/quit")) return true;
    if (eql(u8, line, "/help")) {
        ui.writeStdout("Commands: /model [id], /reasoning [level], /title <text>, /sessions, /resume <id>, /delete <id>, /auth, /cancel, /exit\n");
        return false;
    }
    if (eql(u8, line, "/cancel")) {
        client.cancelSession(a, session_id.*) catch |err| {
            const msg = std.fmt.allocPrint(a, "Cancel failed: {s}\n", .{@errorName(err)}) catch return false;
            ui.writeStderr(msg);
        };
        return false;
    }
    if (eql(u8, line, "/auth")) {
        const res = try callInteractive(ui, client, reader, acp.Client.authStatus, .{ client, a });
        const st = res catch |err| {
            const msg = std.fmt.allocPrint(a, "Auth status failed: {s}\n", .{@errorName(err)}) catch return false;
            ui.writeStderr(msg);
            return false;
        };
        const hdr = std.fmt.allocPrint(a, "Auth state: {s}\n", .{st.state.str()}) catch return false;
        ui.writeStdout(hdr);
        for (st.accounts) |acc| {
            const active_tag: Text = if (acc.active orelse false) " [active]" else "";
            const desc = acc.description orelse "";
            const row = std.fmt.allocPrint(a, "  {s}{s}  {s}\n", .{ acc.label, active_tag, desc }) catch return false;
            ui.writeStdout(row);
        }
        return false;
    }
    if (eql(u8, line, "/sessions")) {
        const res = try callInteractive(ui, client, reader, acp.Client.listSessions, .{ client, a, protocol.ListSessionsRequest{ .cwd = cwd } });
        const list = res catch |err| {
            const msg = std.fmt.allocPrint(a, "List sessions failed: {s}\n", .{@errorName(err)}) catch return false;
            ui.writeStderr(msg);
            return false;
        };
        if (list.sessions.len == 0) {
            ui.writeStdout("No sessions.\n");
            return false;
        }
        for (list.sessions) |info| {
            const title = info.title orelse "(untitled)";
            const row = std.fmt.allocPrint(a, "  {s}  {s}\n", .{ info.session_id, title }) catch return false;
            ui.writeStdout(row);
        }
        return false;
    }
    if (eql(u8, line, "/model") or std.mem.startsWith(u8, line, "/model ")) {
        const arg = if (line.len > "/model".len) std.mem.trim(u8, line["/model".len..], " \t") else "";
        if (arg.len == 0) {
            const res = try callInteractive(ui, client, reader, acp.Client.sessionOptions, .{ client, a, protocol.SessionOptionsRequest{ .cwd = cwd, .session_id = session_id.* } });
            const opts = res catch |err| {
                const msg = std.fmt.allocPrint(a, "Options failed: {s}\n", .{@errorName(err)}) catch return false;
                ui.writeStderr(msg);
                return false;
            };
            for (opts.config_options) |opt| if (eql(u8, opt.config_id, "model")) printConfigOption(ui, a, opt);
        } else {
            const res = try callInteractive(ui, client, reader, acp.Client.setConfigOption, .{ client, a, protocol.SetSessionConfigOptionRequest{
                .session_id = session_id.*,
                .config_id = "model",
                .value = .{ .id = arg },
            } });
            const updated = res catch |err| {
                const msg = std.fmt.allocPrint(a, "Set model failed: {s}\n", .{@errorName(err)}) catch return false;
                ui.writeStderr(msg);
                return false;
            };
            for (updated.config_options) |opt| if (eql(u8, opt.config_id, "model")) {
                const msg = std.fmt.allocPrint(a, "Model set to {s}.\n", .{opt.current_value}) catch return false;
                ui.writeStdout(msg);
            };
        }
        return false;
    }
    if (eql(u8, line, "/reasoning") or std.mem.startsWith(u8, line, "/reasoning ")) {
        const arg = if (line.len > "/reasoning".len) std.mem.trim(u8, line["/reasoning".len..], " \t") else "";
        if (arg.len == 0) {
            const res = try callInteractive(ui, client, reader, acp.Client.sessionOptions, .{ client, a, protocol.SessionOptionsRequest{ .cwd = cwd, .session_id = session_id.* } });
            const opts = res catch |err| {
                const msg = std.fmt.allocPrint(a, "Options failed: {s}\n", .{@errorName(err)}) catch return false;
                ui.writeStderr(msg);
                return false;
            };
            for (opts.config_options) |opt| if (eql(u8, opt.config_id, "thought_level")) printConfigOption(ui, a, opt);
        } else {
            const res = try callInteractive(ui, client, reader, acp.Client.setConfigOption, .{ client, a, protocol.SetSessionConfigOptionRequest{
                .session_id = session_id.*,
                .config_id = "thought_level",
                .value = .{ .id = arg },
            } });
            const updated = res catch |err| {
                const msg = std.fmt.allocPrint(a, "Set reasoning failed: {s}\n", .{@errorName(err)}) catch return false;
                ui.writeStderr(msg);
                return false;
            };
            for (updated.config_options) |opt| if (eql(u8, opt.config_id, "thought_level")) {
                const msg = std.fmt.allocPrint(a, "Reasoning set to {s}.\n", .{opt.current_value}) catch return false;
                ui.writeStdout(msg);
            };
        }
        return false;
    }
    if (std.mem.startsWith(u8, line, "/title ")) {
        const title = std.mem.trim(u8, line["/title ".len..], " \t");
        if (title.len == 0) {
            ui.writeStderr("Usage: /title <text>\n");
            return false;
        }
        const res = try callInteractive(ui, client, reader, acp.Client.setTitle, .{ client, a, session_id.*, title });
        const resp = res catch |err| {
            const msg = std.fmt.allocPrint(a, "Set title failed: {s}\n", .{@errorName(err)}) catch return false;
            ui.writeStderr(msg);
            return false;
        };
        const msg = std.fmt.allocPrint(a, "Title set: {s}\n", .{resp.title}) catch return false;
        ui.writeStdout(msg);
        return false;
    }
    if (std.mem.startsWith(u8, line, "/resume ")) {
        const target = std.mem.trim(u8, line["/resume ".len..], " \t");
        if (target.len == 0) {
            ui.writeStderr("Usage: /resume <session-id>\n");
            return false;
        }
        const res = try callInteractive(ui, client, reader, acp.Client.resumeSession, .{ client, a, protocol.ResumeSessionRequest{
            .session_id = target,
            .cwd = cwd,
            .replay_from = .start,
        } });
        _ = res catch |err| {
            const msg = std.fmt.allocPrint(a, "Resume failed: {s}\n", .{@errorName(err)}) catch return false;
            ui.writeStderr(msg);
            return false;
        };
        const owned = try ui.gpa.dupe(u8, target);
        ui.gpa.free(session_id.*);
        session_id.* = owned;
        const msg = std.fmt.allocPrint(a, "Resumed session {s}\n", .{owned}) catch return false;
        ui.writeStdout(msg);
        return false;
    }
    if (std.mem.startsWith(u8, line, "/delete ")) {
        const target = std.mem.trim(u8, line["/delete ".len..], " \t");
        if (target.len == 0) {
            ui.writeStderr("Usage: /delete <session-id>\n");
            return false;
        }
        const res = try callInteractive(ui, client, reader, acp.Client.deleteSession, .{ client, a, target });
        res catch |err| {
            const msg = std.fmt.allocPrint(a, "Delete failed: {s}\n", .{@errorName(err)}) catch return false;
            ui.writeStderr(msg);
            return false;
        };
        const msg = std.fmt.allocPrint(a, "Deleted session {s}\n", .{target}) catch return false;
        ui.writeStdout(msg);
        return false;
    }
    ui.writeStderr("Unknown command. Type /help for available commands.\n");
    return false;
}

pub fn run(init: std.process.Init, opts: cli.Options) !void {
    const io = init.io;
    const gpa = init.gpa;
    const a = init.arena.allocator();

    const cwd = try Dir.cwd().realPathFileAlloc(io, ".", a);
    const tty_stdout = try Io.File.stdout().isTty(io);
    const tty_stdin = try Io.File.stdin().isTty(io);

    if (!opts.print and (!tty_stdin or !tty_stdout)) {
        return error.InteractiveTerminalRequired;
    }

    var prompt_text: Text = opts.task orelse "";
    if (opts.print and prompt_text.len == 0) {
        const stdin_buf = try a.alloc(u8, 1024 * 1024);
        var reader = Io.File.stdin().readerStreaming(io, stdin_buf);
        const piped = try reader.interface.allocRemaining(a, .limited(1024 * 1024));
        prompt_text = std.mem.trim(u8, piped, " \r\n\t");
        if (prompt_text.len == 0) return error.MissingTask;
    }

    var proc: acp.ChildProcessTransport = undefined;
    try proc.spawn(io, opts.connect_argv, cwd, init.environ_map);
    defer proc.deinit();

    var ui: UiState = .{
        .gpa = gpa,
        .io = io,
        .print_mode = opts.print,
        .tty_stdout = tty_stdout,
    };
    defer ui.deinit();

    var client = acp.Client.init(gpa, io, proc.transport());
    client.observer = .{ .context = &ui, .on_update = UiState.onUpdate };
    client.handlers = .{
        .context = &ui,
        .request_permission = UiState.handlePermission,
        .elicitation_create = UiState.handleElicitation,
        .cancel_request = UiState.onCancelRequest,
        .on_reverse_done = UiState.onReverseDone,
        .on_disconnect = UiState.onDisconnect,
    };
    defer {
        ui.cancelPendingAndShutdown();
        client.deinit();
    }
    try client.start();

    if (opts.print) {
        _ = try client.initialize(a, .{
            .info = .{ .name = "octoii-cli", .version = "0.1.0-dev", .title = "Octoii CLI" },
            .capabilities = .{},
        });
        const sid: Text = if (opts.connect_session) |target_sid| blk: {
            // Suppress historical replay notifications on stdout in single-turn `-p -r` mode.
            ui.suppress_replay.store(true, .release);
            defer ui.suppress_replay.store(false, .release);
            _ = try client.resumeSession(a, .{
                .session_id = target_sid,
                .cwd = cwd,
                .replay_from = .start,
            });
            break :blk target_sid;
        } else (try client.newSession(a, cwd)).session_id;

        _ = try client.prompt(a, .{
            .session_id = sid,
            .prompt = &.{.{ .text = prompt_text }},
        });
        const stop = try client.waitForIdle(sid, 300_000);
        ui.ensureStdoutNewline();
        if (stop) |reason| switch (reason) {
            .@"error" => return error.TurnFailed,
            .cancelled => return error.TurnCancelled,
            else => {},
        };
        if (ui.saw_error_msg) return error.TurnFailed;
        return;
    }

    const raw = RawTty.start();
    defer raw.stop();

    var reader: LineReader = .{ .gpa = gpa, .io = io, .raw_echo = raw.active };
    defer reader.deinit();
    var main_draft: std.ArrayList(u8) = .empty;
    defer main_draft.deinit(gpa);

    const init_resp = try (try callInteractive(&ui, &client, &reader, acp.Client.initialize, .{
        &client,
        a,
        protocol.InitializeRequest{
            .info = .{ .name = "octoii-cli", .version = "0.1.0-dev", .title = "Octoii CLI" },
            .capabilities = .{
                .elicitation_form = true,
                .elicitation_url = true,
            },
        },
    }));

    var session_id: []u8 = if (opts.connect_session) |sid| blk: {
        _ = try (try callInteractive(&ui, &client, &reader, acp.Client.resumeSession, .{
            &client,
            a,
            protocol.ResumeSessionRequest{
                .session_id = sid,
                .cwd = cwd,
                .replay_from = .start,
            },
        }));
        break :blk try gpa.dupe(u8, sid);
    } else blk: {
        const created = try (try callInteractive(&ui, &client, &reader, acp.Client.newSession, .{
            &client,
            a,
            cwd,
        }));
        break :blk try gpa.dupe(u8, created.session_id);
    };
    defer gpa.free(session_id);

    const banner = try std.fmt.allocPrint(a, "Connected to {s} ({s}), session {s}\n", .{ init_resp.info.name, init_resp.info.version, session_id });
    ui.writeStdout(banner);

    while (true) {
        if (ui.isDisconnected()) break;
        if (ui.claimPending()) |pending| {
            presentPending(&ui, &client, &reader, pending);
            continue;
        }
        switch (try reader.pollEvent(&main_draft, 25)) {
            .none => continue,
            .eof => break,
            .esc => {
                sendSessionCancel(&client, gpa, session_id);
            },
            .line => |raw_line| {
                defer gpa.free(raw_line);
                const trimmed = std.mem.trim(u8, raw_line, " \t\r\n");
                if (trimmed.len == 0) continue;
                if (trimmed[0] == '/') {
                    const should_exit = try handleSlashCommand(&ui, &client, &reader, &session_id, cwd, trimmed);
                    if (should_exit) break;
                    continue;
                }
                var turn_arena = std.heap.ArenaAllocator.init(gpa);
                defer turn_arena.deinit();
                const prompt_blocks = [_]protocol.ContentBlock{.{ .text = trimmed }};
                const res = try callInteractive(&ui, &client, &reader, acp.Client.prompt, .{
                    &client,
                    turn_arena.allocator(),
                    protocol.PromptRequest{
                        .session_id = session_id,
                        .prompt = &prompt_blocks,
                    },
                });
                _ = res catch |err| {
                    const msg = std.fmt.allocPrint(turn_arena.allocator(), "Prompt failed: {s}\n", .{@errorName(err)}) catch continue;
                    ui.writeStderr(msg);
                    continue;
                };
            },
        }
    }
}
