//! Run the actual CLI with a one-process I/O fault at the second publication.
//! The first commit creates the Thread. No fault controls enter the installed CLI.
const std = @import("std");
const cli = @import("cli");
const Io = std.Io;

const Probe = struct {
    threaded: Io.Threaded,
    publications: usize = 0,
    state: enum { initial, renamed, lost, checking, verified, failed } = .initial,
    persistent: bool,

    fn owner(ctx: ?*anyopaque) *Probe {
        const threaded: *Io.Threaded = @ptrCast(@alignCast(ctx.?));
        return @fieldParentPtr("threaded", threaded);
    }

    fn rename(ctx: ?*anyopaque, from: Io.Dir, src: []const u8, to: Io.Dir, dst: []const u8) Io.Dir.RenameError!void {
        const self = owner(ctx);
        try from.rename(src, to, dst, self.threaded.io());
        if (std.mem.eql(u8, dst, "state.json")) {
            self.publications += 1;
            if (self.publications == 2) self.state = .renamed;
        }
    }

    fn open(ctx: ?*anyopaque, dir: Io.Dir, path: []const u8, options: Io.Dir.OpenFileOptions) Io.File.OpenError!Io.File {
        const self = owner(ctx);
        const file = try dir.openFile(self.threaded.io(), path, options);
        if (std.mem.eql(u8, path, "state.json") and self.state == .lost) self.state = .checking;
        return file;
    }

    fn sync(ctx: ?*anyopaque, file: Io.File) Io.File.SyncError!void {
        const self = owner(ctx);
        switch (self.state) {
            .renamed => {
                self.state = .lost;
                return error.NoSpaceLeft;
            },
            .checking => {
                // Verification reopens state.json and checks the candidate bytes
                // before re-syncing history. A second failure must stop the CLI.
                if (self.persistent) {
                    self.state = .failed;
                    return error.InputOutput;
                }
                self.state = .verified;
            },
            else => {},
        }
        return file.sync(self.threaded.io());
    }
};

pub fn main(init: std.process.Init) !u8 {
    const mode = init.environ_map.get("OCTOII_TEST_PUBLICATION") orelse return error.MissingTestMode;
    var probe = Probe{
        .threaded = Io.Threaded.init(init.gpa, .{ .environ = init.minimal.environ }),
        .persistent = std.mem.eql(u8, mode, "persistent"),
    };
    defer probe.threaded.deinit();
    var args = init;
    args.io = probe.threaded.io();
    var table = args.io.vtable.*;
    table.dirRename = Probe.rename;
    table.dirOpenFile = Probe.open;
    table.fileSync = Probe.sync;
    args.io.vtable = &table;
    const code = try cli.main(args);
    if (probe.persistent) {
        if (probe.state != .failed or probe.publications != 2) return error.UnexpectedPublication;
    } else if (probe.state != .verified) return error.MissingVerification;
    return code;
}
