//! Model identity and the usage reported with a single response.
const std = @import("std");

pub const ModelRef = struct {
    provider: []const u8,
    id: []const u8,

    pub fn clone(self: ModelRef, a: std.mem.Allocator) !ModelRef {
        if (self.provider.len == 0 or self.provider.len > 1024 or self.id.len == 0 or self.id.len > 4096 or
            std.mem.findScalar(u8, self.provider, '/') != null or !std.unicode.utf8ValidateSlice(self.provider) or
            !std.unicode.utf8ValidateSlice(self.id)) return error.InvalidModelRef;
        const provider = try a.dupe(u8, self.provider);
        errdefer a.free(provider);
        return .{ .provider = provider, .id = try a.dupe(u8, self.id) };
    }

    pub fn parse(text: []const u8) error{InvalidModelRef}!ModelRef {
        const slash = std.mem.findScalar(u8, text, '/') orelse return error.InvalidModelRef;
        if (slash == 0 or slash + 1 == text.len) return error.InvalidModelRef;
        return .{ .provider = text[0..slash], .id = text[slash + 1 ..] };
    }

    pub fn jsonStringify(self: ModelRef, out: *std.json.Stringify) std.json.Stringify.Error!void {
        try out.beginWriteRaw();
        try out.writer.writeByte('"');
        try std.json.Stringify.encodeJsonStringChars(self.provider, out.options, out.writer);
        try out.writer.writeByte('/');
        try std.json.Stringify.encodeJsonStringChars(self.id, out.options, out.writer);
        try out.writer.writeByte('"');
        out.endWriteRaw();
    }
};

pub const ImageInput = enum { none, user, all };

/// Resolved by the host. Only an explicit model preference enters State.config.
pub const Binding = struct {
    ref: ModelRef,
    source: ?[]const u8 = null,
    context_window: ?u32 = null,
    /// Model capacity, independent of the per-request limit in options.
    max_output_tokens: ?u32 = null,
    options: ModelOptions = .{},
    images: ImageInput = .all,

    pub fn clone(self: Binding, arena: std.mem.Allocator) !Binding {
        if (self.context_window == 0 or self.max_output_tokens == 0 or self.options.max_output_tokens == 0) return error.InvalidLimits;
        if (self.options.max_output_tokens) |cap| {
            if (self.max_output_tokens) |maximum| if (cap > maximum) return error.InvalidLimits;
            if (self.context_window) |size| if (cap >= size) return error.InvalidLimits;
        }
        var binding = self;
        if (self.source) |source| {
            if (source.len == 0 or source.len > 256 or !std.unicode.utf8ValidateSlice(source)) return error.InvalidProviderBinding;
            binding.source = try arena.dupe(u8, source);
        }
        binding.ref = try self.ref.clone(arena);
        return binding;
    }
};

pub const Usage = struct {
    input: ?u64 = null,
    output: ?u64 = null,
    cache_read: ?u64 = null,
    cache_write: ?u64 = null,
    reasoning: ?u64 = null,
    total: ?u64 = null,
    cost: ?Cost = null,

    pub fn update(self: *Usage, other: Usage) void {
        inline for (@typeInfo(Usage).@"struct".field_names) |key| {
            if (@field(other, key)) |value| @field(self.*, key) = value;
        }
    }
};

pub const Cost = struct {
    source: enum { provider, estimated },
    input: ?f64 = null,
    output: ?f64 = null,
    cache_read: ?f64 = null,
    cache_write: ?f64 = null,
    total: ?f64 = null,
};

pub const Protocol = enum { responses, completions, messages };
pub const Reasoning = enum { off, minimal, low, medium, high, xhigh, max };
pub const ModelOptions = struct {
    reasoning: ?Reasoning = null,
    max_output_tokens: ?u32 = null,
};

pub const Pricing = struct {
    input: ?f64 = null,
    output: ?f64 = null,
    cache_read: ?f64 = null,
    cache_write: ?f64 = null,

    pub fn estimate(self: Pricing, usage: Usage) ?Cost {
        if (usage.cost) |cost| if (cost.source == .provider and cost.total != null) return cost;
        var result: Cost = .{ .source = .estimated };
        var total: f64 = 0;
        inline for (.{ "input", "output", "cache_read", "cache_write" }) |field| {
            const tokens = @field(usage, field) orelse return null;
            const price = if (tokens == 0) 0 else @field(self, field) orelse return null;
            if (price < 0 or !std.math.isFinite(price)) return null;
            const amount = @as(f64, @floatFromInt(tokens)) * price / 1e6;
            @field(result, field) = amount;
            total += amount;
        }
        if (!std.math.isFinite(total)) return null;
        result.total = total;
        return result;
    }
};

