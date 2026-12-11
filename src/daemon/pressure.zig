//! RFC-0002 §1.1 & §3: Host resource pressure probe (`SystemPressureProbe` & `MockPressureProbe`)
//! normalizing CPU/RAM/Swap/Disk telemetry into 3-level `core.PressureLevel` and `protocol.NodeMetrics`.

const std = @import("std");
const builtin = @import("builtin");
const core = @import("../core/root.zig");
const protocol = @import("../protocol/root.zig");

pub const PressureSnapshot = struct {
    cpu_permille: u32,
    ram_used_bytes: u64,
    ram_total_bytes: u64,
    swap_used_bytes: u64 = 0,
    swap_total_bytes: u64 = 0,
    disk_free_bytes: u64,
    disk_total_bytes: u64,
    pressure_disk: core.PressureLevel,
    pressure_memory: core.PressureLevel,
    pressure_cpu_io: core.PressureLevel,
    collected_ms: u64,

    pub fn toNodeMetrics(
        self: PressureSnapshot,
        tunnel_path: protocol.TunnelPathKind,
        tunnel_rtt_ms: ?u32,
        top_procs: []const core.ProcResourceUsage,
        top_host_procs: []const protocol.HostProcSummary,
    ) protocol.NodeMetrics {
        return .{
            .cpu_permille = self.cpu_permille,
            .ram_used_bytes = self.ram_used_bytes,
            .ram_total_bytes = self.ram_total_bytes,
            .swap_used_bytes = self.swap_used_bytes,
            .swap_total_bytes = self.swap_total_bytes,
            .disk_free_bytes = self.disk_free_bytes,
            .disk_total_bytes = self.disk_total_bytes,
            .pressure_disk = self.pressure_disk,
            .pressure_memory = self.pressure_memory,
            .pressure_cpu_io = self.pressure_cpu_io,
            .tunnel_path = tunnel_path,
            .tunnel_rtt_ms = tunnel_rtt_ms,
            .top_procs = top_procs,
            .top_host_procs = top_host_procs,
            .collected_ms = self.collected_ms,
        };
    }
};

pub const PressureProbe = struct {
    ptr: *anyopaque,
    vtable: *const VTable,

    pub const VTable = struct {
        sample: *const fn (ptr: *anyopaque, io: std.Io, now_ms: u64) PressureSnapshot,
    };

    pub fn sample(self: PressureProbe, io: std.Io, now_ms: u64) PressureSnapshot {
        return self.vtable.sample(self.ptr, io, now_ms);
    }
};

/// Pure deterministic threshold classifier (`normal < elevated (80%) < critical (92%)`).
pub fn classifyPermille(used_permille: u32, elevated_threshold: u32, critical_threshold: u32) core.PressureLevel {
    if (used_permille >= critical_threshold) return .critical;
    if (used_permille >= elevated_threshold) return .elevated;
    return .normal;
}

/// Deterministic mock probe for unit tests & simulation.
pub const MockPressureProbe = struct {
    snapshot: PressureSnapshot = .{
        .cpu_permille = 150,
        .ram_used_bytes = 4 * 1024 * 1024 * 1024,
        .ram_total_bytes = 16 * 1024 * 1024 * 1024,
        .disk_free_bytes = 50 * 1024 * 1024 * 1024,
        .disk_total_bytes = 200 * 1024 * 1024 * 1024,
        .pressure_disk = .normal,
        .pressure_memory = .normal,
        .pressure_cpu_io = .normal,
        .collected_ms = 0,
    },

    pub fn probe(self: *MockPressureProbe) PressureProbe {
        return .{
            .ptr = @ptrCast(self),
            .vtable = &.{ .sample = sampleImpl },
        };
    }

    fn sampleImpl(ptr: *anyopaque, _: std.Io, now_ms: u64) PressureSnapshot {
        const self: *MockPressureProbe = @ptrCast(@alignCast(ptr));
        var s = self.snapshot;
        s.collected_ms = now_ms;
        return s;
    }
};

const DarwinLoadAvg = extern struct {
    ldavg: [3]u32,
    fscale: c_long,
};

const DarwinSwapUsage = extern struct {
    xsu_total: u64,
    xsu_avail: u64,
    xsu_used: u64,
    xsu_pagesize: u32,
    xsu_encrypted: bool,
};

const DarwinStatvfs = extern struct {
    f_bsize: c_ulong,
    f_frsize: c_ulong,
    f_blocks: u32,
    f_bfree: u32,
    f_bavail: u32,
    f_files: u32,
    f_ffree: u32,
    f_favail: u32,
    f_fsid: c_ulong,
    f_flag: c_ulong,
    f_namemax: c_ulong,
};

