//! RFC-0002 §2.2: Universal human-in-the-loop `ask.request` / `ask.reply` primitives.
//!
//! Enforces `allowed_approvers`, constant-time anti-TOCTOU `digest` verification,
//! and strict secret redaction (`AskKind.secret` answers are never persisted in plaintext).

const std = @import("std");
const ids = @import("ids.zig");
const kernel_error = @import("error.zig");

pub const AskKind = enum(u8) {
    confirm = 0,
    text = 1,
    secret = 2,

    pub fn asStr(self: AskKind) []const u8 {
        return switch (self) {
            .confirm => "confirm",
            .text => "text",
            .secret => "secret",
        };
    }

    pub fn fromStr(s: []const u8) ?AskKind {
        if (std.mem.eql(u8, s, "confirm")) return .confirm;
        if (std.mem.eql(u8, s, "text")) return .text;
        if (std.mem.eql(u8, s, "secret")) return .secret;
        return null;
    }
};

pub const AskStatus = enum(u8) {
    pending = 0,
    replied = 1,
    cancelled = 2,

    pub fn asStr(self: AskStatus) []const u8 {
        return switch (self) {
            .pending => "pending",
            .replied => "replied",
            .cancelled => "cancelled",
        };
    }

    pub fn fromStr(s: []const u8) ?AskStatus {
        if (std.mem.eql(u8, s, "pending")) return .pending;
        if (std.mem.eql(u8, s, "replied")) return .replied;
        if (std.mem.eql(u8, s, "cancelled")) return .cancelled;
        return null;
    }
};

pub const AskRequest = struct {
    id: ids.AskId,
    session_id: ids.SessionId,
    proc: ?ids.ProcInstance = null,
    kind: AskKind,
    summary: []const u8,
    choices: []const []const u8 = &.{},
    /// 32-byte digest binding the exact action being approved (prevents TOCTOU swaps).
    digest: [32]u8,
    /// Empty means any actor holding `Caps.APPROVE` for `session_id` may reply.
    allowed_approvers: []const ids.ActorId = &.{},
    created_ms: u64,
};

/// Persisted resolution record. For `AskKind.secret`, `answer` is ALWAYS `null`.
pub const AskResolution = struct {
    approver: ids.ActorId,
    answer: ?[]const u8,
    replied_ms: u64,

    pub fn deinit(self: *AskResolution, gpa: std.mem.Allocator) void {
        if (self.answer) |ans| gpa.free(ans);
        self.* = undefined;
    }
};

/// Durable record tracked by the microkernel for a single `ask` lifecycle.
pub const AskRecord = struct {
    request: AskRequest,
    status: AskStatus = .pending,
    resolution: ?AskResolution = null,

    pub fn open(request: AskRequest) kernel_error.Error!AskRecord {
        if (std.mem.trim(u8, request.summary, " \t\r\n").len == 0) {
            return error.Eperm;
        }
        return .{
            .request = request,
            .status = .pending,
            .resolution = null,
        };
    }

    pub fn deinit(self: *AskRecord, gpa: std.mem.Allocator) void {
        if (self.resolution) |*res| res.deinit(gpa);
        self.resolution = null;
    }

    pub fn isAllowedApprover(self: *const AskRecord, actor: ids.ActorId) bool {
        if (self.request.allowed_approvers.len == 0) return true;
        for (self.request.allowed_approvers) |allowed| {
            if (allowed.eql(actor)) return true;
        }
        return false;
    }

    /// Resolves a pending `AskRecord`, enforcing `allowed_approvers` and constant-time `digest` match.
    /// For `AskKind.secret`, `answer` is never stored inside `resolution.answer` (always `null`).
    pub fn applyReply(
        self: *AskRecord,
        gpa: std.mem.Allocator,
        approver: ids.ActorId,
        expected_digest: [32]u8,
        answer: []const u8,
        now_ms: u64,
    ) (kernel_error.Error || std.mem.Allocator.Error)!void {
        if (self.status != .pending) return error.Ebusy;
        if (!self.isAllowedApprover(approver)) return error.Eperm;
        if (!std.crypto.timing_safe.eql([32]u8, self.request.digest, expected_digest)) {
            return error.ErevConflict;
        }
        if (self.request.kind == .confirm and self.request.choices.len > 0) {
            var matched = false;
            for (self.request.choices) |choice| {
                if (std.mem.eql(u8, choice, answer)) {
                    matched = true;
                    break;
                }
            }
            if (!matched) return error.Eperm;
        }

        const persisted_answer: ?[]const u8 = switch (self.request.kind) {
            .secret => null,
            .confirm, .text => try gpa.dupe(u8, answer),
        };
        self.status = .replied;
        self.resolution = .{
            .approver = approver,
            .answer = persisted_answer,
            .replied_ms = now_ms,
        };
    }

    pub fn cancel(self: *AskRecord) kernel_error.Error!void {
        if (self.status != .pending) return error.Ebusy;
        self.status = .cancelled;
    }
};

test "AskRecord enforces approvers, constant-time digest, choices, and secret redaction" {
    const gpa = std.testing.allocator;
    const alice = ids.ActorId.fromBytes(@splat(1));
    const bob = ids.ActorId.fromBytes(@splat(2));

    var confirm = try AskRecord.open(.{
        .id = ids.AskId.fromBytes(@splat(0xaa)),
        .session_id = ids.SessionId.fromBytes(@splat(0x11)),
        .kind = .confirm,
        .summary = "Approve database migration?",
        .choices = &.{ "allow", "deny" },
        .digest = @splat(0x42),
        .allowed_approvers = &.{alice},
        .created_ms = 100,
    });
    defer confirm.deinit(gpa);

    try std.testing.expectError(error.Eperm, confirm.applyReply(gpa, bob, @splat(0x42), "allow", 200));
    try std.testing.expectError(error.ErevConflict, confirm.applyReply(gpa, alice, @splat(0x99), "allow", 200));
    try std.testing.expectError(error.Eperm, confirm.applyReply(gpa, alice, @splat(0x42), "maybe", 200));

    try confirm.applyReply(gpa, alice, @splat(0x42), "allow", 200);
    try std.testing.expectEqual(AskStatus.replied, confirm.status);
    try std.testing.expectEqualStrings("allow", confirm.resolution.?.answer.?);
    try std.testing.expectError(error.Ebusy, confirm.applyReply(gpa, alice, @splat(0x42), "allow", 201));

    var secret = try AskRecord.open(.{
        .id = ids.AskId.fromBytes(@splat(0xbb)),
        .session_id = ids.SessionId.fromBytes(@splat(0x11)),
        .kind = .secret,
        .summary = "Enter API key",
        .digest = @splat(0x42),
        .created_ms = 100,
    });
    defer secret.deinit(gpa);

    try secret.applyReply(gpa, bob, @splat(0x42), "sk-super-secret", 300);
    try std.testing.expectEqual(AskStatus.replied, secret.status);
    try std.testing.expectEqual(@as(?[]const u8, null), secret.resolution.?.answer);
}
