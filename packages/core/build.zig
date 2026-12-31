const std = @import("std");

pub fn build(b: *std.Build) void {
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{});

    const core = b.addModule("octoii_core", .{
        .root_source_file = b.path("src/root.zig"),
        .target = target,
        .optimize = optimize,
    });
    addImageCodec(b, core, target, optimize);
    const engine = b.dependency("quickjs_ng", .{});
    addQuickJS(b, engine, target, core);
    b.getInstallStep().dependOn(&b.addInstallFile(engine.path("LICENSE"), "share/licenses/octoii/quickjs-ng.txt").step);

    const abi = b.createModule(.{
        .root_source_file = b.path("src/abi.zig"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
        .imports = &.{.{ .name = "octoii_core", .module = core }},
    });
    const library = b.addLibrary(.{ .name = "octoii", .linkage = .static, .root_module = abi });
    library.bundle_compiler_rt = true;
    library.bundle_ubsan_rt = optimize == .debug or optimize == .safe;
    library.installHeader(b.path("include/octoii.h"), "octoii.h");
    b.installArtifact(library);

    if (target.result.os.tag == .wasi) {
        abi.export_symbol_names = &.{
            "octoii_abi_version",
            "octoii_wire_version",
            "octoii_storage_version",
            "octoii_create",
            "octoii_step",
            "octoii_retry_output",
            "octoii_fork",
            "octoii_data",
            "octoii_len",
            "octoii_alloc",
            "octoii_free",
            "octoii_destroy",
        };
        const reactor = b.addExecutable(.{ .name = "octoii-reactor", .root_module = abi });
        reactor.entry = .disabled;
        reactor.wasi_exec_model = .reactor;
        reactor.stack_size = 4 * 1024 * 1024;
        b.installArtifact(reactor);
    }

    const tests = b.step("test", "Run portable Octoii core kernel tests");
    const unit = b.addTest(.{ .name = "octoii-test-core", .root_module = core });
    if (target.result.os.tag == .wasi) {
        unit.stack_size = 4 * 1024 * 1024;
        const wasi = b.addSystemCommand(&.{"node"});
        wasi.addFileArg(b.path("wasi.mjs"));
        wasi.addArtifactArg(unit);
        tests.dependOn(&wasi.step);
    } else {
        tests.dependOn(&b.addRunArtifact(unit).step);
    }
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

pub fn addQuickJS(b: *std.Build, dep: *std.Build.Dependency, target: std.Build.ResolvedTarget, mod: *std.Build.Module) void {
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
