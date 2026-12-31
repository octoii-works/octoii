//! Optional opt-in Octoii extensions built strictly on top of octoii_core.
pub const skills = @import("skills.zig");
pub const heuristics = @import("heuristics.zig");

test {
    _ = skills;
    _ = heuristics;
}
