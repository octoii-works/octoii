//! Duplex NDJSON transport abstractions for ACP v2:
//! - Transport vtable (readFrame / writeFrame / close)
//! - MemoryTransport (deterministic duplex pair for closed-loop Client <-> Agent tests)
//! - StdioTransport (explicit std.Io files for `octoii --acp`)
//! - ChildProcessTransport (spawns an external ACP v2 Agent over stdio pipes)
const std = @import("std");
const framing = @import("framing.zig");
const Allocator = std.mem.Allocator;
const Io = std.Io;

pub const Transport = struct {
    context: *anyopaque,
    read_fn: *const fn (*anyopaque, Allocator) anyerror!?[]u8,
    write_fn: *const fn (*anyopaque, []const u8) anyerror!void,
    close_fn: *const fn (*anyopaque) void,

    pub fn readFrame(self: Transport, a: Allocator) !?[]u8 {
        return self.read_fn(self.context, a);
    }

    pub fn writeFrame(self: Transport, payload: []const u8) !void {
        return self.write_fn(self.context, payload);
    }

    pub fn close(self: Transport) void {
        self.close_fn(self.context);
    }
};

/// In-memory duplex pipe pair backed by bounded std.Io queues.
/// Deterministic and leak-checked: any unread frames are freed on `deinit`.
pub const MemoryTransport = struct {
    const capacity = 256;

    pub const Channel = struct {
        gpa: Allocator,
        io: Io,
        max_bytes: usize = framing.default_max_frame_bytes,
        buf: [capacity][]u8 = undefined,
        queue: Io.Queue([]u8) = undefined,
        write_lock: Io.Mutex = .init,
        closed: std.atomic.Value(bool) = .init(false),

        pub fn init(self: *Channel, gpa: Allocator, io: Io) void {
            self.* = .{ .gpa = gpa, .io = io };
            self.queue = .init(&self.buf);
        }

        pub fn send(self: *Channel, payload: []const u8) !void {
            if (self.closed.load(.acquire)) return error.Closed;
            // Validate frame boundaries identically to wire transports.
            const valid = (try framing.decodeLine(payload, self.max_bytes)) orelse return error.InvalidFrame;
            try self.write_lock.lock(self.io);
            defer self.write_lock.unlock(self.io);
            if (self.closed.load(.acquire)) return error.Closed;
            const owned = try self.gpa.dupe(u8, valid);
            errdefer self.gpa.free(owned);
            try self.queue.putOne(self.io, owned);
        }

        pub fn recv(self: *Channel, a: Allocator) !?[]u8 {
            const owned = self.queue.getOne(self.io) catch |err| switch (err) {
                error.Closed => return null,
                else => return err,
            };
            defer self.gpa.free(owned);
            return try a.dupe(u8, owned);
        }

        pub fn close(self: *Channel) void {
            if (!self.closed.swap(true, .acq_rel)) {
                self.queue.close(self.io);
            }
        }

        pub fn deinit(self: *Channel) void {
            self.close();
            var item: [1][]u8 = undefined;
            while (true) {
                const n = self.queue.get(self.io, &item, 0) catch break;
                if (n == 0) break;
                self.gpa.free(item[0]);
            }
        }
    };

    pub const End = struct {
        rx: *Channel,
        tx: *Channel,

        pub fn transport(self: *End) Transport {
            return .{
                .context = self,
                .read_fn = readImpl,
                .write_fn = writeImpl,
                .close_fn = closeImpl,
            };
        }

        fn readImpl(ctx: *anyopaque, a: Allocator) anyerror!?[]u8 {
            const self: *End = @ptrCast(@alignCast(ctx));
            return self.rx.recv(a);
        }

        fn writeImpl(ctx: *anyopaque, payload: []const u8) anyerror!void {
            const self: *End = @ptrCast(@alignCast(ctx));
            return self.tx.send(payload);
        }

        fn closeImpl(ctx: *anyopaque) void {
            const self: *End = @ptrCast(@alignCast(ctx));
            self.tx.close();
            self.rx.close();
        }
    };

    c2a: Channel = undefined,
    a2c: Channel = undefined,
    client_end: End = undefined,
    agent_end: End = undefined,

    pub fn init(self: *MemoryTransport, gpa: Allocator, io: Io) void {
        self.c2a.init(gpa, io);
        self.a2c.init(gpa, io);
        self.client_end = .{ .rx = &self.a2c, .tx = &self.c2a };
        self.agent_end = .{ .rx = &self.c2a, .tx = &self.a2c };
    }

    pub fn client(self: *MemoryTransport) Transport {
        return self.client_end.transport();
    }

    pub fn agent(self: *MemoryTransport) Transport {
        return self.agent_end.transport();
    }

    pub fn close(self: *MemoryTransport) void {
        self.c2a.close();
        self.a2c.close();
    }

    pub fn deinit(self: *MemoryTransport) void {
        self.c2a.deinit();
        self.a2c.deinit();
    }
};