const LinuxStatvfs = extern struct {
    f_bsize: c_ulong,
    f_frsize: c_ulong,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_favail: u64,
    f_fsid: c_ulong,
    f_flag: c_ulong,
    f_namemax: c_ulong,
    __f_spare: [6]c_int,
};

const PosixStatvfs = if (builtin.os.tag == .macos) DarwinStatvfs else LinuxStatvfs;

extern "c" fn statvfs(path: [*:0]const u8, buf: *PosixStatvfs) c_int;

/// Native host OS resource pressure probe (macOS `sysctlbyname` + `statvfs`; Linux `/proc/*` + `statvfs`).
pub const SystemPressureProbe = struct {
    mount_path: [:0]const u8 = "/",

    pub fn probe(self: *SystemPressureProbe) PressureProbe {
        return .{
            .ptr = @ptrCast(self),
            .vtable = &.{ .sample = sampleImpl },
        };
    }

    fn sampleImpl(ptr: *anyopaque, io: std.Io, now_ms: u64) PressureSnapshot {
        const self: *SystemPressureProbe = @ptrCast(@alignCast(ptr));
        if (builtin.os.tag == .macos) {
            return sampleDarwin(self.mount_path, now_ms);
        } else if (builtin.os.tag == .linux) {
            return sampleLinux(io, self.mount_path, now_ms);
        }
        return .{
            .cpu_permille = 0,
            .ram_used_bytes = 0,
            .ram_total_bytes = 0,
            .disk_free_bytes = 0,
            .disk_total_bytes = 0,
            .pressure_disk = .normal,
            .pressure_memory = .normal,
            .pressure_cpu_io = .normal,
            .collected_ms = now_ms,
        };
    }
};

fn sampleDisk(mount_path: [:0]const u8) struct { free: u64, total: u64, level: core.PressureLevel } {
    var st: PosixStatvfs = std.mem.zeroes(PosixStatvfs);
    if (statvfs(mount_path.ptr, &st) != 0) {
        return .{ .free = 0, .total = 0, .level = .normal };
    }
    const unit: u64 = if (st.f_frsize > 0) @intCast(st.f_frsize) else @intCast(st.f_bsize);
    const total: u64 = @as(u64, st.f_blocks) *| unit;
    const avail: u64 = @as(u64, st.f_bavail) *| unit;
    const used_permille: u32 = if (total > 0) @intCast(((total -| avail) * 1000) / total) else 0;
    return .{
        .free = avail,
        .total = total,
        .level = classifyPermille(used_permille, 850, 950),
    };
}

fn readSysctlVal(comptime T: type, name: [*:0]const u8) ?T {
    var val: T = undefined;
    var size: usize = @sizeOf(T);
    if (std.c.sysctlbyname(name, &val, &size, null, 0) != 0 or size != @sizeOf(T)) return null;
    return val;
}

fn sampleDarwin(mount_path: [:0]const u8, now_ms: u64) PressureSnapshot {
    const disk = sampleDisk(mount_path);
    const total_ram = readSysctlVal(u64, "hw.memsize") orelse 0;
    const page_size: u64 = @intCast(readSysctlVal(u32, "hw.pagesize") orelse 4096);
    const free_pages: u64 = @intCast(readSysctlVal(u32, "vm.page_free_count") orelse 0);
    const avail_ram = @min(total_ram, free_pages *| page_size);
    const used_ram = total_ram -| avail_ram;

    const swap = readSysctlVal(DarwinSwapUsage, "vm.swapusage") orelse std.mem.zeroes(DarwinSwapUsage);
    const ncpu: u64 = @intCast(@max(1, readSysctlVal(i32, "hw.ncpu") orelse 1));
    const cpu_permille: u32 = if (readSysctlVal(DarwinLoadAvg, "vm.loadavg")) |l| blk: {
        const fscale: u64 = @intCast(@max(1, l.fscale));
        const pct = (@as(u64, l.ldavg[0]) * 1000) / (fscale * ncpu);
        break :blk @intCast(@min(pct, 10_000));
    } else 0;

    // Authoritative macOS kernel VM pressure signal:
    // 1 = NOTE_MEMORYSTATUS_PRESSURE_NORMAL, 2 = WARN (elevated), >= 4 = CRITICAL.
    // Using `vm.page_free_count` alone falsely reports ~99% usage because macOS keeps
    // inactive/reclaimable page cache populated by design.
    const mem_level: core.PressureLevel = if (readSysctlVal(i32, "kern.memorystatus_vm_pressure_level")) |lvl| blk: {
        if (lvl >= 4) break :blk .critical;
        if (lvl >= 2) break :blk .elevated;
        break :blk .normal;
    } else blk: {
        const mem_permille: u32 = if (total_ram > 0) @intCast((used_ram * 1000) / total_ram) else 0;
        const swap_permille: u32 = if (swap.xsu_total > 0) @intCast((swap.xsu_used * 1000) / swap.xsu_total) else 0;
        if (mem_permille >= 940 or swap_permille >= 950) break :blk .critical;
        if (mem_permille >= 850 or swap_permille >= 850) break :blk .elevated;
        break :blk .normal;
    };

    return .{
        .cpu_permille = cpu_permille,
        .ram_used_bytes = used_ram,
        .ram_total_bytes = total_ram,
        .swap_used_bytes = swap.xsu_used,
        .swap_total_bytes = swap.xsu_total,
        .disk_free_bytes = disk.free,
        .disk_total_bytes = disk.total,
        .pressure_disk = disk.level,
        .pressure_memory = mem_level,
        .pressure_cpu_io = classifyPermille(cpu_permille, 850, 1500),
        .collected_ms = now_ms,
    };
}

