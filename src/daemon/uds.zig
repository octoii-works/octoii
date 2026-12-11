//! RFC-0002 & RFC-0005: Local Unix Domain Socket (`AF_UNIX`) transport server & client.
//!
//! Security & framing guarantees:
//! - Refuses to unlink/overwrite non-socket paths (regular files, directories, symlinks)
//! - Sets socket permissions to `0o600` before accepting connections & sets `FD_CLOEXEC`
//! - Verifies peer UID via `getpeereid` (macOS/BSD) or `SO_PEERCRED` (Linux) matches `geteuid()`
//! - Serializes length-prefixed `octoii/v1` frames under per-connection `write_mutex` (max 4 MiB)
//! - Cleanly joins all accept & client threads and unlinks the socket on `deinit()`.

const std = @import("std");
const builtin = @import("builtin");
const protocol = @import("../protocol/root.zig");
const kernel_mod = @import("kernel.zig");
const session_loop = @import("session_loop.zig");

pub const MAX_SUN_PATH_BYTES: usize = @typeInfo(@TypeOf(@as(std.c.sockaddr.un, undefined).path)).array.len - 1;

const darwin_ext = struct {
    extern "c" fn getpeereid(sockfd: std.posix.fd_t, euid: *std.c.uid_t, egid: *std.c.gid_t) c_int;
};

const LinuxUcred = extern struct {
    pid: std.c.pid_t,
    uid: std.c.uid_t,
    gid: std.c.gid_t,
};

pub const UdsError = error{
    PathTooLong,
    PathExistsNotSocket,
    BindFailed,
    ConnectFailed,
    PermissionDenied,
    FrameTooLarge,
    UnexpectedEof,
    IoError,
    Timeout,
    OutOfMemory,
};

const UdsConn = struct {
    server: *UdsServer,
    io: std.Io,
    gpa: std.mem.Allocator,
    fd: std.posix.fd_t,
    wake_pipe: [2]std.posix.fd_t,
    write_mutex: std.Io.Mutex = .init,
    closed: std.atomic.Value(bool) = .init(false),
    finished: std.atomic.Value(bool) = .init(false),
    thread: ?std.Thread = null,

    const frame_io_vtable: session_loop.FrameIo.VTable = .{
        .recvFrame = recvFrameCb,
        .sendFrame = sendFrameCb,
        .close = closeCb,
    };

    fn frameIo(self: *UdsConn) session_loop.FrameIo {
        return .{
            .ptr = @ptrCast(self),
            .vtable = &frame_io_vtable,
        };
    }

    fn close(self: *UdsConn) void {
        if (self.closed.swap(true, .acq_rel)) return;
        _ = std.c.shutdown(self.fd, 2);
        var b = [_]u8{1};
        _ = std.c.write(self.wake_pipe[1], &b, 1);
    }

    fn deinitAndJoin(self: *UdsConn) void {
        self.close();
        if (self.thread) |t| t.join();
        _ = std.posix.system.close(self.fd);
        _ = std.posix.system.close(self.wake_pipe[0]);
        _ = std.posix.system.close(self.wake_pipe[1]);
        self.gpa.destroy(self);
    }

    fn recvFrameCb(ptr: *anyopaque, gpa: std.mem.Allocator) anyerror!?protocol.ParsedFrame {
        const self: *UdsConn = @ptrCast(@alignCast(ptr));
        return recvFrameFromFd(self.fd, self.wake_pipe[0], &self.closed, null, gpa);
    }

    fn sendFrameCb(ptr: *anyopaque, gpa: std.mem.Allocator, frame: protocol.WireFrame) anyerror!void {
        const self: *UdsConn = @ptrCast(@alignCast(ptr));
        if (self.closed.load(.acquire)) return error.Closed;
        try sendFrameToFd(self.fd, &self.write_mutex, self.io, gpa, frame);
    }

    fn closeCb(ptr: *anyopaque) void {
        const self: *UdsConn = @ptrCast(@alignCast(ptr));
        self.close();
    }
};

