const std = @import("std");

pub fn build(b: *std.Build) void {
    const qjs = b.dependency("quickjs_ng", .{});
    if (b.option(bool, "quickjs-probe", "Enable the Native and WASI QuickJS-ng prototype") orelse false) {
        const probe = b.step("probe", "Verify QuickJS-ng on Native and WASI (requires Node.js)");
        addProbe(b, qjs, b.graph.host, probe);
        addProbe(b, qjs, b.resolveTargetQuery(.{ .cpu_arch = .wasm32, .os_tag = .wasi }), probe);
    }
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{});
    const core = b.addModule("octoii", .{
        .root_source_file = b.path("src/root.zig"),
        .target = target,
        .optimize = optimize,
    });
    if (target.result.os.tag == .macos or target.result.os.tag == .linux) {
        const process = b.addTranslateC(.{
            .root_source_file = b.path("src/host/process.h"),
            .target = target,
            .optimize = optimize,
            .link_libc = true,
        });
        core.addImport("process_c", process.createModule());
        core.addCSourceFile(.{ .file = b.path("src/host/process.c") });
    }
    addImageCodec(b, core, target, optimize);
    addQuickJS(b, qjs, target, core);
    b.getInstallStep().dependOn(&b.addInstallFile(qjs.path("LICENSE"), "share/licenses/octoii/quickjs-ng.txt").step);
    const abi = b.createModule(.{
        .root_source_file = b.path("src/abi.zig"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
        .imports = &.{.{ .name = "octoii", .module = core }},
    });
    const lib = b.addLibrary(.{
        .name = "octoii",
        .linkage = .static,
        .root_module = abi,
    });
    lib.bundle_compiler_rt = true;
    lib.bundle_ubsan_rt = true;
    b.installArtifact(lib);
    const header = b.addInstallFile(b.path("include/octoii.h"), "include/octoii.h");
    b.getInstallStep().dependOn(&header.step);
    const embed = b.step("embed", "Build the embedding library or WASI reactor");
    if (target.result.os.tag == .wasi) {
        const reactor = b.addExecutable(.{ .name = "octoii-reactor", .root_module = abi });
        reactor.entry = .disabled;
        reactor.wasi_exec_model = .reactor;
        abi.export_symbol_names = &.{
            "octoii_abi_version", "octoii_wire_version", "octoii_journal_version", "octoii_create",
            "octoii_step",        "octoii_restore",      "octoii_checkpoint",      "octoii_data",
            "octoii_size",        "octoii_put_blob",     "octoii_blob_count",      "octoii_blob_data",
            "octoii_blob_size",   "octoii_blob_digest",  "octoii_status",          "octoii_turn",
            "octoii_seq",         "octoii_destroy",      "octoii_alloc",           "octoii_free",
        };
        reactor.stack_size = 4 * 1024 * 1024;
        const install = b.addInstallArtifact(reactor, .{});
        embed.dependOn(&install.step);
    } else {
        const scale = b.addTest(.{ .root_module = b.createModule(.{
            .root_source_file = b.path("probes/scale.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{.{ .name = "octoii", .module = core }},
        }) });
        b.step("test-scale", "Check window restore over 100,000 journal events").dependOn(&b.addRunArtifact(scale).step);
        const reference = b.addExecutable(.{ .name = "octoii-native-probe", .root_module = b.createModule(.{
            .root_source_file = b.path("probes/native.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{.{ .name = "octoii", .module = core }},
        }) });
        const native_probe = b.step("native-probe", "Build the native disk-backed acceptance driver");
        native_probe.dependOn(&b.addInstallArtifact(reference, .{}).step);
        embed.dependOn(&header.step);
        embed.dependOn(&b.addInstallArtifact(lib, .{}).step);
    }

    const cli = b.addModule("octoii_cli", .{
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

    if (target.result.os.tag != .wasi) {
        const registered = b.addExecutable(.{
            .name = "octoii-registered",
            .root_module = b.createModule(.{
                .root_source_file = b.path("probes/registered.zig"),
                .target = target,
                .optimize = optimize,
                .imports = &.{
                    .{ .name = "octoii", .module = core },
                    .{ .name = "octoii_cli", .module = cli },
                },
            }),
        });
        b.step("registered-probe", "Build the registered provider example").dependOn(&b.addInstallArtifact(registered, .{}).step);
    }

    const tests = b.step("test", "Run library and CLI tests");
    const test_bins = b.step("test-bins", "Install test executables for a separate target machine");
    for ([_]*std.Build.Module{ core, cli }, [_][]const u8{ "octoii-test-core", "octoii-test-cli" }) |module, name| {
        const unit = b.addTest(.{ .name = name, .root_module = module });
        test_bins.dependOn(&b.addInstallArtifact(unit, .{}).step);
        if (target.result.os.tag == .wasi) {
            unit.stack_size = 4 * 1024 * 1024;
            const wasi = b.addSystemCommand(&.{"node"});
            wasi.addFileArg(b.path("probes/wasi.mjs"));
            wasi.addArtifactArg(unit);
            tests.dependOn(&wasi.step);
        } else {
            tests.dependOn(&b.addRunArtifact(unit).step);
        }
    }
}

fn addProbe(b: *std.Build, dep: *std.Build.Dependency, target: std.Build.ResolvedTarget, step: *std.Build.Step) void {
    const wasi = target.result.os.tag == .wasi;
    const mod = b.createModule(.{
        .root_source_file = b.path("probes/quickjs.zig"),
        .target = target,
        .optimize = .ReleaseSafe,
        .strip = true,
        .link_libc = true,
    });
    addQuickJS(b, dep, target, mod);
    const exe = b.addExecutable(.{ .name = "quickjs-probe", .root_module = mod });
    if (wasi) exe.stack_size = 2 * 1024 * 1024;
    const run = b.addSystemCommand(&.{"node"});
    run.addFileArg(b.path("probes/run.mjs"));
    run.addArtifactArg(exe);
    step.dependOn(&run.step);
}

fn addImageCodec(b: *std.Build, core: *std.Build.Module, target: std.Build.ResolvedTarget, optimize: std.lang.Optimize) void {
    const header = b.addTranslateC(.{
        .root_source_file = b.path("src/codec/image.h"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
    });
    core.addImport("image_c", header.createModule());
    core.link_libc = true;
    const webp = b.dependency("webp", .{});
    b.getInstallStep().dependOn(&b.addInstallFile(webp.path("COPYING"), "share/licenses/octoii/libwebp.txt").step);
    core.addIncludePath(webp.path("."));
    core.addIncludePath(b.dependency("stb", .{}).path("."));
    core.addIncludePath(b.dependency("resize", .{}).path("."));
    core.addCSourceFile(.{ .file = b.path("src/codec/image.c"), .flags = &.{ "-std=c11", "-O2" } });
    // Use portable C on every target, without CPU-specific object files.
    const config = b.addWriteFiles();
    _ = config.add("src/webp/config.h", "/* Portable decoder configuration. */\n");
    core.addIncludePath(config.getDirectory());
    core.addCSourceFiles(.{
        .root = webp.path("src"),
        .flags = &.{ "-std=c11", "-DHAVE_CONFIG_H", "-O2" },
        .files = &.{
            "dec/alpha_dec.c",
            "dec/buffer_dec.c",
            "dec/frame_dec.c",
            "dec/idec_dec.c",
            "dec/io_dec.c",
            "dec/quant_dec.c",
            "dec/tree_dec.c",
            "dec/vp8_dec.c",
            "dec/vp8l_dec.c",
            "dec/webp_dec.c",
            "dsp/alpha_processing.c",
            "dsp/cpu.c",
            "dsp/dec.c",
            "dsp/dec_clip_tables.c",
            "dsp/filters.c",
            "dsp/lossless.c",
            "dsp/rescaler.c",
            "dsp/upsampling.c",
            "dsp/yuv.c",
            "utils/bit_reader_utils.c",
            "utils/color_cache_utils.c",
            "utils/filters_utils.c",
            "utils/huffman_utils.c",
            "utils/palette.c",
            "utils/quant_levels_dec_utils.c",
            "utils/rescaler_utils.c",
            "utils/random_utils.c",
            "utils/thread_utils.c",
            "utils/utils.c",
            "demux/demux.c",
            "demux/anim_decode.c",
        },
    });
}

fn addQuickJS(b: *std.Build, dep: *std.Build.Dependency, target: std.Build.ResolvedTarget, mod: *std.Build.Module) void {
    const wasi = target.result.os.tag == .wasi;
    const header = b.addTranslateC(.{
        .root_source_file = dep.path("quickjs.h"),
        .target = target,
        .optimize = .ReleaseSafe,
        .link_libc = true,
    });
    mod.addImport("qjs", header.createModule());
    const flags: []const []const u8 = &.{ "-std=c11", "-D_GNU_SOURCE", "-DQUICKJS_NG_BUILD", "-funsigned-char", "-O2" };
    mod.addIncludePath(dep.path("."));
    mod.addCSourceFiles(.{
        .root = dep.path("."),
        .files = &.{ "dtoa.c", "libregexp.c", "libunicode.c" },
        .flags = flags,
    });
    mod.addCSourceFile(.{ .file = b.path("src/host/quickjs_runtime.c"), .flags = flags });
    if (wasi) {
        mod.addCMacro("_WASI_EMULATED_PROCESS_CLOCKS", "1");
        mod.addCMacro("_WASI_EMULATED_SIGNAL", "1");
        mod.linkSystemLibrary("wasi-emulated-process-clocks", .{});
        mod.linkSystemLibrary("wasi-emulated-signal", .{});
    }
}
