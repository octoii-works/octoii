const std = @import("std");

pub fn build(b: *std.Build) void {
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{});

    const core_dep = b.dependency("octoii_core", .{
        .target = target,
        .optimize = optimize,
    });
    const core = core_dep.module("octoii_core");
    const quickjs_dep = core_dep.builder.dependency("quickjs_ng", .{});
    const webp_dep = core_dep.builder.dependency("webp", .{});

    if (b.option(bool, "quickjs-probe", "Enable the Native and WASI QuickJS-ng prototype") orelse false) {
        const probe = b.step("probe", "Verify QuickJS-ng on Native and WASI (requires Node.js)");
        addProbe(b, core_dep, quickjs_dep, b.graph.host, probe);
        addProbe(b, core_dep, quickjs_dep, b.resolveTargetQuery(.{ .cpu_arch = .wasm32, .os_tag = .wasi }), probe);
    }

    b.getInstallStep().dependOn(&b.addInstallFile(quickjs_dep.path("LICENSE"), "share/licenses/octoii/quickjs-ng.txt").step);
    b.getInstallStep().dependOn(&b.addInstallFile(webp_dep.path("COPYING"), "share/licenses/octoii/libwebp.txt").step);

    // Strictly acyclic workspace modules:
    //   core <- extensions <- host <- mcp <- cli
    const extensions = b.addModule("octoii_extensions", .{
        .root_source_file = b.path("packages/extensions/src/root.zig"),
        .target = target,
        .optimize = optimize,
        .imports = &.{
            .{ .name = "octoii_core", .module = core },
        },
    });

    const host = b.addModule("octoii_host", .{
        .root_source_file = b.path("packages/host/src/root.zig"),
        .target = target,
        .optimize = optimize,
        .imports = &.{
            .{ .name = "octoii_core", .module = core },
            .{ .name = "octoii_extensions", .module = extensions },
        },
    });
    if (target.result.os.tag == .linux or target.result.os.tag == .macos) {
        const process = b.addTranslateC(.{
            .root_source_file = b.path("packages/host/src/process.h"),
            .target = target,
            .optimize = optimize,
            .link_libc = true,
        });
        host.addImport("process_c", process.createModule());
        host.addCSourceFile(.{ .file = b.path("packages/host/src/process.c") });
    }

    const mcp = b.addModule("octoii_mcp", .{
        .root_source_file = b.path("packages/mcp/src/root.zig"),
        .target = target,
        .optimize = optimize,
        .imports = &.{
            .{ .name = "octoii_core", .module = core },
            .{ .name = "octoii_host", .module = host },
        },
    });

    // Portable ACP v2 wire layer (zero workspace dependencies; tested on Native + WASI).
    const acp_wire = b.addModule("octoii_acp_wire", .{
        .root_source_file = b.path("packages/acp/src/wire.zig"),
        .target = target,
        .optimize = optimize,
    });

    // Bidirectional ACP v2 runtime (strictly depends only on core + extensions + host).
    const acp = b.addModule("octoii_acp", .{
        .root_source_file = b.path("packages/acp/src/root.zig"),
        .target = target,
        .optimize = optimize,
        .imports = &.{
            .{ .name = "octoii_core", .module = core },
            .{ .name = "octoii_extensions", .module = extensions },
            .{ .name = "octoii_host", .module = host },
        },
    });

    const tests = b.step("test", "Run all workspace package and integration tests");
    const bins = b.step("test-bins", "Install tests for a separate target machine");

    if (target.result.os.tag != .wasi) {
        if (target.result.os.tag == .linux or target.result.os.tag == .macos) {
            const oauth = b.addExecutable(.{ .name = "octoii-oauth-probe", .root_module = b.createModule(.{
                .root_source_file = b.path("probes/oauth.zig"),
                .target = target,
                .optimize = optimize,
                .imports = &.{
                    .{ .name = "octoii_core", .module = core },
                    .{ .name = "octoii_host", .module = host },
                },
            }) });
            b.step("oauth-bin", "Build the local OAuth process probe").dependOn(&b.addInstallArtifact(oauth, .{}).step);

            const cli = b.addExecutable(.{ .name = "octoii", .root_module = b.createModule(.{
                .root_source_file = b.path("apps/cli/src/main.zig"),
                .target = target,
                .optimize = optimize,
                .imports = &.{
                    .{ .name = "octoii_core", .module = core },
                    .{ .name = "octoii_extensions", .module = extensions },
                    .{ .name = "octoii_host", .module = host },
                    .{ .name = "octoii_mcp", .module = mcp },
                    .{ .name = "octoii_acp", .module = acp },
                },
            }) });
            b.installArtifact(cli);

            const fault_cli = b.addExecutable(.{ .name = "octoii-publication-probe", .root_module = b.createModule(.{
                .root_source_file = b.path("probes/publication.zig"),
                .target = target,
                .optimize = optimize,
                .imports = &.{.{ .name = "cli", .module = cli.root_module }},
            }) });
            b.step("publication-bin", "Build the CLI publication failure probe").dependOn(&b.addInstallArtifact(fault_cli, .{}).step);

            for ([_][2][]const u8{
                .{ "packages/host/schemas/config.schema.json", "share/octoii/config.schema.json" },
                .{ "packages/host/schemas/project-config.schema.json", "share/octoii/project-config.schema.json" },
                .{ "packages/mcp/schemas/mcp.schema.json", "share/octoii/mcp.schema.json" },
                .{ "packages/mcp/schemas/project-mcp.schema.json", "share/octoii/project-mcp.schema.json" },
            }) |pair| {
                b.getInstallStep().dependOn(&b.addInstallFile(b.path(pair[0]), pair[1]).step);
            }

            const cli_test = b.addTest(.{ .name = "octoii-test-cli", .root_module = cli.root_module });
            bins.dependOn(&b.addInstallArtifact(cli_test, .{}).step);
            tests.dependOn(&b.addRunArtifact(cli_test).step);

            const run = b.addRunArtifact(cli);
            run.addPassthruArgs();
            b.step("run", "Run the native CLI").dependOn(&run.step);
        }

        const window = b.addExecutable(.{ .name = "octoii-window", .root_module = b.createModule(.{
            .root_source_file = b.path("probes/window.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{
                .{ .name = "octoii_core", .module = core },
                .{ .name = "octoii_host", .module = host },
            },
        }) });
        b.step("window-bin", "Build the long-history recovery probe").dependOn(&b.addInstallArtifact(window, .{}).step);

        const live = b.addExecutable(.{ .name = "octoii-live", .root_module = b.createModule(.{
            .root_source_file = b.path("probes/live.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{
                .{ .name = "octoii_core", .module = core },
                .{ .name = "octoii_host", .module = host },
            },
        }) });
        b.step("live-bin", "Build the opt-in DeepSeek integration probe").dependOn(&b.addInstallArtifact(live, .{}).step);
        b.step("live-deepseek", "Run paid DeepSeek checks against an isolated fixture").dependOn(&b.addRunArtifact(live).step);
    }

    const embed = b.step("embed", "Install the native embedding probes or WASI reactor");
    const library = core_dep.artifact("octoii");
    const install_lib = b.addInstallArtifact(library, .{});
    b.getInstallStep().dependOn(&install_lib.step);

    if (target.result.os.tag == .wasi) {
        const reactor = core_dep.artifact("octoii-reactor");
        const install = b.addInstallArtifact(reactor, .{});
        embed.dependOn(&install.step);
        b.getInstallStep().dependOn(&install.step);
    } else {
        embed.dependOn(&install_lib.step);
        const reference = b.addExecutable(.{ .name = "octoii-native-probe", .root_module = b.createModule(.{
            .root_source_file = b.path("probes/native.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{.{ .name = "octoii_core", .module = core }},
        }) });
        embed.dependOn(&b.addInstallArtifact(reference, .{}).step);

        const harness = b.createModule(.{ .target = target, .optimize = optimize, .link_libc = true });
        harness.addCSourceFile(.{ .file = b.path("probes/embed.c"), .flags = &.{ "-std=c11", "-Wall", "-Wextra", "-Werror" } });
        harness.linkLibrary(library);
        const c_host = b.addExecutable(.{ .name = "octoii-c-probe", .root_module = harness });
        embed.dependOn(&b.addInstallArtifact(c_host, .{}).step);
    }

    const consumer = b.createModule(.{
        .root_source_file = b.path("probes/kernel.zig"),
        .target = target,
        .optimize = optimize,
        .imports = &.{
            .{ .name = "octoii_core", .module = core },
            .{ .name = "octoii_extensions", .module = extensions },
            .{ .name = "octoii_host", .module = host },
            .{ .name = "octoii_mcp", .module = mcp },
        },
    });

    if (target.result.os.tag == .wasi) {
        for ([_]*std.Build.Module{ core, extensions, acp_wire, consumer }, [_][]const u8{
            "octoii-test-core", "octoii-test-extensions", "octoii-test-acp-wire", "octoii-test-consumer",
        }) |module, name| {
            const unit = b.addTest(.{ .name = name, .root_module = module });
            unit.stack_size = 4 * 1024 * 1024;
            bins.dependOn(&b.addInstallArtifact(unit, .{}).step);
            const wasi = b.addSystemCommand(&.{"node"});
            wasi.addFileArg(b.path("probes/wasi.mjs"));
            wasi.addArtifactArg(unit);
            tests.dependOn(&wasi.step);
        }
    } else {
        for ([_]*std.Build.Module{ core, extensions, host, mcp, acp_wire, acp, consumer }, [_][]const u8{
            "octoii-test-core", "octoii-test-extensions", "octoii-test-host", "octoii-test-mcp", "octoii-test-acp-wire", "octoii-test-acp", "octoii-test-consumer",
        }) |module, name| {
            const unit = b.addTest(.{ .name = name, .root_module = module });
            bins.dependOn(&b.addInstallArtifact(unit, .{}).step);
            tests.dependOn(&b.addRunArtifact(unit).step);
        }
    }
}

