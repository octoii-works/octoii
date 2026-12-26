const std = @import("std");

pub fn build(b: *std.Build) void {
    if (b.option(bool, "quickjs-probe", "Enable the Native and WASI QuickJS-ng prototype") orelse false) {
        if (b.lazyDependency("quickjs_ng", .{})) |dep| {
            const probe = b.step("probe", "Verify QuickJS-ng on Native and WASI (requires Node.js)");
            addProbe(b, dep, b.graph.host, probe);
            addProbe(b, dep, b.resolveTargetQuery(.{ .cpu_arch = .wasm32, .os_tag = .wasi }), probe);
        }
    }
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{});
    const core = b.addModule("octoii", .{
        .root_source_file = b.path("src/root.zig"),
        .target = target,
        .optimize = optimize,
    });
    const lib = b.addLibrary(.{
        .name = "octoii",
        .linkage = .static,
        .root_module = core,
    });
    b.installArtifact(lib);

    const cli = b.createModule(.{
        .root_source_file = b.path("src/main.zig"),
        .target = target,
        .optimize = optimize,
        .imports = &.{.{ .name = "octoii", .module = core }},
    });
    const options = b.addOptions();
    options.addOption([]const u8, "version", @import("build.zig.zon").version);
    cli.addOptions("build_options", options);
    const exe = b.addExecutable(.{ .name = "octoii", .root_module = cli });
    b.installArtifact(exe);
    const run = b.addRunArtifact(exe);
    run.addPassthruArgs();
    b.step("run", "Run the Octoii CLI").dependOn(&run.step);

    const tests = b.step("test", "Run library and CLI tests");
    for ([_]*std.Build.Module{ core, cli }) |module| {
        const unit = b.addTest(.{ .root_module = module });
        tests.dependOn(&b.addRunArtifact(unit).step);
    }
}

fn addProbe(b: *std.Build, dep: *std.Build.Dependency, target: std.Build.ResolvedTarget, step: *std.Build.Step) void {
    const wasi = target.result.os.tag == .wasi;
    const header = b.addTranslateC(.{
        .root_source_file = dep.path("quickjs.h"),
        .target = target,
        .optimize = .ReleaseSafe,
        .link_libc = true,
    });
    const mod = b.createModule(.{
        .root_source_file = b.path("probes/quickjs.zig"),
        .target = target,
        .optimize = .ReleaseSafe,
        .strip = true,
        .link_libc = true,
    });
    mod.addImport("qjs", header.createModule());
    mod.addCSourceFiles(.{
        .root = dep.path("."),
        .files = &.{ "dtoa.c", "libregexp.c", "libunicode.c", "quickjs.c" },
        .flags = &.{ "-std=c11", "-D_GNU_SOURCE", "-DQUICKJS_NG_BUILD", "-funsigned-char", "-O2" },
    });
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