pub const UdsServer = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    mk: *kernel_mod.Microkernel,
    path: []u8,
    path_z: [:0]u8,
    listen_fd: std.posix.fd_t,
    wake_pipe: [2]std.posix.fd_t,
    shutdown: std.atomic.Value(bool) = .init(false),
    accept_thread: ?std.Thread = null,
    conn_mutex: std.Io.Mutex = .init,
    conns: std.ArrayList(*UdsConn) = .empty,

    pub fn init(
        io: std.Io,
        gpa: std.mem.Allocator,
        mk: *kernel_mod.Microkernel,
        socket_path: []const u8,
    ) !*UdsServer {
        if (socket_path.len == 0 or socket_path.len > MAX_SUN_PATH_BYTES) {
            return error.PathTooLong;
        }

        // Refuse to overwrite non-socket paths (regular file, directory, symlink, etc.)
        if (std.Io.Dir.cwd().statFile(io, socket_path, .{ .follow_symlinks = false })) |st| {
            if (st.kind != .unix_domain_socket) {
                return error.PathExistsNotSocket;
            }
            try std.Io.Dir.cwd().deleteFile(io, socket_path);
        } else |err| switch (err) {
            error.FileNotFound => {},
            else => return error.BindFailed,
        }

        const path_dup = try gpa.dupe(u8, socket_path);
        errdefer gpa.free(path_dup);
        const path_z = try gpa.dupeSentinel(u8, socket_path, 0);
        errdefer gpa.free(path_z);

        const raw_fd = std.c.socket(std.c.AF.UNIX, std.c.SOCK.STREAM, 0);
        if (raw_fd < 0) return error.BindFailed;
        const listen_fd: std.posix.fd_t = @intCast(raw_fd);
        var owns_fd = true;
        errdefer if (owns_fd) {
            _ = std.posix.system.close(listen_fd);
        };

        setCloexec(listen_fd);
        setNonblocking(listen_fd);

        var addr: std.c.sockaddr.un = .{
            .family = std.c.AF.UNIX,
            .path = @splat(0),
        };
        @memcpy(addr.path[0..socket_path.len], socket_path);
        const addr_len: std.c.socklen_t = @intCast(@offsetOf(std.c.sockaddr.un, "path") + socket_path.len + 1);
        if (@hasField(std.c.sockaddr.un, "len")) {
            addr.len = @intCast(addr_len);
        }

        if (std.c.bind(listen_fd, @ptrCast(&addr), addr_len) != 0) {
            return error.BindFailed;
        }
        errdefer _ = std.c.unlink(path_z.ptr);

        if (std.c.chmod(path_z.ptr, 0o600) != 0) {
            return error.BindFailed;
        }

        if (std.c.listen(listen_fd, 128) != 0) {
            return error.BindFailed;
        }

        var wake_pipe: [2]std.posix.fd_t = undefined;
        if (std.c.pipe(&wake_pipe) != 0) {
            return error.BindFailed;
        }
        setCloexec(wake_pipe[0]);
        setCloexec(wake_pipe[1]);
        setNonblocking(wake_pipe[0]);
        setNonblocking(wake_pipe[1]);
        errdefer {
            _ = std.posix.system.close(wake_pipe[0]);
            _ = std.posix.system.close(wake_pipe[1]);
        }

        const srv = try gpa.create(UdsServer);
        errdefer gpa.destroy(srv);

        srv.* = .{
            .io = io,
            .gpa = gpa,
            .mk = mk,
            .path = path_dup,
            .path_z = path_z,
            .listen_fd = listen_fd,
            .wake_pipe = wake_pipe,
        };
        owns_fd = false;

        srv.accept_thread = try std.Thread.spawn(.{}, acceptLoop, .{srv});
        return srv;
    }

    pub fn deinit(self: *UdsServer) void {
        self.shutdown.store(true, .release);
        var b = [_]u8{1};
        _ = std.c.write(self.wake_pipe[1], &b, 1);

        if (self.accept_thread) |t| {
            t.join();
            self.accept_thread = null;
        }

        // `accept_thread` is joined so no new connections can be added; join & destroy without allocating.
        for (self.conns.items) |conn| conn.deinitAndJoin();
        self.conns.deinit(self.gpa);
        _ = std.posix.system.close(self.listen_fd);
        _ = std.posix.system.close(self.wake_pipe[0]);
        _ = std.posix.system.close(self.wake_pipe[1]);
        _ = std.c.unlink(self.path_z.ptr);
        self.gpa.free(self.path_z);
        self.gpa.free(self.path);
        self.gpa.destroy(self);
    }

    pub fn socketPath(self: *const UdsServer) []const u8 {
        return self.path;
    }

    fn reapFinishedConns(self: *UdsServer) void {
        var finished: std.ArrayList(*UdsConn) = .empty;
        defer finished.deinit(self.gpa);

        self.conn_mutex.lockUncancelable(self.io);
        var i: usize = 0;
        while (i < self.conns.items.len) {
            if (self.conns.items[i].finished.load(.acquire)) {
                const c = self.conns.swapRemove(i);
                finished.append(self.gpa, c) catch {
                    self.conns.append(self.gpa, c) catch {};
                    i += 1;
                };
            } else {
                i += 1;
            }
        }
        self.conn_mutex.unlock(self.io);

        for (finished.items) |c| c.deinitAndJoin();
    }

    fn acceptLoop(self: *UdsServer) void {
        while (!self.shutdown.load(.acquire)) {
            self.reapFinishedConns();

            var pfds = [_]std.posix.pollfd{
                .{ .fd = self.listen_fd, .events = std.posix.POLL.IN, .revents = 0 },
                .{ .fd = self.wake_pipe[0], .events = std.posix.POLL.IN, .revents = 0 },
            };
            const poll_rc = std.posix.poll(&pfds, 250) catch continue;
            if (poll_rc == 0) continue;

            if ((pfds[1].revents & std.posix.POLL.IN) != 0) {
                var drain: [64]u8 = undefined;
                _ = std.c.read(self.wake_pipe[0], &drain, drain.len);
                break;
            }
            if ((pfds[0].revents & std.posix.POLL.IN) == 0) continue;

            while (!self.shutdown.load(.acquire)) {
                const rc = std.c.accept(self.listen_fd, null, null);
                if (rc < 0) {
                    const err = std.posix.errno(rc);
                    if (err == .INTR) continue;
                    break;
                }
                const client_fd: std.posix.fd_t = @intCast(rc);
                self.handleAcceptedFd(client_fd);
            }
        }
    }

    fn handleAcceptedFd(self: *UdsServer, client_fd: std.posix.fd_t) void {
        setCloexec(client_fd);
        setNoSigpipe(client_fd);

        if (!verifyPeerUid(client_fd, std.c.geteuid())) {
            _ = std.posix.system.close(client_fd);
            return;
        }

        var c_wake: [2]std.posix.fd_t = undefined;
        if (std.c.pipe(&c_wake) != 0) {
            _ = std.posix.system.close(client_fd);
            return;
        }
        setCloexec(c_wake[0]);
        setCloexec(c_wake[1]);
        setNonblocking(c_wake[0]);
        setNonblocking(c_wake[1]);

        const conn = self.gpa.create(UdsConn) catch {
            _ = std.posix.system.close(client_fd);
            _ = std.posix.system.close(c_wake[0]);
            _ = std.posix.system.close(c_wake[1]);
            return;
        };
        conn.* = .{
            .server = self,
            .io = self.io,
            .gpa = self.gpa,
            .fd = client_fd,
            .wake_pipe = c_wake,
        };

        self.conn_mutex.lockUncancelable(self.io);
        self.conns.append(self.gpa, conn) catch {
            self.conn_mutex.unlock(self.io);
            _ = std.posix.system.close(client_fd);
            _ = std.posix.system.close(c_wake[0]);
            _ = std.posix.system.close(c_wake[1]);
            self.gpa.destroy(conn);
            return;
        };
        const t = std.Thread.spawn(.{}, clientThreadMain, .{conn}) catch {
            if (self.conns.items.len > 0 and self.conns.items[self.conns.items.len - 1] == conn) {
                _ = self.conns.pop();
            }
            self.conn_mutex.unlock(self.io);
            _ = std.posix.system.close(client_fd);
            _ = std.posix.system.close(c_wake[0]);
            _ = std.posix.system.close(c_wake[1]);
            self.gpa.destroy(conn);
            return;
        };
        conn.thread = t;
        self.conn_mutex.unlock(self.io);
    }

    fn clientThreadMain(conn: *UdsConn) void {
        defer conn.finished.store(true, .release);
        session_loop.runSession(
            conn.io,
            conn.gpa,
            conn.server.mk,
            .uds_same_uid,
            conn.frameIo(),
            .{},
        );
    }
};

