const std = @import("std");

pub fn build(b: *std.Build) void {
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{});

    const tunnel_lib_dir = resolveLibDir(
        b,
        b.option(
            []const u8,
            "tunnel-lib-dir",
            "Path to directory containing liboctoii_tunnel_ffi.{a,dylib} (env: OCTOII_TUNNEL_LIB_DIR)",
        ),
        "OCTOII_TUNNEL_LIB_DIR",
        &.{
            "../octoii-tunnel/target/release",
            "../../octoii-works/octoii-tunnel/target/release",
        },
    );

    const siphon_lib_dir = resolveLibDir(
        b,
        b.option(
            []const u8,
            "siphon-lib-dir",
            "Path to directory containing libsiphon.{a,dylib} (env: OCTOII_SIPHON_LIB_DIR)",
        ),
        "OCTOII_SIPHON_LIB_DIR",
        &.{
            "../siphon/target/release",
            "../../octoii-works/siphon/target/release",
        },
    );

    const ghostty_dep = b.dependency("ghostty", .{
        .target = target,
        .optimize = optimize,
    });
    const ghostty_vt_mod = ghostty_dep.module("ghostty-vt");

    const lz4_dep = b.dependency("lz4", .{});
    const lz4_tc = b.addTranslateC(.{
        .root_source_file = lz4_dep.path("lib/lz4.h"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
    });
    const lz4_c_mod = lz4_tc.createModule();

    const tunnel_tc = b.addTranslateC(.{
        .root_source_file = b.path("include/octoii_tunnel.h"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
    });
    const tunnel_c_mod = tunnel_tc.createModule();

    const siphon_tc = b.addTranslateC(.{
        .root_source_file = b.path("include/siphon.h"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
    });
    const siphon_c_mod = siphon_tc.createModule();

    const octoii_h_tc = b.addTranslateC(.{
        .root_source_file = b.path("include/octoii.h"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
    });
    const octoii_h_c_mod = octoii_h_tc.createModule();

    const quickjs_dep = b.dependency("quickjs_ng", .{});
    const quickjs_tc = b.addTranslateC(.{
        .root_source_file = quickjs_dep.path("quickjs.h"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
    });
    const quickjs_c_mod = quickjs_tc.createModule();

    const octoii_mod = b.addModule("octoii", .{
        .root_source_file = b.path("src/root.zig"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
        .imports = &.{
            .{ .name = "ghostty-vt", .module = ghostty_vt_mod },
            .{ .name = "octoii_tunnel_c", .module = tunnel_c_mod },
            .{ .name = "siphon_c", .module = siphon_c_mod },
            .{ .name = "octoii_c", .module = octoii_h_c_mod },
            .{ .name = "lz4_c", .module = lz4_c_mod },
            .{ .name = "quickjs_c", .module = quickjs_c_mod },
        },
    });
    octoii_mod.addIncludePath(lz4_dep.path("lib"));
    octoii_mod.addCSourceFile(.{
        .file = lz4_dep.path("lib/lz4.c"),
        .flags = &.{"-O2"},
    });
    octoii_mod.addIncludePath(quickjs_dep.path("."));
    octoii_mod.addCSourceFiles(.{
        .root = quickjs_dep.path("."),
        .files = &.{
            "dtoa.c",
            "libregexp.c",
            "libunicode.c",
            "quickjs.c",
        },
        .flags = &.{
            "-std=c11",
            "-D_GNU_SOURCE",
            "-DQUICKJS_NG_BUILD",
            "-funsigned-char",
            "-O2",
        },
    });
    if (!target.result.os.tag.isDarwin() and target.result.os.tag != .windows) {
        octoii_mod.linkSystemLibrary("m", .{});
    }
    linkTunnelFfi(octoii_mod, target, tunnel_lib_dir);
    linkSiphonFfi(octoii_mod, siphon_lib_dir);

    const lib = b.addLibrary(.{
        .linkage = .static,
        .name = "octoii",
        .root_module = octoii_mod,
    });
    b.installArtifact(lib);
    b.installFile("include/octoii.h", "include/octoii.h");

    const exe = b.addExecutable(.{
        .name = "octoii",
        .root_module = b.createModule(.{
            .root_source_file = b.path("src/main.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{
                .{ .name = "octoii", .module = octoii_mod },
            },
        }),
    });
    b.installArtifact(exe);

    const run_step = b.step("run", "Run the octoii CLI");
    const run_cmd = b.addRunArtifact(exe);
    run_step.dependOn(&run_cmd.step);
    run_cmd.step.dependOn(b.getInstallStep());
    run_cmd.addPassthruArgs();

    const mod_tests = b.addTest(.{
        .root_module = octoii_mod,
    });
    const run_mod_tests = b.addRunArtifact(mod_tests);

    const exe_tests = b.addTest(.{
        .root_module = exe.root_module,
    });
    const run_exe_tests = b.addRunArtifact(exe_tests);

    const test_step = b.step("test", "Run all unit and integration tests");
    test_step.dependOn(&run_mod_tests.step);
    test_step.dependOn(&run_exe_tests.step);
}

fn linkTunnelFfi(
    mod: *std.Build.Module,
    target: std.Build.ResolvedTarget,
    tunnel_lib_dir: []const u8,
) void {
    mod.addLibraryPath(.{ .cwd_relative = tunnel_lib_dir });
    mod.linkSystemLibrary("octoii_tunnel_ffi", .{
        .preferred_link_mode = .static,
    });
    if (target.result.os.tag.isDarwin()) {
        mod.linkFramework("Security", .{});
        mod.linkFramework("CoreFoundation", .{});
        mod.linkFramework("SystemConfiguration", .{});
        mod.linkSystemLibrary("resolv", .{});
        mod.linkSystemLibrary("iconv", .{});
    } else if (target.result.os.tag == .linux) {
        mod.linkSystemLibrary("pthread", .{});
        mod.linkSystemLibrary("dl", .{});
        mod.linkSystemLibrary("m", .{});
    } else if (target.result.os.tag == .windows) {
        mod.linkSystemLibrary("ws2_32", .{});
        mod.linkSystemLibrary("bcrypt", .{});
        mod.linkSystemLibrary("userenv", .{});
        mod.linkSystemLibrary("ntdll", .{});
        mod.linkSystemLibrary("iphlpapi", .{});
        mod.linkSystemLibrary("crypt32", .{});
    }
}

fn resolveLibDir(
    b: *std.Build,
    cli_opt: ?[]const u8,
    env_key: []const u8,
    relative_candidates: []const []const u8,
) []const u8 {
    if (cli_opt) |dir| {
        if (dir.len > 0) return dir;
    }
    if (b.graph.environ_map.get(env_key)) |dir| {
        if (dir.len > 0) return dir;
    }
    const cwd = std.Io.Dir.cwd();
    for (relative_candidates) |candidate| {
        if (cwd.realPathFileAlloc(b.graph.io, candidate, b.allocator)) |abs_path| {
            return abs_path;
        } else |_| {}
    }
    return relative_candidates[0];
}

fn linkSiphonFfi(
    mod: *std.Build.Module,
    siphon_lib_dir: []const u8,
) void {
    mod.addLibraryPath(.{ .cwd_relative = siphon_lib_dir });
    mod.addRPath(.{ .cwd_relative = siphon_lib_dir });
    mod.linkSystemLibrary("siphon", .{
        .preferred_link_mode = .dynamic,
    });
}