fn sampleLinux(io: std.Io, mount_path: [:0]const u8, now_ms: u64) PressureSnapshot {
    const disk = sampleDisk(mount_path);
    var total_ram: u64 = 0;
    var avail_ram: u64 = 0;
    var swap_total: u64 = 0;
    var swap_free: u64 = 0;

    var mem_buf: [4096]u8 = undefined;
    if (std.Io.Dir.cwd().readFile(io, "/proc/meminfo", &mem_buf)) |content| {
        var it = std.mem.splitScalar(u8, content, '\n');
        while (it.next()) |line| {
            if (parseProcMemKb(line, "MemTotal:")) |kb| total_ram = kb * 1024;
            if (parseProcMemKb(line, "MemAvailable:")) |kb| avail_ram = kb * 1024;
            if (parseProcMemKb(line, "SwapTotal:")) |kb| swap_total = kb * 1024;
            if (parseProcMemKb(line, "SwapFree:")) |kb| swap_free = kb * 1024;
        }
    } else |_| {}

    const used_ram = total_ram -| avail_ram;
    const swap_used = swap_total -| swap_free;
    const mem_permille: u32 = if (total_ram > 0) @intCast((used_ram * 1000) / total_ram) else 0;

    return .{
        .cpu_permille = 0,
        .ram_used_bytes = used_ram,
        .ram_total_bytes = total_ram,
        .swap_used_bytes = swap_used,
        .swap_total_bytes = swap_total,
        .disk_free_bytes = disk.free,
        .disk_total_bytes = disk.total,
        .pressure_disk = disk.level,
        .pressure_memory = classifyPermille(mem_permille, 850, 920),
        .pressure_cpu_io = .normal,
        .collected_ms = now_ms,
    };
}

fn parseProcMemKb(line: []const u8, prefix: []const u8) ?u64 {
    if (!std.mem.startsWith(u8, line, prefix)) return null;
    const rest = std.mem.trim(u8, line[prefix.len..], " \t");
    const end = std.mem.indexOfScalar(u8, rest, ' ') orelse rest.len;
    return std.fmt.parseInt(u64, rest[0..end], 10) catch null;
}

test "SystemPressureProbe and MockPressureProbe produce valid PressureSnapshot and NodeMetrics" {
    const io = std.testing.io;

    var sys_probe = SystemPressureProbe{};
    const sys_snap = sys_probe.probe().sample(io, 12_345);
    try std.testing.expectEqual(@as(u64, 12_345), sys_snap.collected_ms);
    if (builtin.os.tag == .macos) {
        try std.testing.expect(sys_snap.ram_total_bytes > 0);
        try std.testing.expect(sys_snap.disk_total_bytes > 0);
    }

    var mock = MockPressureProbe{};
    mock.snapshot.pressure_memory = .critical;
    const metrics = mock.probe().sample(io, 999).toNodeMetrics(.direct, 2, &.{}, &.{});
    try std.testing.expectEqual(core.PressureLevel.critical, metrics.pressure_memory);
    try std.testing.expectEqual(protocol.TunnelPathKind.direct, metrics.tunnel_path);
}