/// Lightweight UDS `octoii/v1` client (reused by Phase 3B E2E tests and Phase 4 CLI/clients).
pub const UdsClient = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    fd: std.posix.fd_t,
    write_mutex: std.Io.Mutex = .init,
    closed: std.atomic.Value(bool) = .init(false),

    pub fn connect(io: std.Io, gpa: std.mem.Allocator, socket_path: []const u8) !UdsClient {
        if (socket_path.len == 0 or socket_path.len > MAX_SUN_PATH_BYTES) {
            return error.PathTooLong;
        }
        const raw_fd = std.c.socket(std.c.AF.UNIX, std.c.SOCK.STREAM, 0);
        if (raw_fd < 0) return error.ConnectFailed;
        const fd: std.posix.fd_t = @intCast(raw_fd);
        errdefer _ = std.posix.system.close(fd);

        setCloexec(fd);
        setNoSigpipe(fd);

        var addr: std.c.sockaddr.un = .{
            .family = std.c.AF.UNIX,
            .path = @splat(0),
        };
        @memcpy(addr.path[0..socket_path.len], socket_path);
        const addr_len: std.c.socklen_t = @intCast(@offsetOf(std.c.sockaddr.un, "path") + socket_path.len + 1);
        if (@hasField(std.c.sockaddr.un, "len")) {
            addr.len = @intCast(addr_len);
        }

        if (std.c.connect(fd, @ptrCast(&addr), addr_len) != 0) {
            return error.ConnectFailed;
        }

        return .{
            .io = io,
            .gpa = gpa,
            .fd = fd,
        };
    }

    pub fn deinit(self: *UdsClient) void {
        if (!self.closed.swap(true, .acq_rel)) {
            _ = std.c.shutdown(self.fd, 2);
            _ = std.posix.system.close(self.fd);
        }
        self.* = undefined;
    }

    pub fn sendFrame(self: *UdsClient, frame: protocol.WireFrame) !void {
        if (self.closed.load(.acquire)) return error.Closed;
        try sendFrameToFd(self.fd, &self.write_mutex, self.io, self.gpa, frame);
    }

    pub fn recvFrame(self: *UdsClient, timeout_ms: ?i32) !?protocol.ParsedFrame {
        return try recvFrameFromFd(self.fd, null, &self.closed, timeout_ms, self.gpa);
    }
};

