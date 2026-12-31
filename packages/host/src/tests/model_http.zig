const std = @import("std");
const t = std.testing;
const core = @import("octoii_core");
const http = @import("../http.zig");

test "HTTP status classification, retry backoff and credential binding" {
    const policy = core.RetryPolicy{};
    const quota = http.classify(429, "insufficient_quota", null);
    try t.expectEqual(.quota, quota.kind);
    try t.expectEqual(null, policy.delay(1, quota));
    try t.expectEqual(10000, policy.delay(1, http.classify(429, "", 10000)).?);
    try t.expectEqual(null, policy.delay(1, http.classify(429, "", 61000)));
    for ([_]u32{ 2000, 4000, 8000, 16000, 32000 }, 1..) |delay, n| try t.expectEqual(delay, policy.delay(@intCast(n), http.classify(503, "", null)).?);
    try t.expectEqual(null, policy.delay(6, http.classify(503, "", null)));
    const key = http.Credentials{ .api_key = "fixture", .base_url = "https://a.example" };
    try t.expectError(error.EndpointMismatch, key.validate("https://b.example"));
}
