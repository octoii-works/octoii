const std = @import("std");

pub fn build(b: *std.Build) void {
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