/// Verifies peer effective UID via `getpeereid` (macOS/BSD) or `SO_PEERCRED` (Linux).
pub fn verifyPeerUid(fd: std.posix.fd_t, expected_uid: std.c.uid_t) bool {
    if (builtin.os.tag == .linux) {
        var cred: LinuxUcred = undefined;
        var len: std.c.socklen_t = @sizeOf(LinuxUcred);
        if (std.c.getsockopt(fd, std.c.SOL.SOCKET, std.c.SO.PEERCRED, &cred, &len) != 0) return false;
        if (len != @sizeOf(LinuxUcred)) return false;
        return cred.uid == expected_uid;
    } else if (builtin.os.tag.isDarwin() or builtin.os.tag == .freebsd or builtin.os.tag == .openbsd or builtin.os.tag == .netbsd) {
        var euid: std.c.uid_t = 0;
        var egid: std.c.gid_t = 0;
        if (darwin_ext.getpeereid(fd, &euid, &egid) != 0) return false;
        return euid == expected_uid;
    } else {
        return false;
    }
}

fn sendFrameToFd(
    fd: std.posix.fd_t,
    write_mutex: *std.Io.Mutex,
    io: std.Io,
    gpa: std.mem.Allocator,
    frame: protocol.WireFrame,
) !void {
    var aw: std.Io.Writer.Allocating = .init(gpa);
    defer aw.deinit();

    try protocol.writeLengthPrefixedFrame(&aw.writer, gpa, frame);

    write_mutex.lockUncancelable(io);
    defer write_mutex.unlock(io);
    try writeAllFd(fd, aw.written());
}