/// NDJSON transport over explicit std.Io files (defaults to stdin/stdout).
pub const StdioTransport = struct {
    io: Io,
    in_file: Io.File,
    out_file: Io.File,
    max_bytes: usize = framing.default_max_frame_bytes,
    read_buf: [16384]u8 = undefined,
    file_reader: Io.File.Reader = undefined,
    frame_reader: framing.Reader = undefined,
    write_lock: Io.Mutex = .init,
    closed: std.atomic.Value(bool) = .init(false),
    close_files: bool = false,

    pub fn init(self: *StdioTransport, io: Io, in_file: Io.File, out_file: Io.File, close_files: bool) void {
        self.* = .{
            .io = io,
            .in_file = in_file,
            .out_file = out_file,
            .close_files = close_files,
        };
        self.file_reader = self.in_file.readerStreaming(io, &self.read_buf);
        self.frame_reader = .{ .source = &self.file_reader.interface, .max_bytes = self.max_bytes };
    }

    pub fn initStdio(self: *StdioTransport, io: Io) void {
        self.init(io, Io.File.stdin(), Io.File.stdout(), false);
    }

    pub fn transport(self: *StdioTransport) Transport {
        return .{
            .context = self,
            .read_fn = readImpl,
            .write_fn = writeImpl,
            .close_fn = closeImpl,
        };
    }

    fn readImpl(ctx: *anyopaque, a: Allocator) anyerror!?[]u8 {
        const self: *StdioTransport = @ptrCast(@alignCast(ctx));
        return self.frame_reader.next(a);
    }

    fn writeImpl(ctx: *anyopaque, payload: []const u8) anyerror!void {
        const self: *StdioTransport = @ptrCast(@alignCast(ctx));
        if (self.closed.load(.acquire)) return error.Closed;
        const valid = (try framing.decodeLine(payload, self.max_bytes)) orelse return error.InvalidFrame;
        try self.write_lock.lock(self.io);
        defer self.write_lock.unlock(self.io);
        if (self.closed.load(.acquire)) return error.Closed;
        try self.out_file.writeStreamingAll(self.io, valid);
        try self.out_file.writeStreamingAll(self.io, "\n");
    }

    fn closeImpl(ctx: *anyopaque) void {
        const self: *StdioTransport = @ptrCast(@alignCast(ctx));
        if (!self.closed.swap(true, .acq_rel) and self.close_files) {
            self.out_file.close(self.io);
            self.in_file.close(self.io);
        }
    }
};

/// Spawns an external ACP v2 Agent subprocess and drives it over stdin/stdout pipes.
pub const ChildProcessTransport = struct {
    io: Io,
    child: std.process.Child,
    stdio: StdioTransport = undefined,
    stdin_closed: bool = false,

    pub fn spawn(
        self: *ChildProcessTransport,
        io: Io,
        argv: []const []const u8,
        cwd: ?[]const u8,
        environ_map: ?*const std.process.Environ.Map,
    ) !void {
        const child = try std.process.spawn(io, .{
            .argv = argv,
            .cwd = if (cwd) |dir| .{ .path = dir } else .inherit,
            .environ_map = environ_map,
            .stdin = .pipe,
            .stdout = .pipe,
            .stderr = .inherit,
        });
        self.* = .{ .io = io, .child = child };
        self.stdio.init(io, self.child.stdout.?, self.child.stdin.?, false);
    }

    pub fn transport(self: *ChildProcessTransport) Transport {
        return .{
            .context = self,
            .read_fn = readImpl,
            .write_fn = writeImpl,
            .close_fn = closeImpl,
        };
    }

    fn readImpl(ctx: *anyopaque, a: Allocator) anyerror!?[]u8 {
        const self: *ChildProcessTransport = @ptrCast(@alignCast(ctx));
        return self.stdio.transport().readFrame(a);
    }

    fn writeImpl(ctx: *anyopaque, payload: []const u8) anyerror!void {
        const self: *ChildProcessTransport = @ptrCast(@alignCast(ctx));
        return self.stdio.transport().writeFrame(payload);
    }

    fn closeImpl(ctx: *anyopaque) void {
        const self: *ChildProcessTransport = @ptrCast(@alignCast(ctx));
        if (!self.stdin_closed) {
            self.stdin_closed = true;
            if (self.child.stdin) |f| {
                f.close(self.io);
                self.child.stdin = null;
            }
            if (self.child.stdout) |f| {
                f.close(self.io);
                self.child.stdout = null;
            }
        }
    }

    pub fn deinit(self: *ChildProcessTransport) void {
        closeImpl(self);
        _ = self.child.wait(self.io) catch {
            self.child.kill(self.io);
        };
    }
};