fn addProbe(
    b: *std.Build,
    core_dep: *std.Build.Dependency,
    qjs_dep: *std.Build.Dependency,
    target: std.Build.ResolvedTarget,
    step: *std.Build.Step,
) void {
    const wasi = target.result.os.tag == .wasi;
    const mod = b.createModule(.{
        .root_source_file = b.path("probes/quickjs.zig"),
        .target = target,
        .optimize = .ReleaseSafe,
        .strip = true,
        .link_libc = true,
    });
    const header = b.addTranslateC(.{
        .root_source_file = qjs_dep.path("quickjs.h"),
        .target = target,
        .optimize = .ReleaseSafe,
        .link_libc = true,
    });
    mod.addImport("qjs", header.createModule());
    const flags: []const []const u8 = &.{ "-std=c11", "-D_GNU_SOURCE", "-DQUICKJS_NG_BUILD", "-funsigned-char", "-O2" };
    mod.addIncludePath(qjs_dep.path("."));
    mod.addCSourceFiles(.{
        .root = qjs_dep.path("."),
        .files = &.{ "dtoa.c", "libregexp.c", "libunicode.c" },
        .flags = flags,
    });
    mod.addCSourceFile(.{ .file = core_dep.path("src/codemode/quickjs_runtime.c"), .flags = flags });
    if (wasi) {
        mod.addCMacro("_WASI_EMULATED_PROCESS_CLOCKS", "1");
        mod.addCMacro("_WASI_EMULATED_SIGNAL", "1");
        mod.linkSystemLibrary("wasi-emulated-process-clocks", .{});
        mod.linkSystemLibrary("wasi-emulated-signal", .{});
    }
    const exe = b.addExecutable(.{ .name = "quickjs-probe", .root_module = mod });
    if (wasi) exe.stack_size = 2 * 1024 * 1024;
    const run = b.addSystemCommand(&.{"node"});
    run.addFileArg(b.path("probes/run.mjs"));
    run.addArtifactArg(exe);
    step.dependOn(&run.step);
}