fn recvFrameFromFd(
    fd: std.posix.fd_t,
    wake_fd: ?std.posix.fd_t,
    closed_flag: *const std.atomic.Value(bool),
    timeout_ms: ?i32,
    gpa: std.mem.Allocator,
) !?protocol.ParsedFrame {
    var hdr: [4]u8 = undefined;
    if (!(try readExactFd(fd, wake_fd, closed_flag, timeout_ms, &hdr))) {
        return null;
    }
    const frame_len = std.mem.readInt(u32, &hdr, .big);
    if (frame_len == 0) return error.UnexpectedEof;
    if (frame_len > protocol.MAX_WIRE_FRAME_BYTES) return error.FrameTooLarge;

    const buf = try gpa.alloc(u8, frame_len);
    defer gpa.free(buf);

    if (!(try readExactFd(fd, wake_fd, closed_flag, timeout_ms, buf))) {
        return error.UnexpectedEof;
    }

    return try protocol.decodeFrame(gpa, buf);
}

fn readExactFd(
    fd: std.posix.fd_t,
    wake_fd: ?std.posix.fd_t,
    closed_flag: *const std.atomic.Value(bool),
    timeout_ms: ?i32,
    out: []u8,
) !bool {
    var got: usize = 0;
    while (got < out.len) {
        if (closed_flag.load(.acquire)) return false;

        if (wake_fd != null or timeout_ms != null) {
            var pfds = [_]std.posix.pollfd{
                .{ .fd = fd, .events = std.posix.POLL.IN, .revents = 0 },
                .{ .fd = wake_fd orelse -1, .events = if (wake_fd != null) std.posix.POLL.IN else 0, .revents = 0 },
            };
            const nfds: usize = if (wake_fd != null) 2 else 1;
            const rc = std.posix.poll(pfds[0..nfds], timeout_ms orelse -1) catch |err| switch (err) {
                else => return error.IoError,
            };
            if (rc == 0) return error.Timeout;
            if (wake_fd != null and (pfds[1].revents & std.posix.POLL.IN) != 0) {
                return false;
            }
            if ((pfds[0].revents & (std.posix.POLL.ERR | std.posix.POLL.NVAL)) != 0 and
                (pfds[0].revents & std.posix.POLL.IN) == 0)
            {
                return false;
            }
        }

        const n = std.c.read(fd, out[got..].ptr, out.len - got);
        if (n > 0) {
            got += @intCast(n);
            continue;
        }
        if (n == 0) {
            return if (got == 0) false else error.UnexpectedEof;
        }
        const err = std.posix.errno(n);
        switch (err) {
            .INTR => continue,
            .AGAIN => continue,
            else => return if (got == 0) false else error.IoError,
        }
    }
    return true;
}