pub const ModelDefinition = struct {
    id: []const u8,
    name: ?[]const u8 = null,
    protocol: ?Protocol = null,
    context_window: u32,
    max_output_tokens: ?u32 = null,
    tools: bool = true,
    image_input: bool = false,
    reasoning: bool = false,
    pricing: ?Pricing = null,

    pub fn supportsReasoning(self: ModelDefinition, protocol: Protocol) bool {
        return self.reasoning and protocol != .messages;
    }
};

pub const ProviderDefinition = struct {
    id: []const u8,
    base_url: []const u8,
    protocol: Protocol = .responses,
    models: []const ModelDefinition,

    pub fn resolve(self: ProviderDefinition, ref: ModelRef) !ModelDefinition {
        if (!std.mem.eql(u8, self.id, ref.provider)) return error.ProviderMismatch;
        var candidate: ?ModelDefinition = null;
        for (self.models) |def| {
            if (!std.mem.eql(u8, def.id, ref.id)) continue;
            if (candidate != null) return error.DuplicateModel;
            if (def.context_window == 0 or def.max_output_tokens == 0) return error.InvalidLimits;
            candidate = def;
        }
        return candidate orelse error.UnknownModel;
    }
};

pub const ModelError = struct {
    kind: enum { network, timeout, rate_limit, overloaded, context_overflow, authentication, quota, invalid_request, protocol, unknown },
    message: []const u8,
    status: ?u16 = null,
    retry_after_ms: ?u64 = null,
};

pub const RetryPolicy = struct {
    max_retries: u16 = 5,
    base_delay_ms: u32 = 2000,
    max_delay_ms: u32 = 60_000,

    pub fn delay(self: RetryPolicy, attempt: u32, failure: ModelError) ?u32 {
        if (attempt == 0 or attempt > self.max_retries) return null;
        switch (failure.kind) {
            .network, .timeout, .rate_limit, .overloaded => {},
            else => return null,
        }
        const server = failure.retry_after_ms orelse 0;
        if (server > self.max_delay_ms) return null;
        const local = self.base_delay_ms <<| @as(u5, @intCast(@min(attempt - 1, 31)));
        return @max(@as(u32, @intCast(server)), @min(local, self.max_delay_ms));
    }
};

/// Only aggregate reported counters. Preserve unknowns and separate billed
/// amounts from estimates even when a Thread uses several providers.
pub const UsageTotals = struct {
    input: ?u64 = null,
    output: ?u64 = null,
    cache_read: ?u64 = null,
    cache_write: ?u64 = null,
    reasoning: ?u64 = null,
    total: ?u64 = null,
    provider_usd: ?f64 = null,
    estimated_usd: ?f64 = null,
    incomplete_tokens: ?bool = null,
    incomplete_cost: ?bool = null,

    pub fn add(self: *UsageTotals, sample: ?Usage) !void {
        const u = sample orelse Usage{};
        var sums = self.*;
        inline for (.{ "input", "output", "cache_read", "cache_write", "reasoning", "total" }) |name| {
            if (@field(u, name)) |amount| @field(sums, name) = try std.math.add(u64, @field(sums, name) orelse 0, amount);
        }
        if (u.total == null) sums.incomplete_tokens = true;
        if (u.cost != null and u.cost.?.total != null) {
            const c = u.cost.?;
            const dest = if (c.source == .provider) &sums.provider_usd else &sums.estimated_usd;
            const amount = c.total.?;
            const updated = (dest.* orelse 0) + amount;
            if (amount < 0 or !std.math.isFinite(updated)) return error.InvalidMessage;
            dest.* = updated;
        } else sums.incomplete_cost = true;
        self.* = sums;
    }
};

/// Offline connection defaults. Models and credentials are always supplied
/// by the host. A preset alone cannot select a model or initiate a request.
pub const Preset = struct {
    id: []const u8,
    name: []const u8,
    protocol: Protocol,
    base_url: []const u8,
    api_key_env: []const u8,

    pub fn bind(self: Preset, models: []const ModelDefinition) ProviderDefinition {
        return .{ .id = self.id, .protocol = self.protocol, .base_url = self.base_url, .models = models };
    }
};

pub const presets = [_]Preset{
    .{ .id = "openai", .name = "OpenAI", .protocol = .responses, .base_url = "https://api.openai.com/v1", .api_key_env = "OPENAI_API_KEY" },
    .{ .id = "openrouter", .name = "OpenRouter", .protocol = .responses, .base_url = "https://openrouter.ai/api/v1", .api_key_env = "OPENROUTER_API_KEY" },
    .{ .id = "anthropic", .name = "Anthropic", .protocol = .messages, .base_url = "https://api.anthropic.com", .api_key_env = "ANTHROPIC_API_KEY" },
    .{ .id = "deepseek", .name = "DeepSeek", .protocol = .completions, .base_url = "https://api.deepseek.com", .api_key_env = "DEEPSEEK_API_KEY" },
};
