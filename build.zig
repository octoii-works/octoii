const std = @import("std");

pub fn build(b: *std.Build) void {
    if (b.option(bool, "quickjs-probe", "Enable the Native and WASI QuickJS-ng prototype") orelse false) {
        const qjs = b.dependency("quickjs_ng", .{});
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
    addImageCodec(b, core, target, optimize);
    const engine = b.dependency("quickjs_ng", .{});
    addQuickJS(b, engine, target, core);
    b.getInstallStep().dependOn(&b.addInstallFile(engine.path("LICENSE"), "share/licenses/octoii/quickjs-ng.txt").step);
    if (target.result.os.tag == .linux or target.result.os.tag == .macos) {
        const process = b.addTranslateC(.{ .root_source_file = b.path("src/native/process.h"), .target = target, .optimize = optimize, .link_libc = true });
        core.addImport("process_c", process.createModule());
        core.addCSourceFile(.{ .file = b.path("src/native/process.c") });
    }
    const tests = b.step("test", "Run kernel and portable component tests");
    if (target.result.os.tag != .wasi) {
        if (target.result.os.tag == .linux or target.result.os.tag == .macos) {
            const oauth = b.addExecutable(.{ .name = "octoii-oauth-probe", .root_module = b.createModule(.{
                .root_source_file = b.path("probes/oauth.zig"),
                .target = target,
                .optimize = optimize,
                .imports = &.{.{ .name = "octoii", .module = core }},
            }) });
            b.step("oauth-bin", "Build the local OAuth process probe").dependOn(&b.addInstallArtifact(oauth, .{}).step);
            const cli = b.addExecutable(.{ .name = "octoii", .root_module = b.createModule(.{
                .root_source_file = b.path("src/main.zig"),
                .target = target,
                .optimize = optimize,
                .imports = &.{.{ .name = "octoii", .module = core }},
            }) });
            b.installArtifact(cli);
            const fault_cli = b.addExecutable(.{ .name = "octoii-publication-probe", .root_module = b.createModule(.{
                .root_source_file = b.path("probes/publication.zig"),
                .target = target,
                .optimize = optimize,
                .imports = &.{.{ .name = "cli", .module = cli.root_module }},
            }) });
            b.step("publication-bin", "Build the CLI publication failure probe").dependOn(&b.addInstallArtifact(fault_cli, .{}).step);
            for ([_][]const u8{ "config", "project-config", "mcp", "project-mcp" }) |name| {
                const file = b.fmt("{s}.schema.json", .{name});
                b.getInstallStep().dependOn(&b.addInstallFile(b.path(b.fmt("docs/{s}", .{file})), b.fmt("share/octoii/{s}", .{file})).step);
            }
            const cli_test = b.addTest(.{ .name = "octoii-test-cli", .root_module = cli.root_module });
            tests.dependOn(&b.addRunArtifact(cli_test).step);
            const run = b.addRunArtifact(cli);
            run.addPassthruArgs();
            b.step("run", "Run the native CLI").dependOn(&run.step);
        }
        const window = b.addExecutable(.{ .name = "octoii-window", .root_module = b.createModule(.{
            .root_source_file = b.path("probes/window.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{.{ .name = "octoii", .module = core }},
        }) });
        b.step("window-bin", "Build the long-history recovery probe").dependOn(&b.addInstallArtifact(window, .{}).step);
        const live = b.addExecutable(.{ .name = "octoii-live", .root_module = b.createModule(.{
            .root_source_file = b.path("probes/live.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{.{ .name = "octoii", .module = core }},
        }) });
        b.step("live-bin", "Build the opt-in DeepSeek integration probe").dependOn(&b.addInstallArtifact(live, .{}).step);
        b.step("live-deepseek", "Run paid DeepSeek checks against an isolated fixture").dependOn(&b.addRunArtifact(live).step);
    }
    const embed = b.step("embed", "Install the native embedding probes or WASI reactor");
    const abi = b.createModule(.{
        .root_source_file = b.path("src/abi.zig"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
        .imports = &.{.{ .name = "octoii", .module = core }},
    });
    const library = b.addLibrary(.{ .name = "octoii", .linkage = .static, .root_module = abi });
    library.bundle_compiler_rt = true;
    library.bundle_ubsan_rt = optimize == .debug or optimize == .safe;
    library.installHeader(b.path("include/octoii.h"), "octoii.h");
    const install_lib = b.addInstallArtifact(library, .{});
    b.getInstallStep().dependOn(&install_lib.step);
    if (target.result.os.tag == .wasi) {
        abi.export_symbol_names = &.{ "octoii_abi_version", "octoii_wire_version", "octoii_storage_version", "octoii_create", "octoii_step", "octoii_retry_output", "octoii_fork", "octoii_data", "octoii_len", "octoii_alloc", "octoii_free", "octoii_destroy" };
        const reactor = b.addExecutable(.{ .name = "octoii-reactor", .root_module = abi });
        reactor.entry = .disabled;
        reactor.wasi_exec_model = .reactor;
        reactor.stack_size = 4 * 1024 * 1024;
        const install = b.addInstallArtifact(reactor, .{});
        embed.dependOn(&install.step);
        b.getInstallStep().dependOn(&install.step);
    } else {
        embed.dependOn(&install_lib.step);
        const reference = b.addExecutable(.{ .name = "octoii-native-probe", .root_module = b.createModule(.{
            .root_source_file = b.path("probes/native.zig"),
            .target = target,
            .optimize = optimize,
            .imports = &.{.{ .name = "octoii", .module = core }},
        }) });
        embed.dependOn(&b.addInstallArtifact(reference, .{}).step);
        const harness = b.createModule(.{ .target = target, .optimize = optimize, .link_libc = true });
        harness.addCSourceFile(.{ .file = b.path("probes/embed.c"), .flags = &.{ "-std=c11", "-Wall", "-Wextra", "-Werror" } });
        harness.linkLibrary(library);
        const c_host = b.addExecutable(.{ .name = "octoii-c-probe", .root_module = harness });
        embed.dependOn(&b.addInstallArtifact(c_host, .{}).step);
    }
    const bins = b.step("test-bins", "Install tests for a separate target machine");
    const consumer = b.createModule(.{
        .root_source_file = b.path("probes/kernel.zig"),
        .target = target,
        .optimize = optimize,
        .imports = &.{.{ .name = "octoii", .module = core }},
    });
    for ([_]*std.Build.Module{ core, consumer }, [_][]const u8{
        "octoii-test-core", "octoii-test-consumer",
    }) |module, name| {
        const unit = b.addTest(.{ .name = name, .root_module = module });
        bins.dependOn(&b.addInstallArtifact(unit, .{}).step);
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
    mod.addCSourceFile(.{ .file = b.path("src/codemode/quickjs_runtime.c"), .flags = flags });
    if (wasi) {
        mod.addCMacro("_WASI_EMULATED_PROCESS_CLOCKS", "1");
        mod.addCMacro("_WASI_EMULATED_SIGNAL", "1");
        mod.linkSystemLibrary("wasi-emulated-process-clocks", .{});
        mod.linkSystemLibrary("wasi-emulated-signal", .{});
    }
}