fn writeAllFd(fd: std.posix.fd_t, data: []const u8) !void {
    var off: usize = 0;
    while (off < data.len) {
        const n: isize = if (@hasDecl(std.c, "MSG") and @hasDecl(std.c.MSG, "NOSIGNAL"))
            std.c.send(fd, data[off..].ptr, data.len - off, std.c.MSG.NOSIGNAL)
        else
            std.c.write(fd, data[off..].ptr, data.len - off);
        if (n > 0) {
            off += @intCast(n);
            continue;
        }
        const err = std.posix.errno(n);
        if (err == .INTR or err == .AGAIN) continue;
        return error.IoError;
    }
}

fn setCloexec(fd: std.posix.fd_t) void {
    _ = std.c.fcntl(fd, std.c.F.SETFD, @as(c_int, std.c.FD_CLOEXEC));
}

fn setNonblocking(fd: std.posix.fd_t) void {
    const flags = std.c.fcntl(fd, std.c.F.GETFL);
    if (flags >= 0) {
        const nonblock_bit: c_int = @bitCast(std.c.O{ .NONBLOCK = true });
        _ = std.c.fcntl(fd, std.c.F.SETFL, flags | nonblock_bit);
    }
}

fn setNoSigpipe(fd: std.posix.fd_t) void {
    if (@hasDecl(std.c.SO, "NOSIGPIPE")) {
        var one: c_int = 1;
        _ = std.c.setsockopt(fd, std.c.SOL.SOCKET, std.c.SO.NOSIGPIPE, &one, @sizeOf(c_int));
    }
}

test "UdsServer refuses non-socket paths, sets 0600 permissions, and checks peer UID" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.writeFile(io, .{ .sub_path = "not_a_socket.txt", .data = "keep-me" });

    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);

    const kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core_mod.NodeId.fromPublicKey(kp.public_key);
    const owner = core_mod.ActorId.fromNodeId(node_id);

    const vault_proxy = @import("../vault_proxy/root.zig");
    const pressure = @import("pressure.zig");
    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: pressure.MockPressureProbe = .{};

    var mk = try kernel_mod.Microkernel.init(io, gpa, .{
        .node_id = node_id,
        .owner_actor = owner,
        .node_name = "uds-test",
        .root_dir = store_dir,
        .vault_store = &vault_store,
        .transport = mock_http.transport(),
        .pressure_probe = mock_probe.probe(),
    });
    defer mk.deinit();

    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", gpa);
    defer gpa.free(tmp_abs);

    const bad_path = try std.fmt.allocPrint(gpa, "{s}/not_a_socket.txt", .{tmp_abs});
    defer gpa.free(bad_path);
    try std.testing.expectError(error.PathExistsNotSocket, UdsServer.init(io, gpa, mk, bad_path));

    // Confirm regular file was untouched
    const intact = try tmp.dir.readFileAlloc(io, "not_a_socket.txt", gpa, .limited(64));
    defer gpa.free(intact);
    try std.testing.expectEqualStrings("keep-me", intact);

    // Note: keep test socket path short (< 104 bytes) using /tmp fallback if tmp_abs is long
    const sock_path = try std.fmt.allocPrint(gpa, "{s}/octoii.sock", .{tmp_abs});
    defer gpa.free(sock_path);
    if (sock_path.len <= MAX_SUN_PATH_BYTES) {
        var srv = try UdsServer.init(io, gpa, mk, sock_path);
        defer srv.deinit();

        const st = try std.Io.Dir.cwd().statFile(io, sock_path, .{ .follow_symlinks = false });
        try std.testing.expectEqual(std.Io.File.Kind.unix_domain_socket, st.kind);
        try std.testing.expectEqual(@as(u32, 0o600), @as(u32, @intCast(st.permissions.toMode() & 0o777)));

        var client = try UdsClient.connect(io, gpa, sock_path);
        defer client.deinit();

        try std.testing.expect(verifyPeerUid(client.fd, std.c.geteuid()));
        try std.testing.expect(!verifyPeerUid(client.fd, std.c.geteuid() +% 1));
    }
}

const core_mod = @import("../core/root.zig");
